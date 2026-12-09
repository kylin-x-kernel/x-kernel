// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! DMA-view classification for the virtio consumer arms.
//!
//! After the legacy fallback arms were replaced by named load refusal, the
//! pins here are: the classifier's three-state rule (usable identity view
//! builds the device backend; a refused identity view or no view yields the
//! refusal signal; a non-identity window errors at the gate), and the
//! provider-level refusals the arms key on.

use driver_os_api::DmaWindow;
use unittest::{assert, def_test};

use super::*;

#[def_test(serial)]
fn dma_view_identity_gate_rejects_non_identity_window() {
    // The gate is the safety net: a non-identity window must not silently
    // build a backend (it would mean an unmodeled IOMMU/SMMU translation).
    let shifted = DmaWindow::new(0x8000_0000, 0x4000_0000, 0x1_0000)
        .expect("valid sized window");
    let view = view_with_window(shifted);
    assert!(
        dma_backend_from_view(Some(view)).is_err(),
        "a non-identity DMA window must be refused by the identity gate"
    );

    // Positive control for the same path: an identity window is accepted (so
    // the rejection above is the gate working, not a constructor failure).
    let identity = DmaInfo::new(
        0xffff_ffff,
        DmaWindow::IDENTITY,
        true,
    )
    .expect("identity DMA64 view");
    assert!(
        dma_backend_from_view(Some(identity)).is_ok(),
        "the identity window must pass the gate"
    );
}

#[def_test(serial)]
fn non_coherent_identity_view_is_refused_by_the_backend() {
    // The provider performs no cache maintenance for non-coherent devices
    // and refuses them. That refusal is the signal the consumer arms turn
    // into a named load refusal (MS-H-1a) — there is no fallback backend.
    let incoherent =
        DmaInfo::new(0xffff_ffff, DmaWindow::IDENTITY, false).expect("identity window");
    assert!(
        dma_backend_from_view(Some(incoherent)).is_err(),
        "a non-coherent view cannot drive the device-scoped backend"
    );
}

#[def_test(serial)]
fn classifier_maps_views_to_build_or_refuse() {
    // The one rule every consumer arm shares:
    // - no view → refuse (Ok(None));
    // - identity view the backend accepts → device-scoped backend;
    // - identity view the backend refuses (non-coherent) → refuse (Ok(None));
    // - NON-identity window → Err. A fallback backend would program the device
    //   with untranslated global bus addresses, silently bypassing the
    //   firmware-described translation: the probe must fail instead.
    assert!(dma_backend_or_degrade(None).unwrap().is_none());

    let coherent = DmaInfo::new(0xffff_ffff, DmaWindow::IDENTITY, true).expect("identity view");
    assert!(
        dma_backend_or_degrade(Some(coherent)).unwrap().is_some(),
        "a usable identity view must build the device-scoped backend"
    );

    let incoherent =
        DmaInfo::new(0xffff_ffff, DmaWindow::IDENTITY, false).expect("identity view");
    assert!(
        dma_backend_or_degrade(Some(incoherent)).unwrap().is_none(),
        "a non-coherent identity view yields the refuse signal"
    );

    let shifted = view_with_window(
        DmaWindow::new(0x8000_0000, 0x4000_0000, 0x1_0000).expect("valid sized window"),
    );
    assert!(
        dma_backend_or_degrade(Some(shifted)).is_err(),
        "a non-identity window must fail the probe, never build a backend"
    );
}

/// Helper: a DmaInfo with a caller-chosen window, the rest fixed.
fn view_with_window(window: DmaWindow) -> DmaInfo {
    DmaInfo::new(0xffff_ffff, window, true).expect("mask is contiguous")
}
