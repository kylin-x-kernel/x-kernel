// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! EROFS directory block parsing.
//!
//! A directory's data is a sequence of block-sized dirent blocks. Each block
//! starts with a 12-byte header whose `name_off` field (offset 8) encodes the
//! entry count times 12; fixed 12-byte records follow, then the name bytes.
//! Layout follows Linux `fs/erofs/namei.c` and zeroemu `src/image/erofs.rs`
//! (Apache-2.0).

use alloc::{string::String, vec::Vec};

use crate::{
    dev::{le16, le64},
    error::{ErofsError, ErofsResult},
};

/// `EROFS_FT_*` file types stored in a dirent record.
pub const FT_REG_FILE: u8 = 1;
/// Directory.
pub const FT_DIR: u8 = 2;
/// Character device.
pub const FT_CHRDEV: u8 = 3;
/// Block device.
pub const FT_BLKDEV: u8 = 4;
/// FIFO.
pub const FT_FIFO: u8 = 5;
/// Socket.
pub const FT_SOCK: u8 = 6;
/// Symlink.
pub const FT_SYMLINK: u8 = 7;

/// One decoded directory entry.
#[derive(Clone, Debug)]
pub struct ErofsDirEntry {
    /// Entry name (lossy UTF-8, NUL-terminated on disk).
    pub name: String,
    /// Node id of the target inode.
    pub nid: u64,
    /// `EROFS_FT_*` file type.
    pub file_type: u8,
}

/// Parses every dirent block in a directory's raw data.
///
/// `bs` is the filesystem block size. Trailing partial blocks shorter than the
/// 12-byte header are skipped, matching the reference decoder.
pub(crate) fn parse_dir(data: &[u8], bs: usize) -> ErofsResult<Vec<ErofsDirEntry>> {
    let mut out = Vec::new();
    if bs < 12 {
        return Err(ErofsError::InvalidData);
    }
    for blk in data.chunks(bs) {
        if blk.len() < 12 {
            continue;
        }
        let count = (le16(blk, 8)? as usize) / 12;
        for i in 0..count {
            let rec = i * 12;
            let nid = le64(blk, rec)?;
            let start = le16(blk, rec + 8)? as usize;
            let end = if i + 1 < count {
                le16(blk, (i + 1) * 12 + 8)? as usize
            } else {
                blk.len()
            };
            let raw = blk.get(start..end).ok_or(ErofsError::InvalidData)?;
            let name_bytes = raw.split(|&b| b == 0).next().unwrap_or(raw);
            let file_type = *blk.get(rec + 10).ok_or(ErofsError::InvalidData)?;
            out.push(ErofsDirEntry {
                name: String::from_utf8_lossy(name_bytes).into_owned(),
                nid,
                file_type,
            });
        }
    }
    Ok(out)
}
