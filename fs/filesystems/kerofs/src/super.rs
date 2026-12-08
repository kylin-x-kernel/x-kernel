// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Read-only EROFS core: superblock, inode lookup, file reads and the
//! compressed-extent index decoder.
//!
//! The on-disk format and the compressed read path follow Linux `fs/erofs`
//! (`super.c`, `inode.c`, `zmap.c`) and the reference implementation in zeroemu
//! `src/image/erofs.rs` (Apache-2.0, commit 752b8ca9). This baseline supports
//! flat-plain, flat-inline and LZ4-compressed (full and compact index) files.
//! It deliberately keeps no mutable cache: the parsed superblock is immutable
//! and the backing [`ErofsDevice`] is `Sync`, so the core needs no lock.

use alloc::{vec, vec::Vec};

use crate::{
    compress::decompress_into,
    dev::{Device, le16, le32, le64},
    dir::{ErofsDirEntry, parse_dir},
    error::{ErofsError, ErofsResult},
    inode::{
        ErofsInode, LAYOUT_COMPRESSED_COMPACT, LAYOUT_COMPRESSED_FULL, LAYOUT_FLAT_INLINE,
        LAYOUT_FLAT_PLAIN,
    },
};

/// Superblock magic (`EROFS_SUPER_MAGIC`).
const MAGIC: u32 = 0xe0f5_e1e2;
/// Superblock byte offset on the device.
const SUPER_OFFSET: u64 = 1024;

const FEATURE_INCOMPAT_ZERO_PADDING: u32 = 0x1;
const FEATURE_INCOMPAT_FRAGMENTS: u32 = 0x20;
const FEATURE_INCOMPAT_XATTR_PREFIXES: u32 = 0x40;
const FEATURE_COMPAT_PLAIN_XATTR_PFX: u32 = 0x10;

/// `e_name_index` bit selecting the long-name prefix table.
const XATTR_LONG_PREFIX: u8 = 0x80;

const LCLUSTER_PLAIN: u8 = 0;
const LCLUSTER_HEAD1: u8 = 1;
const LCLUSTER_NONHEAD: u8 = 2;
const LCLUSTER_HEAD2: u8 = 3;
/// First NONHEAD lcluster of a big pcluster stores its block count in delta[0].
const LI_D0_CBLKCNT: u32 = 1 << 11;

const ADVISE_COMPACTED_2B: u16 = 0x0001;
const ADVISE_BIG_PCLUSTER_1: u16 = 0x0002;
const ADVISE_BIG_PCLUSTER_2: u16 = 0x0004;
/// Inline / interlaced / fragment pclusters are not implemented.
const ADVISE_UNSUPPORTED: u16 = 0x0008 | 0x0010 | 0x0020;

const ALGORITHM_LZ4: u8 = 0;

/// One compressed extent of a file, running up to the next extent's `start`.
#[derive(Clone, Copy, Debug)]
struct Extent {
    start: u64,
    pblk: u32,
    blocks: u16,
    kind: u8,
}

/// One logical lcluster decoded from a compression index.
#[derive(Clone, Copy, Debug)]
struct Lcluster {
    kind: u8,
    clusterofs: u32,
    pblk: u64,
    cblkcnt: Option<u32>,
}

/// A mounted read-only EROFS filesystem image.
pub struct Erofs {
    dev: Device,
    blkbits: u32,
    meta_base: u64,
    root_nid: u64,
    build_time: u64,
    zero_padding: bool,
    xattr_base: u64,
    prefixes: Vec<(u8, Vec<u8>)>,
}

