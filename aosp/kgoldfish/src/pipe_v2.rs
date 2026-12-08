// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Goldfish pipe **v2** host-transport protocol (the Android emulator's
//! `/dev/goldfish_pipe` device, `PIPE_CURRENT_DEVICE_VERSION = 2`).
//!
//! The ranchu graphics HALs (`hwcomposer.ranchu`, `allocator@3.0`) reach the
//! emulator's gfxstream renderer over the "opengles" pipe carried by this
//! device (docs/android/xkernel-boot-gap.md §42/§43). The protocol is a
//! shared-memory command interface: the guest writes a per-pipe command buffer
//! in guest RAM, then rings the host by writing the pipe id to the `PIPE_REG_CMD`
//! MMIO register; the host executes the command against the shared buffer and
//! writes a status word the guest reads back from `PIPE_REG_STATUS`.
//!
//! # Layering
//!
//! This module owns the *protocol logic* — command framing, the status→errno
//! map and poll-flag decoding — which is pure and unit-tested. The MMIO register
//! access, the shared command/signalled-buffer pages, user-page pinning, the
//! per-open pipe lifecycle and the IRQ are the *transport*, abstracted behind
//! [`HostChannel`] and supplied by the device enumeration glue (parent-owned;
//! see `WIRING.md`). Until a transport is registered the `/dev/goldfish_pipe`
//! node answers `ENODEV`, exactly like the bring-up stub in [`crate::pipe`].
//!
//! Reference: Linux `drivers/platform/goldfish/goldfish_pipe.c` +
//! `goldfish_pipe_qemu.h` (constants mirrored here; the host side is
//! `external/qemu/include/hw/misc/goldfish_pipe.h`).
//!
//! # Execution context
//!
//! The framing helpers are pure. A [`HostChannel`] implementor is called from
//! sleepable syscall context and must not sleep while holding a transport lock
//! that the IRQ handler also takes.

use kvfs::{VfsError, VfsResult};

/// Driver version reported to the host (`PIPE_DRIVER_VERSION`).
///
/// The ranchu device negotiates the v2 protocol only when the written driver
/// version is `>= MAX_SUPPORTED_DRIVER_VERSION` (4); a lower value (including
/// the v1 sentinel 0) makes it fall back to the v1 device. The Linux
/// goldfish_pipe xv2 driver reports 4 for exactly this reason.
pub const PIPE_DRIVER_VERSION: u32 = 4;
/// Device version this driver speaks (`PIPE_CURRENT_DEVICE_VERSION`).
pub const PIPE_CURRENT_DEVICE_VERSION: u32 = 2;
/// Maximum scatter-gather buffers negotiated per read/write command.
pub const MAX_BUFFERS_PER_COMMAND: u32 = 336;
/// Maximum signalled pipes the device-level buffer holds.
pub const MAX_SIGNALLED_PIPES: u32 = 64;

/// MMIO register offsets (`enum PipeRegs`), byte offsets from the device base.
pub mod reg {
    /// Write a pipe id here to submit its pending command.
    pub const CMD: u32 = 0;
    /// High 32 bits of the signalled-pipe buffer physical address.
    pub const SIGNAL_BUFFER_HIGH: u32 = 4;
    /// Low 32 bits of the signalled-pipe buffer physical address.
    pub const SIGNAL_BUFFER: u32 = 8;
    /// Capacity of the signalled-pipe buffer (in entries).
    pub const SIGNAL_BUFFER_COUNT: u32 = 12;
    /// Read the status word of the last submitted command.
    pub const STATUS: u32 = 16;
    /// High 32 bits of the open-command parameter buffer physical address.
    pub const OPEN_BUFFER_HIGH: u32 = 20;
    /// Low 32 bits of the open-command parameter buffer physical address.
    pub const OPEN_BUFFER: u32 = 24;
    /// Driver/device version handshake register.
    pub const VERSION: u32 = 36;
    /// Read to claim the number of signalled pipes pending.
    pub const GET_SIGNALLED: u32 = 48;
}

