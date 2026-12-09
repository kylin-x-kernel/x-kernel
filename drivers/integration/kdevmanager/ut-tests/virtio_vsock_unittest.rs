// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! vsock activation test: the no-IRQ polling fallback.
//!
//! An MMIO transport whose capability carries no IRQ resource publishes a
//! polled device with no handler registered. IRQ-backed activation and the
//! shared-line ISR semantics are covered by the `virtio` crate's adapter tests.

use alloc::sync::Arc;

use kdevice::{DeviceId, DeviceKind, DeviceObject};
use unittest::{assert, def_test};
use virtio::{DeviceType, mock_virtio::MockTransport};

use super::*;

const GUEST_CID: u64 = 66;

fn bound_parent(id: u64) -> Arc<DeviceObject> {
    Arc::new(DeviceObject::new_bound_for_test(
        DeviceId::new(id),
        DeviceKind::Vsock,
    ))
}

/// Removes the published class entry on every exit, including test failure.
struct ClassCleanup {
    id: DeviceId,
}

impl ClassCleanup {
    fn new(id: DeviceId) -> Self {
        Self { id }
    }
}

impl Drop for ClassCleanup {
    fn drop(&mut self) {
        kclass::remove_class_device_for_tests(self.id);
    }
}

/// Builds a socket transport carrying the mock guest CID so the polled
/// constructor negotiates normally.
fn vsock_transport() -> MockTransport {
    let transport = MockTransport::new_with_type(DeviceType::Socket);
    transport.config_space.lock()[0..8].copy_from_slice(&GUEST_CID.to_le_bytes());
    transport
}

fn with_ctx<R>(parent: &Arc<DeviceObject>, f: impl FnOnce(&kdevice::ProbeContext<'_>) -> R) -> R {
    kdevice::ProbeContext::with_test_context(parent.clone(), f)
        .expect("bound fixture admits a probe context")
}

#[def_test(serial)]
fn mmio_without_irq_falls_back_to_polling() -> unittest::TestResult {
    let parent = bound_parent(u64::MAX - 302);
    let _cleanup = ClassCleanup::new(parent.id());
    let transport = vsock_transport();

    let result = with_ctx(&parent, |ctx| {
        activate_polled::<ActivationHal, MockTransport>(ctx, transport)
    });
    // `publish_vsock` failure propagates as an error, so a detached fixture
    // cannot observe the registry entry (availability-filtered); success is
    // asserted on the activation result itself.
    assert!(result.is_ok(), "polling activation succeeds");
    unittest::TestResult::Ok
}
