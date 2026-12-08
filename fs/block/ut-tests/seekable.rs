// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! `SeekableDisk` functional tests over a read-only extent loop.
//!
//! These exercise the guarded `read`/`write`/`flush` paths end to end. The PSI
//! I/O stall guard is inert when no sink is registered and idempotent when one
//! is, so the transfer semantics asserted here hold either way.

use alloc::{sync::Arc, vec, vec::Vec};

use kerrno::{KError, KResult};
use unittest::{assert, assert_eq, def_test};

use super::{
    SeekableDisk,
    loopdev::{LoopBacking, add_extent_loop},
};

struct MemBacking(Vec<u8>);

impl LoopBacking for MemBacking {
    fn len(&self) -> u64 {
        self.0.len() as u64
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> KResult<()> {
        let start = usize::try_from(offset).map_err(|_| KError::InvalidInput)?;
        let end = start.checked_add(buf.len()).ok_or(KError::InvalidInput)?;
        let src = self.0.get(start..end).ok_or(KError::InvalidInput)?;
        buf.copy_from_slice(src);
        Ok(())
    }
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

fn disk(name: &str, len: usize) -> (Arc<block::BlockDevice>, Vec<u8>) {
    let data = pattern(len);
    let dev = add_extent_loop(name.into(), Arc::new(MemBacking(data.clone())))
        .expect("loop device must publish");
    (dev, data)
}

#[def_test]
fn seekable_read_spans_blocks_and_flushes() {
    let (dev, data) = disk("seekable-read", 2048);
    let mut cur = SeekableDisk::new(dev).expect("cursor buffers");
    let mut buf = vec![0u8; 1024];
    let n = cur.read(&mut buf).expect("read");
    assert_eq!(n, 1024);
    assert_eq!(&buf[..], &data[..1024]);
    // A second read crosses the remaining blocks and the partial tail.
    let n = cur.read(&mut buf).expect("read tail");
    assert_eq!(n, 1024);
    assert_eq!(&buf[..], &data[1024..2048]);
    cur.flush().expect("flush is a no-op on the read-only loop");
}

#[def_test]
fn seekable_set_position_rewind_rereads() {
    let (dev, data) = disk("seekable-rewind", 1024);
    let mut cur = SeekableDisk::new(dev).expect("cursor buffers");
    let mut buf = vec![0u8; 512];
    cur.read(&mut buf).expect("first read");
    cur.set_position(0).expect("rewind flushes");
    let n = cur.read(&mut buf).expect("reread");
    assert_eq!(n, 512);
    assert_eq!(&buf[..], &data[..512]);
}

#[def_test]
fn seekable_write_on_readonly_loop_errors_after_guard() {
    let (dev, _data) = disk("seekable-wo", 512);
    let mut cur = SeekableDisk::new(dev).expect("cursor buffers");
    let buf = [7u8; 512];
    // The Io stall guard is taken, then the read-only backing rejects the write.
    assert!(cur.write(&buf).is_err());
}