impl Erofs {
    /// Parses the superblock at offset 1024 and prepares the reader.
    pub fn open(dev: Device) -> ErofsResult<Self> {
        let sb = dev.read_vec(SUPER_OFFSET, 128)?;
        if le32(&sb, 0)? != MAGIC {
            return Err(ErofsError::BadMagic);
        }
        let blkbits = sb[12] as u32;
        if !(9..=16).contains(&blkbits) {
            return Err(ErofsError::Unsupported);
        }
        let compat = le32(&sb, 8)?;
        let incompat = le32(&sb, 80)?;
        let mut fs = Self {
            blkbits,
            meta_base: (le32(&sb, 40)? as u64) << blkbits,
            root_nid: le16(&sb, 14)? as u64,
            build_time: le64(&sb, 24)?,
            zero_padding: incompat & FEATURE_INCOMPAT_ZERO_PADDING != 0,
            xattr_base: (le32(&sb, 44)? as u64) << blkbits,
            prefixes: Vec::new(),
            dev,
        };
        if sb[91] > 0 && incompat & FEATURE_INCOMPAT_XATTR_PREFIXES != 0 {
            let packed = (incompat & FEATURE_INCOMPAT_FRAGMENTS != 0
                && compat & FEATURE_COMPAT_PLAIN_XATTR_PFX == 0)
                .then(|| le64(&sb, 96))
                .transpose()?
                .filter(|&nid| nid != 0);
            fs.prefixes = fs.long_prefixes(sb[91] as usize, le32(&sb, 92)? as u64 * 4, packed)?;
        }
        Ok(fs)
    }

    /// Filesystem block size in bytes.
    pub fn block_size(&self) -> u64 {
        1u64 << self.blkbits
    }

    /// Total addressable bytes of the backing device.
    pub fn device_len(&self) -> u64 {
        self.dev.len()
    }

    /// Root directory node id.
    pub fn root_nid(&self) -> u64 {
        self.root_nid
    }

    /// Reads and decodes the inode with node id `nid`.
    pub fn inode(&self, nid: u64) -> ErofsResult<ErofsInode> {
        let pos = self
            .meta_base
            .checked_add(nid.checked_mul(32).ok_or(ErofsError::OutOfRange)?)
            .ok_or(ErofsError::OutOfRange)?;
        let avail = self.dev.len().saturating_sub(pos) as usize;
        let raw = self.dev.read_vec(pos, 64.min(avail))?;
        ErofsInode::decode(nid, &raw, pos, self.build_time)
    }

    /// Reads a whole inode's contents (used for directories and symlinks).
    pub fn read(&self, ino: &ErofsInode) -> ErofsResult<Vec<u8>> {
        // Directory/symlink data cannot exceed the image; bound the allocation
        // so a corrupt size field cannot drive an unbounded allocate.
        if ino.size > self.dev.len() {
            return Err(ErofsError::InvalidData);
        }
        let len = usize::try_from(ino.size).map_err(|_| ErofsError::OutOfRange)?;
        let mut v = vec![0u8; len];
        let n = self.read_range(ino, 0, &mut v)?;
        v.truncate(n);
        Ok(v)
    }

    /// Reads up to `buf.len()` bytes of `ino` starting at `off`.
    pub fn read_range(&self, ino: &ErofsInode, off: u64, buf: &mut [u8]) -> ErofsResult<usize> {
        let n = ino.size.saturating_sub(off).min(buf.len() as u64) as usize;
        let buf = &mut buf[..n];
        if n == 0 {
            return Ok(0);
        }
        let bs = self.block_size();
        match ino.layout {
            LAYOUT_FLAT_PLAIN => {
                let base = (ino.raw as u64) << self.blkbits;
                self.dev.read_exact_at(base + off, buf)?;
            }
            LAYOUT_FLAT_INLINE => {
                let full = ino.size / bs * bs;
                let in_blocks = full.saturating_sub(off).min(n as u64) as usize;
                let (head, tail) = buf.split_at_mut(in_blocks);
                if in_blocks > 0 {
                    self.dev
                        .read_exact_at(((ino.raw as u64) << self.blkbits) + off, head)?;
                }
                if !tail.is_empty() {
                    let inline_off = (off + in_blocks as u64)
                        .checked_sub(full)
                        .ok_or(ErofsError::InvalidData)?;
                    self.dev.read_exact_at(ino.end + inline_off, tail)?;
                }
            }
            LAYOUT_COMPRESSED_FULL | LAYOUT_COMPRESSED_COMPACT => {
                self.read_compressed(ino, off, buf)?;
            }
            _ => return Err(ErofsError::Unsupported),
        }
        Ok(n)
    }

