// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Byte-granular read-only device abstraction and little-endian decoders.
//!
//! Every layer of the Android image chain (GPT partition, `super` logical
//! partition, EROFS, APEX zip entry) is presented as an [`ErofsDevice`], so the
//! filesystem core never cares what it sits on. The trait is `Send + Sync` and
//! read-only; implementations must be safe to call from sleepable task context.

use alloc::{sync::Arc, vec, vec::Vec};

use crate::error::{ErofsError, ErofsResult};

/// A read-only byte device supporting random access.
pub trait ErofsDevice: Send + Sync {
    /// Total addressable length in bytes.
    fn len(&self) -> u64;

    /// Whether the device addresses zero bytes.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Reads exactly `buf.len()` bytes starting at `offset`.
    ///
    /// # Errors
    /// Returns [`ErofsError::OutOfRange`] when the range exceeds [`Self::len`],
    /// or [`ErofsError::Device`] when the backing store fails.
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> ErofsResult<()>;

    /// Allocates and reads `len` bytes at `offset`.
    ///
    /// Bounds-checks against the device length *before* allocating, so a
    /// malformed image cannot drive an unbounded allocation.
    fn read_vec(&self, offset: u64, len: usize) -> ErofsResult<Vec<u8>> {
        bound_check(offset, len, self.len())?;
        let mut v = vec![0u8; len];
        if len > 0 {
            self.read_exact_at(offset, &mut v)?;
        }
        Ok(v)
    }
}

/// A shared read-only device handle.
pub type Device = Arc<dyn ErofsDevice>;

/// Reads a little-endian `u16` at `off`, bounds-checked.
pub(crate) fn le16(b: &[u8], off: usize) -> ErofsResult<u16> {
    let s = b.get(off..off + 2).ok_or(ErofsError::OutOfRange)?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}

/// Reads a little-endian `u32` at `off`, bounds-checked.
pub(crate) fn le32(b: &[u8], off: usize) -> ErofsResult<u32> {
    let s = b.get(off..off + 4).ok_or(ErofsError::OutOfRange)?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// Reads a little-endian `u64` at `off`, bounds-checked.
pub(crate) fn le64(b: &[u8], off: usize) -> ErofsResult<u64> {
    let s = b.get(off..off + 8).ok_or(ErofsError::OutOfRange)?;
    Ok(u64::from_le_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}

/// Checks that `offset + len` fits inside a device of `size` bytes.
pub(crate) fn bound_check(offset: u64, len: usize, size: u64) -> ErofsResult<()> {
    let end = offset
        .checked_add(len as u64)
        .ok_or(ErofsError::OutOfRange)?;
    if end > size {
        return Err(ErofsError::OutOfRange);
    }
    Ok(())
}

/// Bytes already in memory (a decompressed APEX payload, or a test fixture).
pub struct MemDevice(pub Arc<[u8]>);

impl MemDevice {
    /// Wraps owned bytes as a device.
    #[expect(
        clippy::new_ret_no_self,
        reason = "CG-024-lint-exceptions: constructor returns the shared Arc device handle"
    )]
    pub fn new(bytes: Vec<u8>) -> Device {
        Arc::new(Self(bytes.into()))
    }
}

impl ErofsDevice for MemDevice {
    fn len(&self) -> u64 {
        self.0.len() as u64
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> ErofsResult<()> {
        bound_check(offset, buf.len(), self.len())?;
        let start = usize::try_from(offset).map_err(|_| ErofsError::OutOfRange)?;
        let src = self
            .0
            .get(start..start + buf.len())
            .ok_or(ErofsError::OutOfRange)?;
        buf.copy_from_slice(src);
        Ok(())
    }
}

/// A device assembled from sorted extents of another device.
///
/// Each extent is `(logical_start, length, physical_start)`; a `None` physical
/// start reads as zeroes (the LP `TARGET_ZERO` extent). Ranges must be sorted
/// and non-overlapping; unlisted gaps are not addressable.
pub struct ExtentDevice {
    inner: Device,
    extents: Vec<(u64, u64, Option<u64>)>,
    len: u64,
}

impl ExtentDevice {
    /// Builds an extent-mapped device. The caller supplies sorted extents.
    #[expect(
        clippy::new_ret_no_self,
        reason = "CG-024-lint-exceptions: constructor returns the shared Arc device handle"
    )]
    pub fn new(inner: Device, extents: Vec<(u64, u64, Option<u64>)>) -> Device {
        let len = extents.last().map_or(0, |&(s, l, _)| s + l);
        Arc::new(Self {
            inner,
            extents,
            len,
        })
    }

    /// A contiguous window `[offset, offset + len)` of `inner`.
    pub fn slice(inner: Device, offset: u64, len: u64) -> Device {
        Self::new(inner, vec![(0, len, Some(offset))])
    }
}

impl ErofsDevice for ExtentDevice {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> ErofsResult<()> {
        bound_check(offset, buf.len(), self.len)?;
        let mut done = 0usize;
        while done < buf.len() {
            let pos = offset + done as u64;
            let i = self.extents.partition_point(|&(s, l, _)| s + l <= pos);
            let (start, len, phys) = *self.extents.get(i).ok_or(ErofsError::OutOfRange)?;
            if pos < start {
                return Err(ErofsError::OutOfRange);
            }
            let n = ((start + len - pos) as usize).min(buf.len() - done);
            let dst = &mut buf[done..done + n];
            match phys {
                Some(p) => self.inner.read_exact_at(p + (pos - start), dst)?,
                None => dst.fill(0),
            }
            done += n;
        }
        Ok(())
    }
}
