// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Process and thread related procfs nodes.

#[cfg(feature = "aosp-selinux")]
pub(crate) mod attr;
pub(crate) mod diag;
pub(crate) mod mounts;
pub(crate) mod root;
#[cfg(feature = "tee")]
mod tee;
pub(crate) mod userns;
