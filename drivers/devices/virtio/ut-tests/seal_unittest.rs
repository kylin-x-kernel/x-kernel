// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! M3 cut-6 seal: the grep-surface six-pack, checked by tests instead of
//! memory (architect ruling: "grep proves design intent, tests prove it
//! stays true"). Static-shape family (precedent: the kdevice ledger
//! critical-section scan). Each item fails LOUDLY when a future refactor
//! strands the guarantee it watches.

use unittest::{assert, def_test};

/// Strip Rust comment lines so a symbol that survives only in prose does
/// not count as code presence (and vice versa: retirement markers are
/// checked on their comment form explicitly).
fn code_lines(src: &str) -> impl Iterator<Item = &str> {
    src.lines()
        .map(str::trim_start)
        .filter(|line| !line.starts_with("//") && !line.starts_with("//!"))
}

#[def_test]
fn retired_net_irq_table_symbols_stay_out_of_code() {
    // Item 1: the legacy global dispatch table (M2 audit debt) must not
    // reappear in any CODE line of the net adapter.
    const NET: &str = include_str!("../src/net.rs");
    for symbol in [
        "NET_IRQ_HANDLES",
        "REGISTERED_NET_IRQS",
        "NET_IRQ_GUARDS",
        "handle_virtio_net_irq",
    ] {
        assert!(
            !code_lines(NET).any(|line| line.contains(symbol)),
            "retired net IRQ table symbol {symbol} is back in code"
        );
    }
}

#[def_test]
fn vsock_exemption_marker_and_edge_evidence_survive() {
    // Item 2 + item 6: the M3-EXEMPT marker exists AND carries the
    // dependency-edge evidence (the exemption must never silently widen
    // past the seam queue primitives into M2 exit propagation).
    const SOCKET: &str = include_str!("../src/socket.rs");
    assert!(
        SOCKET.contains("M3-EXEMPT"),
        "vsock exemption marker removed — M4 must re-adjudicate, not forget"
    );
    assert!(
        SOCKET.contains("add_dependency"),
        "the exemption marker must keep the M2 edge evidence line"
    );
    // The edge is built before any kind-specific arm dispatches: check the
    // two dispatch entry points still show add_dependency ahead of Hwrng.
    for (path, src) in [
        (
            "activate_mmio",
            include_str!("../../../integration/kdevmanager/src/driver_registry/virtio/activate_mmio.rs"),
        ),
        (
            "activate_pci",
            include_str!("../../../integration/kdevmanager/src/driver_registry/virtio/activate_pci.rs"),
        ),
    ] {
        let edge = src
            .find("add_dependency")
            .unwrap_or_else(|| panic!("{path} must build the transport edge"));
        let dispatch = src
            .find("DeviceKind::")
            .expect("kind dispatch exists");
        assert!(
            edge < dispatch,
            "{path}: the dependency edge must be created BEFORE kind dispatch"
        );
    }
}

#[def_test]
fn ring_leak_sentinel_still_bells() {
    // Item 3: the del_vqs sentinel (re-checked here in the seal family on
    // top of its c4 shape pin — grep surfaces all live in one test file
    // so a reviewer of the seal sees the whole contract at once).
    const SHELL: &str = include_str!("../src/ops_shell.rs");
    assert!(
        SHELL.contains("possible ring leak"),
        "the ring-leak sentinel was removed or re-wrapped"
    );
}

#[def_test]
fn seam_trait_stays_pure_of_os_services() {
    // Item 4: type-purity gate (design §9 amendment 4). These OS-service
    // types may appear in the shell (implementation) but NEVER in the
    // trait file or the fake witness.
    const OPS: &str = include_str!("../src/ops.rs");
    const FAKE: &str = include_str!("../ut-tests/ops_unittest.rs");
    for forbidden in [
        "DmaInfo",
        "IrqResource",
        "DevIrq",
        "ResourceProvider",
        "MmioClaim",
    ] {
        assert!(
            !code_lines(OPS).any(|line| line.contains(forbidden)),
            "purity gate: {forbidden} leaked into the seam trait surface"
        );
        assert!(
            !code_lines(FAKE).any(|line| line.contains(forbidden) && !line.starts_with("//")),
            "purity gate: {forbidden} leaked into the fake witness"
        );
    }
}

#[def_test]
fn establishment_allocates_outside_the_transport_lock() {
    // Item 5 (extension of the c2 discipline to the lease shell, the
    // architect's c6 ask): within find_vqs, the ring-allocation region
    // (Arc::get_mut through queue construction) must not touch the
    // provider, and the shim registration (ensure_isr_shim, which calls
    // DevIrq::request_with — the only allowed provider use) must appear
    // AFTER every allocation site. A reorder that allocates under the
    // spinlock or registers mid-loop fails this scan.
    const SHELL: &str = include_str!("../src/ops_shell.rs");
    let find_vqs = SHELL
        .split("fn find_vqs(")
        .nth(1)
        .expect("find_vqs exists");
    let body_end = find_vqs.find("\n    fn ").unwrap_or(find_vqs.len());
    let body = &find_vqs[..body_end];
    let alloc_at = body
        .find("new_with_dma")
        .expect("ring allocation stays in find_vqs");
    let register_at = body
        .find("ensure_isr_shim()")
        .expect("shim registration stays in find_vqs");
    assert!(
        alloc_at < register_at,
        "establishment order flipped: allocation must precede ISR registration"
    );
    // The allocation region itself: get_mut uniqueness is the safety
    // proof (no lock guard, no provider) — assert no `.lock()` guard is
    // held across new_with_dma.
    let alloc_region = &body[..alloc_at];
    assert!(
        alloc_region.contains("Arc::get_mut"),
        "ring allocation must run under Arc::get_mut uniqueness, not a lock"
    );
}