    /// Decodes a directory inode's entries.
    pub fn readdir(&self, dir: &ErofsInode) -> ErofsResult<Vec<ErofsDirEntry>> {
        let data = self.read(dir)?;
        parse_dir(&data, self.block_size() as usize)
    }

    /// Looks up `name` in a directory, returning the target node id.
    pub fn lookup(&self, dir: &ErofsInode, name: &str) -> ErofsResult<Option<u64>> {
        Ok(self
            .readdir(dir)?
            .into_iter()
            .find(|e| e.name == name)
            .map(|e| e.nid))
    }

    /// Reads an inode's extended attributes as `(full_name, value)` pairs.
    ///
    /// Shared xattrs (ids into the shared area) come first, then inline entries.
    /// Namespaces Linux does not expose are skipped rather than rejected.
    pub fn xattrs(&self, ino: &ErofsInode) -> ErofsResult<Vec<(alloc::string::String, Vec<u8>)>> {
        const PREFIXES: [&str; 7] = [
            "",
            "user.",
            "system.posix_acl_access",
            "system.posix_acl_default",
            "trusted.",
            "",
            "security.",
        ];
        let mut out = Vec::new();
        if ino.xattr_size == 0 {
            return Ok(out);
        }
        let body = self
            .dev
            .read_vec(ino.end - ino.xattr_size, ino.xattr_size as usize)?;
        let shared_count = *body.get(4).ok_or(ErofsError::InvalidData)? as usize;
        let inline = 12 + shared_count * 4;
        let ids = body.get(12..inline).ok_or(ErofsError::InvalidData)?;
        for id in ids.chunks_exact(4) {
            let id = u32::from_le_bytes([id[0], id[1], id[2], id[3]]) as u64;
            let at = self.xattr_base + id * 4;
            let h = self.dev.read_vec(at, 4)?;
            let elen = h[0] as usize + le16(&h, 2)? as usize;
            let e = self.dev.read_vec(at + 4, elen)?;
            Self::push_xattr(&mut out, &self.prefixes, &h, &e, &PREFIXES)?;
        }
        let mut p = inline;
        while p < body.len() {
            let h = body.get(p..p + 4).ok_or(ErofsError::InvalidData)?;
            let end = p + 4 + h[0] as usize + le16(h, 2)? as usize;
            let e = body.get(p + 4..end).ok_or(ErofsError::InvalidData)?;
            Self::push_xattr(&mut out, &self.prefixes, h, e, &PREFIXES)?;
            p = end.next_multiple_of(4);
        }
        Ok(out)
    }

    fn push_xattr(
        out: &mut Vec<(alloc::string::String, Vec<u8>)>,
        prefixes: &[(u8, Vec<u8>)],
        h: &[u8],
        e: &[u8],
        table: &[&str; 7],
    ) -> ErofsResult<()> {
        use alloc::string::String;
        let name_len = h[0] as usize;
        let (name, value) = e.split_at(name_len.min(e.len()));
        let (index, infix): (u8, &[u8]) = if h[1] & XATTR_LONG_PREFIX != 0 {
            let (base, infix) = prefixes
                .get((h[1] & !XATTR_LONG_PREFIX) as usize)
                .ok_or(ErofsError::InvalidData)?;
            (*base, infix.as_slice())
        } else {
            (h[1], &[])
        };
        if let Some(prefix) = table.get(index as usize).filter(|p| !p.is_empty()) {
            let mut full = Vec::with_capacity(prefix.len() + infix.len() + name.len());
            full.extend_from_slice(prefix.as_bytes());
            full.extend_from_slice(infix);
            full.extend_from_slice(name);
            out.push((String::from_utf8_lossy(&full).into_owned(), value.to_vec()));
        }
        Ok(())
    }

