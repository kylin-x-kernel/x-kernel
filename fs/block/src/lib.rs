// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Filesystem adapters for block devices.
//!
//! The block subsystem owns [`block::Gendisk`] and [`block::BlockDevice`],
//! including their publication and `dev_t` lookup. This crate only contains
//! filesystem-facing adapters that do not belong to the block core itself.

#![cfg_attr(any(not(test), doc), no_std)]

extern crate alloc;

pub mod dm;
pub mod gpt;
pub mod loopdev;

use alloc::sync::Arc;
use core::mem;

use block::{BlockDevice, DriverResult};
use kalloc_types::{AllocFlags, KBox};
use kerrno::KResult;

/// Consume `cnt` bytes from the front of a slice.
fn take<'a>(buf: &mut &'a [u8], cnt: usize) -> &'a [u8] {
    let (first, rem) = buf.split_at(cnt);
    *buf = rem;
    first
}

/// Consume `cnt` bytes from the front of a mutable slice.
fn take_mut<'a>(buf: &mut &'a mut [u8], cnt: usize) -> &'a mut [u8] {
    // `mem::take` lets the returned prefix retain the input slice lifetime.
    let (first, rem) = mem::take(buf).split_at_mut(cnt);
    *buf = rem;
    first
}

/// G43 read-in fidelity verifier: re-reads the just-completed read-in sectors
/// synchronously and compares them against the folio bytes the asynchronous
/// device access filled. `captured` holds `(kernel_direct_map_ptr, len)` of each
/// bio vector's folio bytes, sampled before submission. A mismatch proves the
/// async read-in corrupted the folio (worker race / partial data); the synchronous
/// re-read after completion is the known-good reference. Gated by the caller.
pub fn verify_readin_data(device: &Arc<BlockDevice>, sector: u64, captured: &[(usize, usize)]) {
    let total: usize = captured.iter().map(|(_, len)| len).sum();
    if total == 0 {
        return;
    }
    let mut bounce = alloc::vec![0u8; total];
    if device.read_sectors(sector, &mut bounce).is_err() {
        return;
    }
    let mut off = 0usize;
    for &(ptr, len) in captured {
        // SAFETY: `ptr` is the kernel direct-map address of a resident, uptodate
        // folio page captured from the bio vector before submission. The folio
        // stays resident and referenced through verification; the slice covers
        // exactly the bytes the device read into this vector.
        let folio = unsafe { core::slice::from_raw_parts(ptr as *const u8, len) };
        let expect = &bounce[off..off + len];
        if folio != expect {
            let first = folio
                .iter()
                .zip(expect)
                .position(|(a, b)| a != b)
                .unwrap_or(0);
            log::warn!(
                "G43CORRUPT sector={sector} ptr={ptr:#x} off={off} first={first} folio={:#x} \
                 expect={:#x}",
                folio[first],
                expect[first]
            );
        }
        off += len;
    }
}

/// A byte cursor over a block device.
pub struct SeekableDisk {
    dev: Arc<BlockDevice>,
    block_id: u64,
    offset: usize,
    block_size_log2: u8,
    read_buffer: KBox<[u8]>,
    write_buffer: KBox<[u8]>,
    /// Whether the current write buffer contains uncommitted changes.
    ///
    /// When `offset == 0`, this is always false.
    write_buffer_dirty: bool,
}

impl SeekableDisk {
    /// Creates a byte cursor in sleepable, reclaim-safe task context.
    /// Returns an allocation error before any device IO if either buffer fails.
    pub fn new(dev: Arc<BlockDevice>) -> KResult<Self> {
        Self::new_with_flags(dev, AllocFlags::KERNEL)
    }

    /// Creates a cursor with explicit buffer allocation permissions.
    /// Context constraints match KBox allocation; flags do not constrain later
    /// device IO. On failure, previously allocated storage is released.
    pub fn new_with_flags(dev: Arc<BlockDevice>, flags: AllocFlags) -> KResult<Self> {
        assert!(dev.block_size().is_power_of_two());
        let block_size_log2 = dev.block_size().trailing_zeros() as u8;
        let read_buffer = KBox::new_slice_with_flags(0u8, dev.block_size(), flags)?;
        let write_buffer = KBox::new_slice_with_flags(0u8, dev.block_size(), flags)?;
        Ok(Self {
            dev,
            block_id: 0,
            offset: 0,
            block_size_log2,
            read_buffer,
            write_buffer,
            write_buffer_dirty: false,
        })
    }

