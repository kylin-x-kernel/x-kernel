// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! dm-linear and dm-zero targets.
//!
//! `linear` maps a logical byte range onto a contiguous physical range of a
//! backing byte device (the `super` partition for Android logical partitions).
//! `zero` returns zeroes for its whole range (Android LP `ZERO` extents). Both
//! are read-only, matching the bring-up posture.

use alloc::sync::Arc;

use block::{DriverError, DriverResult};

use super::DmTarget;
use crate::loopdev::LoopBacking;

/// dm-linear: logical `[0, len)` → backing `[phys_offset, phys_offset + len)`.
pub struct LinearTarget {
    backing: Arc<dyn LoopBacking>,
    phys_offset: u64,
    len: u64,
}

impl LinearTarget {
    /// Maps `len` logical bytes onto `backing` starting at `phys_offset`.
    ///
    /// # Errors
    ///
    /// Returns [`DriverError::InvalidInput`] when the physical range exceeds the
    /// backing length or `len` is zero.
    pub fn new(backing: Arc<dyn LoopBacking>, phys_offset: u64, len: u64) -> DriverResult<Self> {
        let end = phys_offset
            .checked_add(len)
            .ok_or(DriverError::InvalidInput)?;
        if len == 0 || end > backing.len() {
            return Err(DriverError::InvalidInput);
        }
        Ok(Self {
            backing,
            phys_offset,
            len,
        })
    }
}

impl DmTarget for LinearTarget {
    fn len_bytes(&self) -> u64 {
        self.len
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> DriverResult<()> {
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or(DriverError::InvalidInput)?;
        if end > self.len {
            return Err(DriverError::InvalidInput);
        }
        self.backing
            .read_at(self.phys_offset + offset, buf)
            .map_err(|_| DriverError::Io)
    }

    fn kind(&self) -> &'static str {
        "linear"
    }
}

/// dm-zero: reads return zeroes for the whole logical range.
pub struct ZeroTarget {
    len: u64,
}

impl ZeroTarget {
    /// A zero range of `len` bytes.
    ///
    /// # Errors
    ///
    /// Returns [`DriverError::InvalidInput`] for a zero length.
    pub fn new(len: u64) -> DriverResult<Self> {
        if len == 0 {
            return Err(DriverError::InvalidInput);
        }
        Ok(Self { len })
    }
}

impl DmTarget for ZeroTarget {
    fn len_bytes(&self) -> u64 {
        self.len
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> DriverResult<()> {
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or(DriverError::InvalidInput)?;
        if end > self.len {
            return Err(DriverError::InvalidInput);
        }
        buf.fill(0);
        Ok(())
    }

    fn kind(&self) -> &'static str {
        "zero"
    }
}

unittest::path_mod_test!(tests, "../../ut-tests/dm/linear.rs");