    fn long_prefixes(
        &self,
        count: usize,
        start: u64,
        packed: Option<u64>,
    ) -> ErofsResult<Vec<(u8, Vec<u8>)>> {
        let packed = packed
            .map(|nid| self.inode(nid).and_then(|i| self.read(&i)))
            .transpose()?;
        let read = |pos: u64, n: usize| -> ErofsResult<Vec<u8>> {
            match &packed {
                Some(d) => d
                    .get(pos as usize..pos as usize + n)
                    .map(<[u8]>::to_vec)
                    .ok_or(ErofsError::OutOfRange),
                None => self.dev.read_vec(pos, n),
            }
        };
        let mut pos = start;
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            pos = pos.next_multiple_of(4);
            let len = match le16(&read(pos, 2)?, 0)? {
                0 => 1usize << 16,
                n => n as usize,
            };
            let rec = read(pos + 2, len)?;
            pos += 2 + len as u64;
            let base = *rec.first().ok_or(ErofsError::InvalidData)?;
            out.push((base, rec[1..].to_vec()));
        }
        Ok(out)
    }

    /// Decodes a compressed file's extents and the algorithm byte.
    fn extents_of(&self, ino: &ErofsInode) -> ErofsResult<(Vec<Extent>, u8)> {
        let map_header = ino.end.next_multiple_of(8);
        let h = self.dev.read_vec(map_header, 8)?;
        let advise = le16(&h, 4)?;
        let algorithms = h[6];
        let clusterbits = h[7];
        if advise & ADVISE_UNSUPPORTED != 0 || clusterbits & 0x80 != 0 {
            return Err(ErofsError::Unsupported);
        }
        let lclusterbits = self.blkbits + (clusterbits & 7) as u32;
        let lsize = 1u64 << lclusterbits;
        let total = ino.size.div_ceil(lsize) as usize;

        let lclusters = if ino.layout == LAYOUT_COMPRESSED_FULL {
            self.full_index(map_header, total)?
        } else {
            if lclusterbits != self.blkbits {
                return Err(ErofsError::Unsupported);
            }
            self.compact_index(map_header + 8, total, advise, lclusterbits)?
        };

        let mut extents = Vec::new();
        for lcn in 0..total {
            if lclusters[lcn].kind == LCLUSTER_NONHEAD {
                continue;
            }
            let head = lclusters[lcn];
            let big = match head.kind {
                LCLUSTER_HEAD1 => advise & ADVISE_BIG_PCLUSTER_1 != 0,
                _ => advise & ADVISE_BIG_PCLUSTER_2 != 0,
            };
            let blocks = match lclusters.get(lcn + 1) {
                Some(next) if big && next.kind == LCLUSTER_NONHEAD => next.cblkcnt.unwrap_or(1),
                _ => 1,
            };
            extents.push(Extent {
                start: ((lcn as u64) << lclusterbits) + head.clusterofs as u64,
                pblk: u32::try_from(head.pblk).map_err(|_| ErofsError::OutOfRange)?,
                blocks: u16::try_from(blocks).map_err(|_| ErofsError::OutOfRange)?,
                kind: head.kind,
            });
        }
        if extents.first().is_some_and(|e| e.start != 0) || (extents.is_empty() && ino.size > 0) {
            return Err(ErofsError::InvalidData);
        }
        if extents.windows(2).any(|w| w[0].start >= w[1].start) {
            return Err(ErofsError::InvalidData);
        }
        Ok((extents, algorithms))
    }

    fn read_compressed(&self, ino: &ErofsInode, off: u64, buf: &mut [u8]) -> ErofsResult<()> {
        let bs = self.block_size();
        let (extents, algorithms) = self.extents_of(ino)?;
        let end_of = |i: usize| extents.get(i + 1).map_or(ino.size, |e| e.start);
        let mut i = extents
            .partition_point(|e| e.start <= off)
            .saturating_sub(1);
        let mut done = 0usize;
        let mut out = Vec::new();
        while done < buf.len() {
            let e = *extents.get(i).ok_or(ErofsError::InvalidData)?;
            let (start, end) = (e.start, end_of(i));
            let want = (end - start) as usize;
            let pcluster = self
                .dev
                .read_vec(e.pblk as u64 * bs, e.blocks as usize * bs as usize)?;
            let at = off + done as u64;
            let n = ((end - at) as usize).min(buf.len() - done);
            if e.kind == LCLUSTER_PLAIN {
                let plain = pcluster.get(..want).ok_or(ErofsError::InvalidData)?;
                let from = (at - start) as usize;
                let src = plain.get(from..from + n).ok_or(ErofsError::InvalidData)?;
                buf[done..done + n].copy_from_slice(src);
            } else {
                let algorithm = match e.kind {
                    LCLUSTER_HEAD1 => algorithms & 0xf,
                    LCLUSTER_HEAD2 => algorithms >> 4,
                    _ => return Err(ErofsError::InvalidData),
                };
                if algorithm != ALGORITHM_LZ4 {
                    return Err(ErofsError::Unsupported);
                }
                let skip = if self.zero_padding {
                    pcluster.iter().position(|&b| b != 0).unwrap_or(0)
                } else {
                    0
                };
                out.clear();
                out.reserve(want);
                decompress_into(&pcluster[skip..], &mut out, want)?;
                let from = (at - start) as usize;
                let got = out.get(from..from + n).ok_or(ErofsError::InvalidData)?;
                buf[done..done + n].copy_from_slice(got);
            }
            done += n;
            i += 1;
        }
        Ok(())
    }

    /// Legacy full index: 8-byte header, 8 reserved bytes, 8 bytes per lcluster.
    fn full_index(&self, map_header: u64, total: usize) -> ErofsResult<Vec<Lcluster>> {
        let len = total.checked_mul(8).ok_or(ErofsError::OutOfRange)?;
        let raw = self.dev.read_vec(map_header + 16, len)?;
        let mut out = Vec::with_capacity(total);
        for e in raw.chunks_exact(8) {
            let kind = (le16(e, 0)? & 3) as u8;
            let d0 = le16(e, 4)? as u32;
            out.push(Lcluster {
                kind,
                clusterofs: le16(e, 2)? as u32,
                pblk: le32(e, 4)? as u64,
                cblkcnt: (kind == LCLUSTER_NONHEAD && d0 & LI_D0_CBLKCNT != 0)
                    .then_some(d0 & !LI_D0_CBLKCNT),
            });
        }
        Ok(out)
    }

    /// Compact index: packs of 2 (4-byte) or 16 (2-byte) entries, each pack
    /// ending in the 32-bit block address of its first pcluster.
    #[expect(
        clippy::excessive_nesting,
        reason = "CG-024-lint-exceptions: decoding mirrors the on-disk nested cluster layout"
    )]
    #[expect(
        clippy::too_many_lines,
        reason = "CG-024-lint-exceptions: compact index decode is one cohesive on-disk format pass"
    )]
    fn compact_index(
        &self,
        ebase: u64,
        total: usize,
        advise: u16,
        lclusterbits: u32,
    ) -> ErofsResult<Vec<Lcluster>> {
        let initial_4b = (((32 - ebase % 32) / 4) & 7) as usize;
        let compacted_2b = if advise & ADVISE_COMPACTED_2B != 0 && initial_4b < total {
            (total - initial_4b) / 16 * 16
        } else {
            0
        };
        let buf_start = ebase & !31;
        let span = total
            .checked_mul(4)
            .and_then(|n| n.checked_add(64))
            .ok_or(ErofsError::OutOfRange)?;
        let buf_len = ((ebase - buf_start) as usize)
            .saturating_add(span)
            .min(self.dev.len().saturating_sub(buf_start) as usize);
        let buf = self.dev.read_vec(buf_start, buf_len)?;
        let lobits = lclusterbits.max(12);
        let big1 = advise & ADVISE_BIG_PCLUSTER_1 != 0;

        let decode = |pack: usize, bitpos: usize| -> (u32, u8) {
            let at = pack + bitpos / 8;
            let mut w = [0u8; 4];
            let avail = buf.len().saturating_sub(at).min(4);
            let src = buf.get(at..at + avail).unwrap_or(&[]);
            w[..avail].copy_from_slice(src);
            let v = u32::from_le_bytes(w) >> (bitpos & 7);
            (v & ((1 << lobits) - 1), ((v >> lobits) & 3) as u8)
        };

        let mut out = Vec::with_capacity(total);
        for lcn0 in 0..total {
            let mut lcn = lcn0;
            let mut pos = ebase;
            let mut shift = 2usize;
            if lcn >= initial_4b {
                pos += initial_4b as u64 * 4;
                lcn -= initial_4b;
                if lcn < compacted_2b {
                    shift = 1;
                } else {
                    pos += compacted_2b as u64 * 2;
                    lcn -= compacted_2b;
                }
            }
            pos += (lcn as u64) << shift;
            let vcnt: usize = if shift == 2 { 2 } else { 16 };
            if shift == 1 && lclusterbits > 12 {
                return Err(ErofsError::Unsupported);
            }
            let pack_bytes = vcnt << shift;
            let encodebits = (pack_bytes - 4) * 8 / vcnt;
            let in_pack = (pos & (pack_bytes as u64 - 1)) as usize;
            let pack = (pos - buf_start) as usize - in_pack;
            let idx = in_pack >> shift;
            if pack + pack_bytes > buf.len() {
                return Err(ErofsError::OutOfRange);
            }

            let (lo, kind) = decode(pack, encodebits * idx);
            if kind == LCLUSTER_NONHEAD {
                let cblkcnt = (lo & LI_D0_CBLKCNT != 0).then_some(lo & !LI_D0_CBLKCNT);
                if cblkcnt.is_some() && !big1 {
                    return Err(ErofsError::InvalidData);
                }
                out.push(Lcluster {
                    kind,
                    clusterofs: 1 << lclusterbits,
                    pblk: 0,
                    cblkcnt,
                });
                continue;
            }

            let mut nblk: i64 = 0;
            let mut j = idx as i64;
            if !big1 {
                nblk = 1;
                while j > 0 {
                    j -= 1;
                    let (lo, t) = decode(pack, encodebits * j as usize);
                    if t == LCLUSTER_NONHEAD {
                        j -= lo as i64;
                    }
                    if j >= 0 {
                        nblk += 1;
                    }
                }
            } else {
                while j > 0 {
                    j -= 1;
                    let (lo, t) = decode(pack, encodebits * j as usize);
                    if t == LCLUSTER_NONHEAD {
                        if lo & LI_D0_CBLKCNT != 0 {
                            j -= 1;
                            nblk += (lo & !LI_D0_CBLKCNT) as i64;
                            continue;
                        }
                        if lo <= 1 {
                            return Err(ErofsError::InvalidData);
                        }
                        j -= lo as i64 - 2;
                        continue;
                    }
                    nblk += 1;
                }
            }
            let base = le32(&buf, pack + pack_bytes - 4)? as i64;
            let pblk = base.checked_add(nblk).ok_or(ErofsError::OutOfRange)?;
            out.push(Lcluster {
                kind,
                clusterofs: lo,
                pblk: u64::try_from(pblk).map_err(|_| ErofsError::OutOfRange)?,
                cblkcnt: None,
            });
        }
        Ok(out)
    }
}
