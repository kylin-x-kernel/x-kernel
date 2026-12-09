// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Phase-scoped lifecycle contexts.
//!
//! A context can only be constructed while the caller owns the descriptor
//! binding lock. The private permit ties its lifetime to that write window and
//! the raw-pointer marker makes it neither `Send` nor `Sync`.

use alloc::sync::Arc;
use core::{cell::RefCell, marker::PhantomData};

use kmutex::MutexGuard;

use crate::{
    BindingRef, DeviceObject, DriverResult,
    device::{DataInstallError, DataTakeError},
    driver::DriverData,
};

/// Lifetime proof for one descriptor write window.
pub(crate) struct ContextPermit<'a> {
    _guard: PhantomData<&'a mut ()>,
    _not_send_sync: PhantomData<*mut ()>,
}

impl<'a> ContextPermit<'a> {
    pub(crate) fn new(_guard: &'a MutexGuard<'_, ()>) -> Self {
        Self {
            _guard: PhantomData,
            _not_send_sync: PhantomData,
        }
    }

    #[cfg(unittest)]
    pub(crate) fn for_test() -> ContextPermit<'a> {
        ContextPermit {
            _guard: PhantomData,
            _not_send_sync: PhantomData,
        }
    }
}

/// Context for one explicit probe.
///
/// ```compile_fail
/// fn assert_send<T: Send>() {}
/// assert_send::<drvcore::ProbeContext<'static>>();
/// ```
///
/// ```compile_fail
/// fn assert_sync<T: Sync>() {}
/// assert_sync::<drvcore::ProbeContext<'static>>();
/// ```
///
/// ```compile_fail
/// fn cannot_escape<'a>(ctx: drvcore::ProbeContext<'a>) -> drvcore::ProbeContext<'static> {
///     ctx
/// }
/// ```
///
/// ```no_run
/// fn positive_control(ctx: &drvcore::ProbeContext<'_>) {
///     let _ = ctx.binding().state();
/// }
/// ```
///
/// ```compile_fail
/// let _forged = drvcore::ProbeContext {
///     device: unreachable!(),
///     binding: unreachable!(),
///     _permit: unreachable!(),
///     _not_send_sync: core::marker::PhantomData,
/// };
/// ```
pub struct ProbeContext<'a> {
    device: Arc<DeviceObject>,
    binding: BindingRef,
    dependency_supplier: RefCell<Option<crate::SupplierRef>>,
    _permit: &'a ContextPermit<'a>,
    _not_send_sync: PhantomData<*mut ()>,
}

impl<'a> ProbeContext<'a> {
    pub(crate) fn new(
        device: Arc<DeviceObject>,
        binding: BindingRef,
        permit: &'a ContextPermit<'a>,
    ) -> Self {
        Self {
            device,
            binding,
            dependency_supplier: RefCell::new(None),
            _permit: permit,
            _not_send_sync: PhantomData,
        }
    }

    /// Stable device object.
    pub fn device(&self) -> &Arc<DeviceObject> {
        &self.device
    }

    /// Exact binding instance owned by this probe.
    pub fn binding(&self) -> &BindingRef {
        &self.binding
    }

    /// Declare an explicit dependency on a supplier device.
    ///
    /// `Waiting` means the supplier exists but has no active binding yet; the
    /// driver must return `DriverError::Deferred`.
    pub fn add_dependency(
        &self,
        supplier: crate::SupplierRef,
    ) -> DriverResult<super::super::lifecycle::dependency::DependencyResult> {
        let result = super::super::lifecycle::dependency::add(self, supplier.clone())?;
        if result == super::super::lifecycle::dependency::DependencyResult::Waiting {
            *self.dependency_supplier.borrow_mut() = Some(supplier);
        }
        Ok(result)
    }

    /// Parent device as a controlled supplier handle, if the parent remains
    /// registered and addressable.
    pub fn parent_supplier(&self) -> Option<crate::SupplierRef> {
        self.device().parent().and_then(crate::lookup_supplier_ref)
    }

    pub(crate) fn dependency_supplier(&self) -> Option<crate::SupplierRef> {
        self.dependency_supplier.borrow().clone()
    }

    /// Install probe-owned Data into this exact binding.
    pub(crate) fn install_data(&self, data: DriverData) -> Result<(), DataInstallError> {
        self.device.install_data(self.binding.runtime(), data)
    }

    /// Register one cleanup on this exact binding.
    pub fn add_cleanup<F>(&self, cleanup: F) -> DriverResult<()>
    where
        F: FnOnce() + Send + 'static,
    {
        self.binding
            .add_cleanup_exact(self.device.as_ref(), cleanup)
    }

