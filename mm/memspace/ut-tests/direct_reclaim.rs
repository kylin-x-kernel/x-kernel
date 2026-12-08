// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Direct-reclaim hook tests: provider registration and the inert fault path.

use unittest::{assert, def_test};

use super::*;

fn noop_provider() {}

#[def_test]
fn install_provider_is_idempotent() {
    // The combined harness may already have installed the real kpsi provider
    // at boot, so the first call here may win or lose. The invariant is that a
    // second install never replaces the published provider.
    let _ = install_provider(noop_provider);
    assert!(!install_provider(noop_provider));
}

#[def_test]
fn throttle_is_safe_with_noop_provider() {
    // Whether or not the no-op provider is installed yet, the fault-path hook
    // must be safe to call: with no provider it is one Acquire load + branch,
    // with the no-op provider it does nothing. Neither may panic.
    throttle();
}