    /// Returns the disk size in bytes.
    pub fn size(&self) -> u64 {
        self.dev.size()
    }

    /// Returns the block size in bytes.
    pub fn block_size(&self) -> usize {
        1 << self.block_size_log2
    }

    /// Returns the current byte position.
    pub fn position(&self) -> u64 {
        (self.block_id << self.block_size_log2) + self.offset as u64
    }

    /// Sets the current byte position.
    pub fn set_position(&mut self, pos: u64) -> DriverResult<()> {
        self.flush()?;
        self.block_id = pos >> self.block_size_log2;
        self.offset = pos as usize & (self.block_size() - 1);
        Ok(())
    }

    /// Writes pending buffered data and flushes the backing device.
    ///
    /// The device write/flush is a submit→completion wait, so it is billed as
    /// an I/O stall for PSI. The guard is inert when PSI is disabled and
    /// idempotent when nested inside an already-marked `read`/`write`.
    pub fn flush(&mut self) -> DriverResult<()> {
        let _stall = ktask::stall_guard(ktask::StallResource::Io);
        if self.write_buffer_dirty {
            self.dev.write_block(self.block_id, &self.write_buffer)?;
            self.write_buffer_dirty = false;
        }
        self.dev.flush()
    }

    fn read_partial(&mut self, buf: &mut &mut [u8]) -> DriverResult<usize> {
        self.flush()?;
        self.dev.read_block(self.block_id, &mut self.read_buffer)?;

        let data = &self.read_buffer[self.offset..];
        let length = buf.len().min(data.len());
        take_mut(buf, length).copy_from_slice(&data[..length]);

        self.offset += length;
        if self.offset == self.block_size() {
            self.block_id += 1;
            self.offset = 0;
        }
        Ok(length)
    }

    /// Reads bytes at the current cursor and advances it.
    ///
    /// The backing `read_block` calls are submit→completion waits, billed as an
    /// I/O stall for PSI across the whole transfer (inert when PSI is off).
    pub fn read(&mut self, mut buf: &mut [u8]) -> DriverResult<usize> {
        let _stall = ktask::stall_guard(ktask::StallResource::Io);
        let mut read = 0;
        if self.offset != 0 {
            read += self.read_partial(&mut buf)?;
        }
        if buf.len() >= self.block_size() {
            let blocks = buf.len() >> self.block_size_log2;
            let length = blocks << self.block_size_log2;
            self.dev
                .read_block(self.block_id, take_mut(&mut buf, length))?;
            read += length;
            self.block_id += blocks as u64;
        }
        if !buf.is_empty() {
            read += self.read_partial(&mut buf)?;
        }
        Ok(read)
    }

    fn write_partial(&mut self, buf: &mut &[u8]) -> DriverResult<usize> {
        if !self.write_buffer_dirty {
            self.dev.read_block(self.block_id, &mut self.write_buffer)?;
            self.write_buffer_dirty = true;
        }

        let data = &mut self.write_buffer[self.offset..];
        let length = buf.len().min(data.len());
        data[..length].copy_from_slice(take(buf, length));

        self.offset += length;
        if self.offset == self.block_size() {
            self.flush()?;
            self.block_id += 1;
            self.offset = 0;
        }
        Ok(length)
    }

    /// Writes bytes at the current cursor and advances it.
    ///
    /// The backing `write_block`/read-modify-write calls are submit→completion
    /// waits, billed as an I/O stall for PSI across the whole transfer (inert
    /// when PSI is off).
    pub fn write(&mut self, mut buf: &[u8]) -> DriverResult<usize> {
        let _stall = ktask::stall_guard(ktask::StallResource::Io);
        let mut written = 0;
        if self.offset != 0 {
            written += self.write_partial(&mut buf)?;
        }
        if buf.len() >= self.block_size() {
            let blocks = buf.len() >> self.block_size_log2;
            let length = blocks << self.block_size_log2;
            self.dev
                .write_block(self.block_id, take(&mut buf, length))?;
            written += length;
            self.block_id += blocks as u64;
        }
        if !buf.is_empty() {
            written += self.write_partial(&mut buf)?;
        }
        Ok(written)
    }
}

unittest::path_mod_test!(tests, "../ut-tests/seekable.rs");