    /// Scoped test-only constructor. The permit lives for this call, and a
    /// registered object still needs the real descriptor binding lock.
    #[cfg(unittest)]
    pub fn with_test_context<R>(
        device: Arc<DeviceObject>,
        f: impl FnOnce(&ProbeContext<'_>) -> R,
    ) -> Option<R> {
        let binding = device.binding_ref_for_lifecycle_write()?;
        let permit = ContextPermit::for_test();
        let ctx = ProbeContext::new(device, binding, &permit);
        Some(f(&ctx))
    }
}

/// Whether the hardware behind a device is still expected to answer.
///
/// Carried into every remove callback so a driver can distinguish an
/// ordinary unbind (the device may be re-bound later; talk to it) from
/// the removal of a device that vanished (its config/MMIO windows may
/// read all-ones or fault: touching them risks corrupting unrelated
/// memory rather than just failing). The state machine, dependency
/// ledger and event ordering are IDENTICAL for both values — liveness
/// only licenses the driver to skip hardware contact; it never lets
/// any path bypass waiting for an in-flight probe to reach a terminal
/// state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeviceLiveness {
    /// The device is present and its registers are safe to access.
    Live,
    /// The device is gone; drivers must degrade to no-hardware-contact
    /// teardown (retire waiters, release resources, never reset or
    /// drain the device).
    Gone,
}

/// Context for one remove lifecycle callback.
///
/// ```compile_fail
/// fn cannot_cleanup(ctx: &drvcore::RemoveContext<'_>) {
///     let _ = ctx.add_cleanup(|| {});
/// }
/// ```
pub struct RemoveContext<'a> {
    device: Arc<DeviceObject>,
    binding: BindingRef,
    liveness: DeviceLiveness,
    _permit: &'a ContextPermit<'a>,
    _not_send_sync: PhantomData<*mut ()>,
}

impl<'a> RemoveContext<'a> {
    pub(crate) fn new(
        device: Arc<DeviceObject>,
        binding: BindingRef,
        liveness: DeviceLiveness,
        permit: &'a ContextPermit<'a>,
    ) -> Self {
        Self {
            device,
            binding,
            liveness,
            _permit: permit,
            _not_send_sync: PhantomData,
        }
    }

    /// Stable device object.
    pub fn device(&self) -> &Arc<DeviceObject> {
        &self.device
    }

    /// Exact binding instance being removed.
    pub fn binding(&self) -> &BindingRef {
        &self.binding
    }

    /// Hardware expectation for this removal. `Live` is the ordinary
    /// unbind; drivers only skip hardware contact on `Gone` (and only
    /// if they implement the degraded path — an unadapted driver
    /// keeps its current behavior, which is correct for `Live`).
    pub const fn liveness(&self) -> DeviceLiveness {
        self.liveness
    }

    /// Take this exact binding's Data for removal.
    pub(crate) fn take_data(&self) -> Result<Option<DriverData>, DataTakeError> {
        self.device.take_data(self.binding.runtime())
    }

    #[cfg(unittest)]
    pub fn with_test_context<R>(
        device: Arc<DeviceObject>,
        f: impl FnOnce(&RemoveContext<'_>) -> R,
    ) -> Option<R> {
        let binding = device.binding_ref_for_removal()?;
        let permit = ContextPermit::for_test();
        let ctx = RemoveContext::new(device, binding, DeviceLiveness::Live, &permit);
        Some(f(&ctx))
    }
}

/// Context reserved for a future PM callback. It is not invoked by kpm yet.
///
/// ```compile_fail
/// fn cannot_cleanup(ctx: &drvcore::PmContext<'_>) {
///     let _ = ctx.add_cleanup(|| {});
/// }
/// ```
pub struct PmContext<'a> {
    device: Arc<DeviceObject>,
    binding: BindingRef,
    _permit: &'a ContextPermit<'a>,
    _not_send_sync: PhantomData<*mut ()>,
}

impl<'a> PmContext<'a> {
    pub(crate) fn new(
        device: Arc<DeviceObject>,
        binding: BindingRef,
        permit: &'a ContextPermit<'a>,
    ) -> Self {
        Self {
            device,
            binding,
            _permit: permit,
            _not_send_sync: PhantomData,
        }
    }

    /// Stable device object.
    pub fn device(&self) -> &Arc<DeviceObject> {
        &self.device
    }

    /// Exact binding instance.
    pub fn binding(&self) -> &BindingRef {
        &self.binding
    }

    pub(crate) fn take_data(&self) -> Result<Option<DriverData>, DataTakeError> {
        self.device.take_data(self.binding.runtime())
    }

    pub(crate) fn restore_data(&self, data: DriverData) -> Result<(), DataInstallError> {
        self.device.restore_data(self.binding.runtime(), data)
    }

    #[cfg(unittest)]
    pub fn with_test_context<R>(
        device: Arc<DeviceObject>,
        f: impl FnOnce(&PmContext<'_>) -> R,
    ) -> Option<R> {
        let binding = device.binding_ref_for_lifecycle_write()?;
        let permit = ContextPermit::for_test();
        let ctx = PmContext::new(device, binding, &permit);
        Some(f(&ctx))
    }
}
