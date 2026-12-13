// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Initramfs (cpio "newc") unpack into the bootstrap rootfs.
//!
//! Android first-stage init lives in the initramfs handed off by the boot
//! loader (`-initrd`), not on a block device. When [`khal::firmware::ramdisk`]
//! reports a ramdisk, [`crate::prepare_namespace`] unpacks it into the ramfs
//! root and spawns `/init` instead of mounting a block-backed rootfs.
//!
//! Supported: uncompressed `070701` newc archives, and gzip-compressed
//! archives when the `android-image` feature links the EROFS inflate decoder.
//! Directories, regular files and symlinks are created; device nodes are
//! skipped (devfs supplies `/dev`). The `TRAILER!!!` entry ends the archive.

use alloc::{string::String, vec::Vec};

use kvfs::{Filename, NodePermission, Path, VfsError, VfsResult};
use linux_raw_sys::general::{O_CREAT, O_TRUNC, O_WRONLY};

/// CPIO newc header length (ASCII hex fields).
const HEADER_LEN: usize = 110;
/// CPIO newc magic (`070701`).
const MAGIC: &[u8; 6] = b"070701";
/// Archive trailer name.
const TRAILER: &str = "TRAILER!!!";

/// S_IFMT / S_IFDIR / S_IFREG / S_IFLNK from the cpio mode field.
const S_IFMT: u32 = 0o170000;
const S_IFDIR: u32 = 0o040000;
const S_IFREG: u32 = 0o100000;
const S_IFLNK: u32 = 0o120000;

/// Unpacks a (possibly gzip-compressed) cpio newc archive into `root`.
///
/// # Errors
///
/// Returns [`VfsError::InvalidData`] for a malformed archive or unsupported
/// compression, and propagates VFS create/write errors.
pub fn unpack(root: &Path, image: &[u8]) -> VfsResult<()> {
    let data = decompress(image)?;
    #[cfg(target_os = "none")]
    note_bootconfig(&data);
    let cred = kcred::initial_cred();
    let mut pos = 0usize;
    loop {
        // Concatenated archives are separated by zero padding; a cpio header
        // never starts with NUL, so skip padding between archives.
        while pos < data.len() && data[pos] == 0 {
            pos += 1;
        }
        if pos + HEADER_LEN > data.len() {
            return Ok(());
        }
        let header = &data[pos..pos + HEADER_LEN];
        if &header[..6] != MAGIC {
            // An appended bootconfig trailer ends the cpio stream.
            if data[pos..].starts_with(b"# BOOTCONFIG") {
                return Ok(());
            }
            return Err(VfsError::InvalidData);
        }
        let mode = hex32(header, 14)?;
        let filesize = hex32(header, 54)? as usize;
        let namesize = hex32(header, 94)? as usize;
        if namesize == 0 {
            return Err(VfsError::InvalidData);
        }
        let name_start = pos + HEADER_LEN;
        let name_end = name_start + namesize;
        if name_end > data.len() {
            return Err(VfsError::InvalidData);
        }
        let name_bytes = &data[name_start..name_end];
        // name includes the trailing NUL.
        let name = core::str::from_utf8(name_bytes.split(|&b| b == 0).next().unwrap_or(b""))
            .map_err(|_| VfsError::InvalidData)?;
        if name == TRAILER {
            // Android ramdisks concatenate multiple cpio archives (e.g.
            // first-stage + vendor ramdisk); continue after the trailer.
            pos = align4(name_end);
            continue;
        }
        let data_start = align4(name_end);
        let data_end = data_start + filesize;
        if data_end > data.len() {
            return Err(VfsError::InvalidData);
        }
        let body = &data[data_start..data_end];
        create_entry(root, name, mode, body, &cred)?;
        pos = align4(data_end);
    }
}

