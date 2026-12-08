// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

use kvfs::NodePermission;

pub(crate) fn writable_mode() -> NodePermission {
    NodePermission::OWNER_READ
        | NodePermission::OWNER_WRITE
        | NodePermission::GROUP_READ
        | NodePermission::OTHER_READ
}

pub(crate) fn readonly_mode() -> NodePermission {
    NodePermission::OWNER_READ | NodePermission::GROUP_READ | NodePermission::OTHER_READ
}

/// World-writable mode for cgroup v1 compatibility control files.
///
/// Android's libprocessgroup mounts the v1 controllers as root, then `chown`s
/// the mount-point directory to `system` and adds tasks from many different
/// service UIDs. The v1 control files are materialized at mount time (root
/// owner), so a owner-only write mode would reject those cross-UID writes.
/// Bring-up posture: expose the v1 knobs world-writable so process-group setup
/// and task-profile application succeed regardless of the calling service UID.
pub(crate) fn v1_writable_mode() -> NodePermission {
    NodePermission::OWNER_READ
        | NodePermission::OWNER_WRITE
        | NodePermission::GROUP_READ
        | NodePermission::GROUP_WRITE
        | NodePermission::OTHER_READ
        | NodePermission::OTHER_WRITE
}
