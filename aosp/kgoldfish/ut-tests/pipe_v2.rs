// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Pure goldfish-pipe v2 protocol framing (no MMIO / host).

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use kvfs::VfsError;
use unittest::{assert, assert_eq, def_test};

use super::{
    HostChannel, MAX_BUFFERS_PER_COMMAND, PipeCmd, cmd_offset, command_status, consumed_size,
    encode_header, encode_rw_params, error, poll, reg, status_to_result, wake,
};

fn buf() -> Vec<u8> {
    vec![0u8; cmd_offset::SIZE]
}

fn i32_at(buf: &[u8], off: usize) -> i32 {
    i32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn u32_at(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn u64_at(buf: &[u8], off: usize) -> u64 {
    let mut b = [0u8; 8];
    b.copy_from_slice(&buf[off..off + 8]);
    u64::from_le_bytes(b)
}

#[def_test]
fn command_buffer_size_matches_reference_layout() {
    // 16-byte header + 8-byte rw prefix + 336*8 ptrs + 336*4 sizes.
    assert_eq!(cmd_offset::SIZE, 16 + 8 + 336 * 8 + 336 * 4);
    assert_eq!(cmd_offset::PTRS, 24);
    assert_eq!(cmd_offset::SIZES, 24 + 336 * 8);
}

#[def_test]
fn register_and_command_constants_match_qemu_header() {
    assert_eq!(reg::CMD, 0);
    assert_eq!(reg::STATUS, 16);
    assert_eq!(reg::VERSION, 36);
    assert_eq!(reg::GET_SIGNALLED, 48);
    assert_eq!(PipeCmd::Open as i32, 1);
    assert_eq!(PipeCmd::Close as i32, 2);
    assert_eq!(PipeCmd::Poll as i32, 3);
    assert_eq!(PipeCmd::Write as i32, 4);
    assert_eq!(PipeCmd::Read as i32, 6);
    assert_eq!(poll::IN | poll::OUT | poll::HUP, 7);
    assert_eq!(wake::CLOSED, 1);
    assert_eq!(error::INVAL, -1);
    assert_eq!(error::AGAIN, -2);
}

#[def_test]
fn encode_header_writes_cmd_id_and_defensive_status() {
    let mut b = buf();
    encode_header(&mut b, 42, PipeCmd::Write).unwrap();
    assert_eq!(i32_at(&b, cmd_offset::CMD), PipeCmd::Write as i32);
    assert_eq!(i32_at(&b, cmd_offset::ID), 42);
    // Status pre-set to INVAL so an unwritten host status is an error.
    assert_eq!(i32_at(&b, cmd_offset::STATUS), error::INVAL);
    assert_eq!(u32_at(&b, cmd_offset::BUFFERS_COUNT), 0);
    assert_eq!(i32_at(&b, cmd_offset::CONSUMED_SIZE), 0);
}

#[def_test]
fn encode_header_rejects_short_buffer() {
    let mut small = vec![0u8; cmd_offset::SIZE - 1];
    assert!(encode_header(&mut small, 1, PipeCmd::Open).is_err());
}

#[def_test]
fn encode_rw_params_writes_scatter_gather_set() {
    let mut b = buf();
    encode_header(&mut b, 7, PipeCmd::Read).unwrap();
    let ptrs = [0x1000u64, 0x2000, 0x3000];
    let sizes = [16u32, 32, 64];
    encode_rw_params(&mut b, &ptrs, &sizes, MAX_BUFFERS_PER_COMMAND).unwrap();
    assert_eq!(u32_at(&b, cmd_offset::BUFFERS_COUNT), 3);
    for i in 0..3 {
        assert_eq!(u64_at(&b, cmd_offset::PTRS + i * 8), ptrs[i]);
        assert_eq!(u32_at(&b, cmd_offset::SIZES + i * 4), sizes[i]);
    }
}

#[def_test]
fn encode_rw_params_rejects_mismatched_lengths() {
    let mut b = buf();
    let err = encode_rw_params(&mut b, &[1, 2], &[1], MAX_BUFFERS_PER_COMMAND).unwrap_err();
    assert_eq!(err, VfsError::InvalidInput);
}

#[def_test]
fn encode_rw_params_rejects_over_negotiated_max() {
    let mut b = buf();
    let ptrs = [0u64; 4];
    let sizes = [0u32; 4];
    // Negotiated max of 2 rejects a 4-buffer command rather than truncating.
    assert!(encode_rw_params(&mut b, &ptrs, &sizes, 2).is_err());
    // The absolute device cap also binds.
    let big_ptrs = vec![0u64; (MAX_BUFFERS_PER_COMMAND + 1) as usize];
    let big_sizes = vec![0u32; (MAX_BUFFERS_PER_COMMAND + 1) as usize];
    assert!(encode_rw_params(&mut b, &big_ptrs, &big_sizes, MAX_BUFFERS_PER_COMMAND).is_err());
}

#[def_test]
fn status_to_result_maps_counts_and_errnos() {
    assert_eq!(status_to_result(0).unwrap(), 0);
    assert_eq!(status_to_result(123).unwrap(), 123);
    assert_eq!(status_to_result(error::INVAL).unwrap_err(), VfsError::InvalidInput);
    assert_eq!(status_to_result(error::AGAIN).unwrap_err(), VfsError::WouldBlock);
    assert_eq!(status_to_result(error::NOMEM).unwrap_err(), VfsError::NoMemory);
    assert_eq!(status_to_result(error::IO).unwrap_err(), VfsError::Io);
    // Unknown negative words fall back to I/O error.
    assert_eq!(status_to_result(-99).unwrap_err(), VfsError::Io);
}

#[def_test]
fn consumed_size_and_status_decode_host_writes() {
    let mut b = buf();
    b[cmd_offset::CONSUMED_SIZE..cmd_offset::CONSUMED_SIZE + 4]
        .copy_from_slice(&77i32.to_le_bytes());
    b[cmd_offset::STATUS..cmd_offset::STATUS + 4].copy_from_slice(&5i32.to_le_bytes());
    assert_eq!(consumed_size(&b), 77);
    assert_eq!(command_status(&b), 5);
}

/// A mock host channel that records submitted commands and returns a canned
/// status, so the framing a transport would carry is verified without MMIO.
struct MockChannel {
    commands: ksync::Mutex<Vec<(u32, i32, u32)>>,
    status: i32,
}

impl HostChannel for MockChannel {
    fn submit(&self, id: u32, command: &[u8]) -> i32 {
        let cmd = i32_at(command, cmd_offset::CMD);
        let count = u32_at(command, cmd_offset::BUFFERS_COUNT);
        self.commands.lock().push((id, cmd, count));
        self.status
    }
}

#[def_test]
fn host_channel_carries_open_write_read_close_sequence() {
    let chan = Arc::new(MockChannel { commands: ksync::Mutex::new(Vec::new()), status: 0 });
    let mut b = buf();

    encode_header(&mut b, 1, PipeCmd::Open).unwrap();
    assert_eq!(chan.submit(1, &b), 0);

    encode_header(&mut b, 1, PipeCmd::Write).unwrap();
    encode_rw_params(&mut b, &[0xabc], &[8], MAX_BUFFERS_PER_COMMAND).unwrap();
    assert_eq!(chan.submit(1, &b), 0);

    encode_header(&mut b, 1, PipeCmd::Read).unwrap();
    encode_rw_params(&mut b, &[0xdef], &[16], MAX_BUFFERS_PER_COMMAND).unwrap();
    assert_eq!(chan.submit(1, &b), 0);

    encode_header(&mut b, 1, PipeCmd::Close).unwrap();
    assert_eq!(chan.submit(1, &b), 0);

    let cmds = chan.commands.lock();
    assert_eq!(cmds.len(), 4);
    assert_eq!(cmds[0], (1, PipeCmd::Open as i32, 0));
    assert_eq!(cmds[1], (1, PipeCmd::Write as i32, 1));
    assert_eq!(cmds[2], (1, PipeCmd::Read as i32, 1));
    assert_eq!(cmds[3], (1, PipeCmd::Close as i32, 0));
}

#[def_test]
fn host_channel_propagates_error_status() {
    let chan = Arc::new(MockChannel { commands: ksync::Mutex::new(Vec::new()), status: error::AGAIN });
    let mut b = buf();
    encode_header(&mut b, 2, PipeCmd::Read).unwrap();
    let status = chan.submit(2, &b);
    assert_eq!(status_to_result(status).unwrap_err(), VfsError::WouldBlock);
}