/// Creates one cpio entry (dir/file/symlink) under `root`.
fn create_entry(
    root: &Path,
    name: &str,
    mode: u32,
    body: &[u8],
    cred: &alloc::sync::Arc<kcred::Cred>,
) -> VfsResult<()> {
    let name = name.trim_start_matches('/');
    if name.is_empty() || name == "." {
        return Ok(());
    }
    let perm = NodePermission::from_bits_truncate((mode & 0o7777) as u16);
    match mode & S_IFMT {
        S_IFDIR => ensure_dir(root, name, perm, cred),
        S_IFREG => {
            ensure_parent(root, name, cred)?;
            let file = Filename::new(name).open_with_flags_at(
                root,
                root,
                O_CREAT | O_WRONLY | O_TRUNC,
                perm,
                NodePermission::empty(),
                cred.clone(),
            )?;
            file.write(body)?;
            Ok(())
        }
        S_IFLNK => {
            ensure_parent(root, name, cred)?;
            let target = core::str::from_utf8(body).map_err(|_| VfsError::InvalidData)?;
            Filename::new(name).symlink_at(root, root, target, cred)?;
            Ok(())
        }
        // Device nodes and other special files: devfs supplies /dev; skip.
        _ => Ok(()),
    }
}

/// Creates `name` and all missing parent directories.
fn ensure_dir(
    root: &Path,
    name: &str,
    perm: NodePermission,
    cred: &alloc::sync::Arc<kcred::Cred>,
) -> VfsResult<()> {
    let mut current = String::new();
    for component in name.split('/') {
        if component.is_empty() || component == "." {
            continue;
        }
        if !current.is_empty() {
            current.push('/');
        }
        current.push_str(component);
        match Filename::new(current.as_str()).mkdir_at(
            root,
            root,
            perm,
            NodePermission::empty(),
            cred,
        ) {
            Ok(_) => {}
            Err(VfsError::AlreadyExists) => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Ensures the parent directory of `name` exists.
fn ensure_parent(root: &Path, name: &str, cred: &alloc::sync::Arc<kcred::Cred>) -> VfsResult<()> {
    if let Some((parent, _)) = name.rsplit_once('/') {
        ensure_dir(
            root,
            parent,
            NodePermission::from_bits_truncate(0o755),
            cred,
        )?;
    }
    Ok(())
}

/// Decompresses the ramdisk container or passes through a raw cpio archive.
///
/// Android emulator/Cuttlefish ramdisks are commonly **LZ4 legacy frame**
/// (magic `02 21 4c 18`) wrapping a newc cpio; gzip is also supported when the
/// `android-image` feature links the EROFS inflate decoder.
fn decompress(image: &[u8]) -> VfsResult<Vec<u8>> {
    if image.len() >= 4 && image[..4] == [0x02, 0x21, 0x4c, 0x18] {
        return lz4_legacy_frame(image);
    }
    if image.len() >= 2 && image[0] == 0x1f && image[1] == 0x8b {
        #[cfg(feature = "android-image")]
        {
            return kerofs::inflate(image, 0).map_err(|_| VfsError::InvalidData);
        }
        #[cfg(not(feature = "android-image"))]
        {
            return Err(VfsError::InvalidData);
        }
    }
    Ok(image.to_vec())
}

/// LZ4 legacy frame: magic followed by a sequence of independently compressed
/// blocks, each prefixed by its 4-byte little-endian compressed size. There is
/// no content-size or checksum field; the frame ends at EOF (or a zero block).
pub(crate) fn lz4_legacy_frame(image: &[u8]) -> VfsResult<Vec<u8>> {
    const MAGIC: [u8; 4] = [0x02, 0x21, 0x4c, 0x18];
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + 4 <= image.len() {
        // Android ramdisk.img concatenates multiple LZ4 legacy frames; a frame
        // magic at a block boundary starts the next frame.
        if image[pos..pos + 4] == MAGIC {
            pos += 4;
            continue;
        }
        let size = u32::from_le_bytes([image[pos], image[pos + 1], image[pos + 2], image[pos + 3]])
            as usize;
        pos += 4;
        if size == 0 {
            break;
        }
        let block = image.get(pos..pos + size).ok_or(VfsError::InvalidData)?;
        lz4_block(block, &mut out)?;
        pos += size;
    }
    Ok(out)
}

/// Decompresses one raw LZ4 block into `out` (literal/match sequences).
///
/// Bounds-checked: a malformed block returns `InvalidData` rather than
/// panicking. Overlapping matches copy byte-by-byte, as LZ4 requires.
pub(crate) fn lz4_block(src: &[u8], out: &mut Vec<u8>) -> VfsResult<()> {
    let mut ip = 0usize;
    while ip < src.len() {
        let token = src[ip];
        ip += 1;
        // Literal length (high nibble, extended by 255-run bytes).
        let mut lit_len = (token >> 4) as usize;
        if lit_len == 15 {
            loop {
                let byte = *src.get(ip).ok_or(VfsError::InvalidData)?;
                ip += 1;
                lit_len = lit_len
                    .checked_add(byte as usize)
                    .ok_or(VfsError::InvalidData)?;
                if byte != 255 {
                    break;
                }
            }
        }
        let literals = src.get(ip..ip + lit_len).ok_or(VfsError::InvalidData)?;
        out.extend_from_slice(literals);
        ip += lit_len;
        if ip >= src.len() {
            // Last sequence: literals only, no match.
            break;
        }
        // Match offset (2-byte LE) and length (low nibble + 4, extended).
        let offset = u16::from_le_bytes([
            *src.get(ip).ok_or(VfsError::InvalidData)?,
            *src.get(ip + 1).ok_or(VfsError::InvalidData)?,
        ]) as usize;
        ip += 2;
        if offset == 0 || offset > out.len() {
            return Err(VfsError::InvalidData);
        }
        let mut match_len = (token & 0x0f) as usize + 4;
        if (token & 0x0f) == 15 {
            loop {
                let byte = *src.get(ip).ok_or(VfsError::InvalidData)?;
                ip += 1;
                match_len = match_len
                    .checked_add(byte as usize)
                    .ok_or(VfsError::InvalidData)?;
                if byte != 255 {
                    break;
                }
            }
        }
        let start = out.len() - offset;
        for i in 0..match_len {
            let byte = out[start + i];
            out.push(byte);
        }
    }
    Ok(())
}

/// Parses an 8-byte ASCII hex field at `off` in the cpio header.
pub(crate) fn hex32(header: &[u8], off: usize) -> VfsResult<u32> {
    let field = header.get(off..off + 8).ok_or(VfsError::InvalidData)?;
    let mut value = 0u32;
    for &byte in field {
        let digit = match byte {
            b'0'..=b'9' => byte - b'0',
            b'a'..=b'f' => byte - b'a' + 10,
            b'A'..=b'F' => byte - b'A' + 10,
            _ => return Err(VfsError::InvalidData),
        };
        value = value
            .checked_mul(16)
            .and_then(|v| v.checked_add(digit as u32))
            .ok_or(VfsError::InvalidData)?;
    }
    Ok(value)
}

/// Rounds `n` up to the next 4-byte boundary (cpio alignment).
pub(crate) const fn align4(n: usize) -> usize {
    (n + 3) & !3
}

/// Extracts an embedded Android bootconfig from the initramfs trailer.
///
/// Linux appends bootconfig text after the cpio archive, introduced by
/// `# BOOTCONFIG\n`. The cpio unpack stops at `TRAILER!!!`, so these bytes are
/// otherwise ignored; publish them for `/proc/bootconfig`.
#[cfg(target_os = "none")]
fn note_bootconfig(data: &[u8]) {
    const MARKER: &[u8] = b"# BOOTCONFIG\n";
    const END: &[u8] = b"# BOOTCONFIG END";
    let Some(start) = data
        .windows(MARKER.len())
        .position(|w| w == MARKER)
        .map(|p| p + MARKER.len())
    else {
        return;
    };
    let body = &data[start..];
    let end = body
        .windows(END.len())
        .position(|w| w == END)
        .unwrap_or(body.len());
    khal::firmware::set_bootconfig(&body[..end]);
}
