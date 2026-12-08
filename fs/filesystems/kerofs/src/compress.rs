// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! LZ4 block-format decompression, as EROFS uses for compressed pclusters.
//!
//! This is the raw LZ4 *block* format (no frame header), matching Linux
//! `fs/erofs` and the reference decoder in zeroemu `src/image/lz4.rs`
//! (Apache-2.0). The decoder is fully bounds-checked: every literal run, match
//! offset and match length is validated against the source and the requested
//! output length before it is copied, so a corrupt pcluster reports
//! [`ErofsError::InvalidData`] instead of reading or writing out of bounds.

use alloc::vec::Vec;

use crate::error::{ErofsError, ErofsResult};

/// Decompresses an LZ4 block, appending exactly `want` bytes to `out`.
///
/// EROFS pclusters may encode more than the extent being read; decoding stops
/// once `want` bytes have been produced. The final sequence may carry literals
/// only (no match), which is accepted when it completes the requested length.
///
/// # Errors
/// Returns [`ErofsError::InvalidData`] for a truncated or inconsistent block,
/// and [`ErofsError::OutOfRange`] if a match offset references bytes outside
/// the output produced so far.
pub fn decompress_into(src: &[u8], out: &mut Vec<u8>, want: usize) -> ErofsResult<()> {
    let base = out.len();
    let limit = base.checked_add(want).ok_or(ErofsError::OutOfRange)?;
    let mut i = 0usize;

    while i < src.len() && out.len() < limit {
        let token = src[i];
        i += 1;

        // Literal length: high nibble, extended by 255-valued continuation bytes.
        let mut lit = (token >> 4) as usize;
        if lit == 15 {
            loop {
                let b = *src.get(i).ok_or(ErofsError::InvalidData)?;
                i += 1;
                lit = lit.checked_add(b as usize).ok_or(ErofsError::InvalidData)?;
                if b != 255 {
                    break;
                }
            }
        }
        let lits = src.get(i..i + lit).ok_or(ErofsError::InvalidData)?;
        let take = lit.min(limit - out.len());
        out.extend_from_slice(&lits[..take]);
        i += lit;
        if i >= src.len() || out.len() >= limit {
            break; // last sequence: literals only
        }

        // Match offset: two little-endian bytes, never zero, never past output.
        let lo = src[i];
        let hi = *src.get(i + 1).ok_or(ErofsError::InvalidData)?;
        let offset = u16::from_le_bytes([lo, hi]) as usize;
        i += 2;
        if offset == 0 || offset > out.len() - base {
            return Err(ErofsError::OutOfRange);
        }

        // Match length: low nibble + 4, extended by continuation bytes.
        let mut mlen = (token & 15) as usize + 4;
        if token & 15 == 15 {
            loop {
                let b = *src.get(i).ok_or(ErofsError::InvalidData)?;
                i += 1;
                mlen = mlen
                    .checked_add(b as usize)
                    .ok_or(ErofsError::InvalidData)?;
                if b != 255 {
                    break;
                }
            }
        }
        let mlen = mlen.min(limit - out.len());
        let start = out.len() - offset;
        if offset >= mlen {
            out.extend_from_within(start..start + mlen);
        } else {
            // Overlapping (run-length style) copy must repeat byte by byte.
            for k in 0..mlen {
                let b = out[start + k];
                out.push(b);
            }
        }
    }

    if out.len() != limit {
        return Err(ErofsError::InvalidData);
    }
    Ok(())
}
