// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! SO_PASSCRED sender-identity extraction tests.

use alloc::sync::Arc;

use knet::{KernelAncillaryData, SenderCredentials};
use unittest::{assert_eq, def_test};

use super::sender_from_ancillary;

#[def_test]
fn empty_ancillary_is_kernel_origin() {
    assert_eq!(sender_from_ancillary(&[]), (0, 0, 0));
}

#[def_test]
fn credentials_record_yields_uid_gid() {
    let cred = SenderCredentials {
        pid: None,
        uid: 1000,
        gid: 1001,
    };
    let anc = [Arc::new(KernelAncillaryData::Credentials(cred)) as knet::AncillaryData];
    assert_eq!(sender_from_ancillary(&anc), (0, 1000, 1001));
}

#[def_test]
fn non_credential_ancillary_ignored() {
    let anc = [Arc::new(42u32) as knet::AncillaryData];
    assert_eq!(sender_from_ancillary(&anc), (0, 0, 0));
}

#[def_test]
fn first_credentials_record_wins() {
    let a = SenderCredentials {
        pid: None,
        uid: 1,
        gid: 2,
    };
    let b = SenderCredentials {
        pid: None,
        uid: 3,
        gid: 4,
    };
    let anc = [
        Arc::new(KernelAncillaryData::Credentials(a)) as knet::AncillaryData,
        Arc::new(KernelAncillaryData::Credentials(b)) as knet::AncillaryData,
    ];
    assert_eq!(sender_from_ancillary(&anc), (0, 1, 2));
}
