// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Typed errors for the EROFS core and image-chain parsers.

/// Failure kinds reported by the read-only EROFS core and image parsers.
///
/// The variants are intentionally coarse: the core validates untrusted on-disk
/// bytes at its boundary and reports *why* a decode failed, while the KVFS
/// adapter maps each kind to a Linux errno. No variant carries a heap message,
/// so an error stays `Copy` and cheap to propagate through `?`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErofsError {
    /// A magic number or signature did not match (not an EROFS/GPT/LP/zip image).
    BadMagic,
    /// On-disk structure is internally inconsistent or truncated.
    InvalidData,
    /// A well-formed feature or algorithm this baseline does not implement.
    Unsupported,
    /// A read or index runs past the end of the backing device or buffer.
    OutOfRange,
    /// The backing block device reported an I/O failure.
    Device,
    /// An allocation required to decode the image failed.
    NoMemory,
}

/// Result alias used throughout the crate.
pub type ErofsResult<T> = Result<T, ErofsError>;
