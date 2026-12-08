// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! EROFS on-disk inode decoding (compact 32-byte and extended 64-byte forms).
//!
//! Layout follows Linux `fs/erofs/inode.c` and the reference decoder in zeroemu
//! `src/image/erofs.rs` (Apache-2.0). The inode body is followed by an optional
//! xattr area; `end` marks the byte after that area, where inline data or the
//! compression map begins.

use crate::{
    dev::{le16, le32, le64},
    error::{ErofsError, ErofsResult},
};

/// `i_format` layout: uncompressed, whole blocks at `raw << blkbits`.
pub const LAYOUT_FLAT_PLAIN: u8 = 0;
/// `i_format` layout: LZ4-compressed, full 8-byte-per-lcluster index.
pub const LAYOUT_COMPRESSED_FULL: u8 = 1;
/// `i_format` layout: uncompressed blocks plus a tail stored after the inode.
pub const LAYOUT_FLAT_INLINE: u8 = 2;
/// `i_format` layout: LZ4-compressed, compact (2/4-byte) index.
pub const LAYOUT_COMPRESSED_COMPACT: u8 = 3;

/// A decoded EROFS inode.
///
/// `raw` is layout-dependent: a block address for flat layouts, or a compressed
/// block count for compressed layouts. `end` is the absolute device offset just
/// past the inode body and its xattr area.
#[derive(Clone, Debug)]
pub struct ErofsInode {
    /// Node id (also the VFS inode number).
    pub nid: u64,
    /// POSIX mode (`S_IF*` plus permission bits).
    pub mode: u32,
    /// File size in bytes.
    pub size: u64,
    /// Owner uid.
    pub uid: u32,
    /// Owner gid.
    pub gid: u32,
    /// Hard-link count.
    pub nlink: u32,
    /// Modification time (seconds; build time for compact inodes).
    pub mtime: u64,
    /// Layout-dependent raw block address / device number / compressed count.
    pub raw: u32,
    /// Data layout (`LAYOUT_*`).
    pub layout: u8,
    /// Absolute offset just past the inode body + xattr area.
    pub end: u64,
    /// Size of the xattr area ending at `end`.
    pub xattr_size: u64,
}

impl ErofsInode {
    /// Decodes an inode from its raw on-disk bytes.
    ///
    /// `raw_bytes` must start at the inode body (`pos`) and hold at least 32
    /// bytes, or 64 for the extended form. `pos` is `meta_base + nid * 32`.
    pub fn decode(nid: u64, raw_bytes: &[u8], pos: u64, build_time: u64) -> ErofsResult<Self> {
        if raw_bytes.len() < 32 {
            return Err(ErofsError::InvalidData);
        }
        let format = le16(raw_bytes, 0)?;
        let xattr_icount = le16(raw_bytes, 2)? as u64;
        let xattr_size = if xattr_icount == 0 {
            0
        } else {
            12 + (xattr_icount - 1) * 4
        };
        let layout = ((format >> 1) & 7) as u8;
        let mode = le16(raw_bytes, 4)? as u32;

        if format & 1 == 0 {
            Ok(Self {
                nid,
                mode,
                nlink: le16(raw_bytes, 6)? as u32,
                size: le32(raw_bytes, 8)? as u64,
                raw: le32(raw_bytes, 16)?,
                uid: le16(raw_bytes, 24)? as u32,
                gid: le16(raw_bytes, 26)? as u32,
                mtime: build_time,
                layout,
                end: pos + 32 + xattr_size,
                xattr_size,
            })
        } else {
            if raw_bytes.len() < 64 {
                return Err(ErofsError::InvalidData);
            }
            Ok(Self {
                nid,
                mode,
                size: le64(raw_bytes, 8)?,
                raw: le32(raw_bytes, 16)?,
                uid: le32(raw_bytes, 24)?,
                gid: le32(raw_bytes, 28)?,
                mtime: le64(raw_bytes, 32)?,
                nlink: le32(raw_bytes, 44)?,
                layout,
                end: pos + 64 + xattr_size,
                xattr_size,
            })
        }
    }

    /// Returns the POSIX file-type nibble (`S_IFMT` mask applied).
    pub fn file_type(&self) -> u32 {
        self.mode & 0o170000
    }
}
