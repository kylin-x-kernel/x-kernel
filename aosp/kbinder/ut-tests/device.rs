// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Device-adapter construction tests.
//!
//! Ioctl/open/release paths need a user task and are exercised by the guest
//! raw-protocol suite (see WIRING.md); the state machine they drive is covered
//! by `ut-tests/core.rs`.

use unittest::{assert, assert_eq, def_test};

use super::{BinderDevice, parent_descriptor_offset};

#[def_test]
fn device_context_index() {
    assert_eq!(BinderDevice::new(0).ctx, 0);
    assert_eq!(BinderDevice::new(1).ctx, 1);
    assert_eq!(BinderDevice::new(2).ctx, 2);
}

#[def_test]
fn sg_parent_is_offsets_index_not_byte_offset() {
    // getTransport layout: descriptors at 44/84/124/164; a child's `parent`
    // field indexes the offsets array, it is not a byte offset.
    let offsets = [44u64, 84, 124, 164];
    assert_eq!(parent_descriptor_offset(&offsets, 0).unwrap(), 44);
    assert_eq!(parent_descriptor_offset(&offsets, 2).unwrap(), 124);
    assert!(parent_descriptor_offset(&offsets, 4).is_err());
}