/// Command codes (`enum PipeCmdCode`), written to `command.cmd`.
#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PipeCmd {
    /// Open a pipe; the host assigns resources for `command.id`.
    Open         = 1,
    /// Close a pipe.
    Close        = 2,
    /// Poll a pipe; status carries [`poll`] flags.
    Poll         = 3,
    /// Write guest buffers to the host service.
    Write        = 4,
    /// Arm a wake-on-write notification.
    WakeOnWrite  = 5,
    /// Read host service bytes into guest buffers.
    Read         = 6,
    /// Arm a wake-on-read notification.
    WakeOnRead   = 7,
    /// Arm a wake-on-DMA-complete notification.
    WakeOnDoneIo = 8,
}

/// Poll flags returned in the status of [`PipeCmd::Poll`] (`enum PipePollFlags`).
pub mod poll {
    /// Pipe is readable.
    pub const IN: i32 = 1 << 0;
    /// Pipe is writable.
    pub const OUT: i32 = 1 << 1;
    /// Pipe hang-up (host closed).
    pub const HUP: i32 = 1 << 2;
}

/// Host wake flags (`enum PipeWakeFlags`), delivered via the signalled buffer.
pub mod wake {
    /// Host closed the pipe.
    pub const CLOSED: u32 = 1 << 0;
    /// Pipe became readable.
    pub const READ: u32 = 1 << 1;
    /// Pipe became writable.
    pub const WRITE: u32 = 1 << 2;
    /// Unlock this pipe's DMA buffer.
    pub const UNLOCK_DMA: u32 = 1 << 3;
    /// Unlock a shared pipe's DMA buffer.
    pub const UNLOCK_DMA_SHARED: u32 = 1 << 4;
}

/// Negative status words the host writes (`enum PipeErrors`).
pub mod error {
    /// Invalid argument.
    pub const INVAL: i32 = -1;
    /// Try again (would block).
    pub const AGAIN: i32 = -2;
    /// Out of memory.
    pub const NOMEM: i32 = -3;
    /// I/O error.
    pub const IO: i32 = -4;
}

/// Byte offsets of the fields in `struct goldfish_pipe_command` (the per-pipe
/// shared command buffer). The read/write parameter union starts at 16.
pub mod cmd_offset {
    /// `s32 cmd`.
    pub const CMD: usize = 0;
    /// `s32 id`.
    pub const ID: usize = 4;
    /// `s32 status` (host writes).
    pub const STATUS: usize = 8;
    /// `u32 rw_params.buffers_count`.
    pub const BUFFERS_COUNT: usize = 16;
    /// `s32 rw_params.consumed_size` (host writes).
    pub const CONSUMED_SIZE: usize = 20;
    /// `u64 rw_params.ptrs[MAX_BUFFERS_PER_COMMAND]`.
    pub const PTRS: usize = 24;
    /// `u32 rw_params.sizes[MAX_BUFFERS_PER_COMMAND]`.
    pub const SIZES: usize = PTRS + (super::MAX_BUFFERS_PER_COMMAND as usize) * 8;
    /// Total size of the command buffer with the full 336-buffer parameter set.
    pub const SIZE: usize = SIZES + (super::MAX_BUFFERS_PER_COMMAND as usize) * 4;
}

/// A transport to the emulator host pipe device.
///
/// The implementor owns the MMIO mapping and the shared pages. [`submit`] must
/// publish `command` into the per-pipe shared command buffer, ring the host
/// (write `id` to [`reg::CMD`]), wait for completion, and return the host status
/// word. It is called from sleepable syscall context.
///
/// [`submit`]: HostChannel::submit
pub trait HostChannel: Send + Sync {
    /// Submit the encoded command buffer for pipe `id`; return the host status.
    fn submit(&self, id: u32, command: &[u8]) -> i32;
    /// Negotiated maximum scatter-gather buffers per command (≤ 336).
    fn rw_params_max_count(&self) -> u32 {
        MAX_BUFFERS_PER_COMMAND
    }
}

