// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! fusectl bring-up tests: the mount root is the (empty) connections directory.
//!
//! vold enumerates `/sys/fs/fuse/connections` directly; Linux fusectl's root
//! holds one subdir per active FUSE connection with no extra `connections/`
//! level, so an empty root must not project a `connections` child.

use kvfs::{Filename, LookupFlags, LookupIntent, Mount, SuperBlockFlags};
use unittest::{assert, def_test};

#[def_test]
fn root_is_empty_connections_dir() {
    let sb = crate::new_fusectl(SuperBlockFlags::empty()).unwrap();
    let root = Mount::new_root(&sb).root_path();
    assert!(root.inode().is_dir());
    let missing = Filename::new("connections").lookup_at(
        &root,
        &root,
        LookupIntent::Stat,
        LookupFlags::empty(),
        &kcred::initial_cred(),
    );
    assert!(missing.is_err());
}