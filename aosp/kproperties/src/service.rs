// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Property-service request protocol and the init integration interface.
//!
//! bionic's `system_property_set.cpp` speaks two framings on
//! `/dev/socket/property_service`:
//!
//! - **v2** (`PROP_MSG_SETPROP2 = 0x0002_0001`): `u32` command, then name and
//!   value each as `(u32 length, bytes)`; the service answers a `u32` status.
//! - **v1** (`PROP_MSG_SETPROP = 1`): a fixed 128-byte `prop_msg`
//!   (`u32` command, `name[32]`, `value[92]`); no answer.
//!
//! This module owns the codec and drives a [`PropArea`]. It does **not** create
//! the AF_UNIX socket: the transport (knet/devfs wiring) feeds received bytes
//! into [`handle_request`] / [`PropertyService::handle`] and writes the returned
//! reply back. See `WIRING.md`.
//!
//! Reference: zeroemu `src/kernel/properties.rs` `handle_request`
//! @ `752b8ca9e812dd38c002967b672125c1bdfa77f3` (Apache-2.0).

use alloc::{string::String, sync::Arc, vec::Vec};

use kvfs::VfsResult;

use crate::area::{PROP_ERROR_INVALID_NAME, PROP_SUCCESS, PropArea, PropStore, WakeHook};

/// v1 command: set property (128-byte `prop_msg`, no reply).
pub const PROP_MSG_SETPROP: u32 = 1;
/// v2 command: set property (length-prefixed name/value, `u32` reply).
pub const PROP_MSG_SETPROP2: u32 = 0x0002_0001;
/// Size of a v1 `prop_msg`.
pub const PROP_MSG_SIZE: usize = 128;
/// v1 name field width.
const V1_NAME_WIDTH: usize = 32;

/// Decode a little-endian `u32` at `offset`, or `None` if out of bounds.
fn u32_at(buf: &[u8], offset: usize) -> Option<u32> {
    let bytes = buf.get(offset..offset + 4)?;
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

/// Take a v2 length-prefixed string, returning it and the next offset.
fn take_str(buf: &[u8], at: usize) -> Option<(String, usize)> {
    let len = u32_at(buf, at)? as usize;
    let start = at + 4;
    let end = start.checked_add(len)?;
    let bytes = buf.get(start..end)?;
    Some((String::from_utf8_lossy(bytes).into_owned(), end))
}

/// Read a v1 NUL-padded fixed-width field.
fn field(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&c| c == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

/// Consume one request from `buf`, apply it, and return the reply bytes.
///
/// Returns `None` when more bytes are needed (incomplete frame). On an unknown
/// command the buffer is cleared and an `PROP_ERROR_INVALID_NAME` status is
/// returned, matching zeroemu. v1 consumes 128 bytes and returns an empty reply.
pub fn handle_request<S: PropStore>(
    area: &PropArea<S>,
    wake: &dyn WakeHook,
    buf: &mut Vec<u8>,
) -> Option<Vec<u8>> {
    if buf.len() < 4 {
        return None;
    }
    match u32_at(buf, 0)? {
        PROP_MSG_SETPROP2 => {
            let (name, at) = take_str(buf, 4)?;
            let (value, end) = take_str(buf, at)?;
            buf.drain(..end);
            let status = area.set(&name, &value, wake);
            Some(status.to_le_bytes().to_vec())
        }
        PROP_MSG_SETPROP if buf.len() >= PROP_MSG_SIZE => {
            let name = field(&buf[4..4 + V1_NAME_WIDTH]);
            let value = field(&buf[4 + V1_NAME_WIDTH..PROP_MSG_SIZE]);
            buf.drain(..PROP_MSG_SIZE);
            area.set(&name, &value, wake);
            Some(Vec::new())
        }
        PROP_MSG_SETPROP => None, // wait for the rest of the 128-byte message
        _ => {
            buf.clear();
            Some(PROP_ERROR_INVALID_NAME.to_le_bytes().to_vec())
        }
    }
}

/// Parse one `key=value` property line, ignoring comments/blank/`import`.
///
/// Mirrors init's build.prop parsing: trim whitespace, skip `#` and `import`,
/// split on the first `=`. Returns the trimmed key/value pair.
pub fn parse_prop_line(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') || line.starts_with("import ") {
        return None;
    }
    let (key, value) = line.split_once('=')?;
    Some((key.trim(), value.trim()))
}

/// Apply `key=value` lines from a build.prop-style buffer to the area.
///
/// The first `ro.*` write wins (later ones return `PROP_ERROR_READ_ONLY` and
/// are ignored), as with init. Returns the number of successful sets.
pub fn apply_prop_lines<S: PropStore>(
    area: &PropArea<S>,
    wake: &dyn WakeHook,
    data: &[u8],
) -> usize {
    let text = String::from_utf8_lossy(data);
    let mut applied = 0;
    for line in text.lines() {
        if let Some((key, value)) = parse_prop_line(line)
            && area.set(key, value, wake) == PROP_SUCCESS
        {
            applied += 1;
        }
    }
    applied
}

/// Stateful property-service endpoint for the init/transport integration.
///
/// The transport owns the socket; this object owns the area reference and the
/// wake hook, and exposes both the framed [`handle`](Self::handle) entry point
/// and direct [`set`](Self::set)/[`get`](Self::get) for init's own use.
pub struct PropertyService<S: PropStore> {
    area: Arc<PropArea<S>>,
    wake: Arc<dyn WakeHook>,
}

impl<S: PropStore> PropertyService<S> {
    /// Bind a service to an area and a wake hook.
    pub fn new(area: Arc<PropArea<S>>, wake: Arc<dyn WakeHook>) -> Self {
        Self { area, wake }
    }

    /// The shared area (e.g. to map it into readers).
    pub fn area(&self) -> &Arc<PropArea<S>> {
        &self.area
    }

    /// Consume one framed request, returning the reply bytes (or `None`).
    pub fn handle(&self, buf: &mut Vec<u8>) -> Option<Vec<u8>> {
        handle_request(self.area.as_ref(), self.wake.as_ref(), buf)
    }

    /// Set a property directly (init's in-process path).
    pub fn set(&self, name: &str, value: &str) -> u32 {
        self.area.set(name, value, self.wake.as_ref())
    }

    /// Read a property's value bytes directly.
    pub fn get(&self, name: &str) -> VfsResult<Option<Vec<u8>>> {
        self.area.get(name)
    }

    /// Apply build.prop-style lines (init's property loading path).
    pub fn apply_lines(&self, data: &[u8]) -> usize {
        apply_prop_lines(self.area.as_ref(), self.wake.as_ref(), data)
    }
}

unittest::path_mod_test!(tests, "../ut-tests/service.rs");