/// Writes a little-endian `i32` at `offset` in a command buffer.
fn put_i32(buf: &mut [u8], offset: usize, value: i32) {
    buf[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

/// Writes a little-endian `u32` at `offset` in a command buffer.
fn put_u32(buf: &mut [u8], offset: usize, value: u32) {
    buf[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

/// Reads a little-endian `i32` at `offset` in a command buffer.
fn get_i32(buf: &[u8], offset: usize) -> i32 {
    i32::from_le_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
    ])
}

/// Encodes a command header (`cmd`, `id`) into a shared command buffer.
///
/// The buffer must be at least [`cmd_offset::SIZE`] bytes; the status field is
/// pre-set to [`error::INVAL`] so a host that never writes it surfaces as an
/// error rather than a stale success (mirrors the Linux driver's defensive
/// init). The read/write parameter count is cleared.
pub fn encode_header(buf: &mut [u8], id: u32, cmd: PipeCmd) -> VfsResult<()> {
    if buf.len() < cmd_offset::SIZE {
        return Err(VfsError::InvalidInput);
    }
    put_i32(buf, cmd_offset::CMD, cmd as i32);
    put_i32(buf, cmd_offset::ID, id as i32);
    put_i32(buf, cmd_offset::STATUS, error::INVAL);
    put_u32(buf, cmd_offset::BUFFERS_COUNT, 0);
    put_i32(buf, cmd_offset::CONSUMED_SIZE, 0);
    Ok(())
}

/// Encodes the scatter-gather parameter set for a read/write command.
///
/// `ptrs`/`sizes` are the guest buffer addresses and lengths (the host
/// translates guest addresses to host ones). The count is bounded by the
/// negotiated `max_count`; exceeding it is an error rather than a silent
/// truncation that would desynchronise the host.
pub fn encode_rw_params(
    buf: &mut [u8],
    ptrs: &[u64],
    sizes: &[u32],
    max_count: u32,
) -> VfsResult<()> {
    if ptrs.len() != sizes.len() {
        return Err(VfsError::InvalidInput);
    }
    let count = ptrs.len();
    if count as u32 > max_count || count as u32 > MAX_BUFFERS_PER_COMMAND {
        return Err(VfsError::InvalidInput);
    }
    if buf.len() < cmd_offset::SIZE {
        return Err(VfsError::InvalidInput);
    }
    put_u32(buf, cmd_offset::BUFFERS_COUNT, count as u32);
    for (i, (&ptr, &size)) in ptrs.iter().zip(sizes.iter()).enumerate() {
        let poff = cmd_offset::PTRS + i * 8;
        buf[poff..poff + 8].copy_from_slice(&ptr.to_le_bytes());
        let soff = cmd_offset::SIZES + i * 4;
        put_u32(buf, soff, size);
    }
    Ok(())
}

/// Maps a host status word to a syscall result.
///
/// Non-negative status is a byte count (read/write consumed size or poll
/// flags); the negative [`error`] words map to the corresponding errno.
pub fn status_to_result(status: i32) -> VfsResult<usize> {
    if status >= 0 {
        return Ok(status as usize);
    }
    Err(match status {
        error::INVAL => VfsError::InvalidInput,
        error::AGAIN => VfsError::WouldBlock,
        error::NOMEM => VfsError::NoMemory,
        _ => VfsError::Io,
    })
}

/// Decodes the consumed byte count the host wrote for a read/write command.
pub fn consumed_size(buf: &[u8]) -> i32 {
    get_i32(buf, cmd_offset::CONSUMED_SIZE)
}

/// Decodes the host status word from a completed command buffer.
pub fn command_status(buf: &[u8]) -> i32 {
    get_i32(buf, cmd_offset::STATUS)
}

unittest::path_mod_test!(tests, "../ut-tests/pipe_v2.rs");