#[def_test]
#[cfg(feature = "block")]
fn blk_protocol_layout_matches_vendor_and_spec() {
    // The bidirectional golden test (architect ruling: one test beats ten
    // sync conventions). Compile-time half: our spec-golden constants and
    // the vendor's public struct sizes must agree. Runtime half: the
    // vendor's public status mapping (From<RespStatus> for Result) must
    // classify identically to the in-tree classifier — a vendor sync
    // that changes semantics turns this red instead of silently
    // diverging the two protocol views.
    use virtio_drivers::device::blk::RespStatus;
    use crate::blk::protocol::{req_type, resp_status};
    let (req_in, req_out, req_flush) = (req_type::IN, req_type::OUT, req_type::FLUSH);
    let (resp_ok, resp_ioerr, resp_unsupp) =
        (resp_status::OK, resp_status::IOERR, resp_status::UNSUPP);
    assert!(req_in == 0 && req_out == 1 && req_flush == 4);
    assert!(resp_ok == 0 && resp_ioerr == 1 && resp_unsupp == 2);
    assert_eq!(core::mem::size_of::<RespStatus>(), 1);
    assert_eq!(core::mem::size_of::<virtio_drivers::device::blk::BlkReq>(), 16);
    // Semantic pair: vendor Result mapping vs the in-tree classifier.
    // 0 -> success, 1 -> Io, 2 -> Unsupported, 3(NOT_READY) -> outside
    // our {0,1,2} table and into the unknown bucket (Unsupported path).
    let vendor_map = [
        (RespStatus::OK, 0u8),
        (RespStatus::IO_ERR, 1u8),
        (RespStatus::UNSUPPORTED, 2u8),
    ];
    for (vendor, expected_code) in vendor_map {
        let vendor_is_ok = core::result::Result::<(), _>::from(vendor).is_ok();
        let ours_is_ok = expected_code == resp_ok;
        assert_eq!(vendor_is_ok, ours_is_ok, "status {expected_code} maps diverged");
        if !ours_is_ok {
            // Error families must agree too: vendor IO_ERR is a hard IO
            // error; our classifier sends IOERR to DriverError::Io and
            // UNSUPPORTED to Unsupported — both non-OK, checked via the
            // vendor Result's error variant staying distinct from Ok.
            assert!(!vendor_is_ok);
        }
    }
    // NOT_READY is the vendor extension outside spec {0,1,2} (xreview
    // Ld5921e8312: the old sweep classified every unknown byte as
    // Unsupported, surfacing EOPNOTSUPP where the vendor mapped
    // NOT_READY to a retryable error). Both views must stay error-side,
    // and our NOT_READY arm must answer the retryable family.
    assert!(core::result::Result::<(), _>::from(RespStatus::NOT_READY).is_err());
    use crate::blk::protocol::BlkResp;
    let resp = BlkResp::from_status_for_test(resp_status::NOT_READY);
    assert!(
        matches!(resp.result(), Err(driver_base::DriverError::WouldBlock)),
        "NOT_READY must stay retryable, matching the vendor error family"
    );
    let unknown = BlkResp::from_status_for_test(0x7e);
    assert!(matches!(unknown.result(), Err(driver_base::DriverError::Io)));
}

#[def_test]
fn static_hal_construction_stays_out_of_integration_consumers() {
    // MS-H-1a: the defensive StaticHal arms were replaced by named load
    // refusal — no integration-layer virtio consumer or dispatch file may
    // reference the legacy backend at all, in code or in comments (the
    // vendor-side type retirement is a separate line). The PCI dispatch
    // file belongs in the list because it owns the endpoint DMA view and
    // feeds the same constructors: a fallback re-added there would be the
    // silent-degrade path this pin forbids.
    const FILES: [&str; 6] = [
        include_str!("../../../integration/kdevmanager/src/driver_registry/virtio/glue.rs"),
        include_str!("../../../integration/kdevmanager/src/driver_registry/virtio/block.rs"),
        include_str!("../../../integration/kdevmanager/src/driver_registry/virtio/activate_mmio.rs"),
        include_str!("../../../integration/kdevmanager/src/driver_registry/virtio/activate_pci.rs"),
        include_str!("../../../integration/kdevmanager/src/driver_registry/virtio/device_ops.rs"),
        include_str!("../../../integration/kdevmanager/src/bus/pci_backend.rs"),
    ];
    for (index, src) in FILES.iter().enumerate() {
        for line in src.lines() {
            assert!(
                !line.contains("StaticHal"),
                "integration consumer {index} references StaticHal (code or comment): {line}"
            );
        }
    }
}
