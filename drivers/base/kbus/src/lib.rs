// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Bus objects and the bus-side protocols.
//!
//! The name is the contract (PRINCIPLES P3); this crate owns three things:
//!
//! 1. Handle-identity buses: the roster holds strong references (`Arc`),
//!    the device side keeps a weak back-reference, and a bus is identified
//!    by handle pointer equality — kbus forges no numeric identity of its
//!    own, and issues no receipt either: the handle a registration takes
//!    IS the key that unregisters. What remains here for display is a
//!    name only; any outward numeric id is an interface-layer concern
//!    (the registry's `BusId` bridge), not part of the bus model.
//! 2. `BusInstance` rosters: devices and drivers are both listed as
//!    `KList` rosters from the klist base (nodes under the bus's name,
//!    never inside the registrant — the stand-in for Linux's `knode_bus`
//!    shape; reads run the base's klist anchor protocol, yielded handles
//!    are device-level clones).
//!    Rosters are keyed by handle on both sides: unregister matches
//!    pointer equality, link order is registration order. The trait
//!    definitions are kbus-owned and MUST NOT reference upstream types
//!    (registration takes and returns nothing but the protocol handle, so
//!    no upstream type can leak in — if a consumer seems to require one,
//!    that is a stop-and-rule point, not a license to widen the leaf).
//! 3. Naming (the model-name waterfall, split as Linux splits it:
//!    `dev_set_name` BEFORE `device_add`):
//!    `settle_model_name(device, Option<name>)` runs the waterfall
//!    outside any roster lock — the override shape (PCI BDF strings,
//!    firmware node names) is used verbatim; otherwise the bus's
//!    fallback rule composes from its private ordinal pool (a `kida`,
//!    the counterpart of `dev->id`; refused compositions return their
//!    ordinal at once, while numbers settled for admitted objects return
//!    when the object-unregistration chain lands — the deliberate
//!    half-boundary, not a leak); neither, and the settlement is refused
//!    (`RegisterError::NoName`, the `-EINVAL` arm — settlement fails
//!    closed; roster admission is the separate, handle-idempotent step
//!    that enforces coordinate uniqueness at the gate — a same-name
//!    late arrival self-removes with `Err(DuplicateName)`, no detach
//!    notification — and the object's name-bearing field lands with the
//!    caller that consumes this result). An empty name is `InvalidName` (a
//!    parameter bug). The settled string belongs to the registration
//!    path (the object's field from admission on); `register_device`
//!    then links the handle and keeps NO name copy — one authority,
//!    no roster double-entry. **Display name** (`BusDevice::name`,
//!    type-level, static) and **model name** (per-bus unique instance
//!    name) are two different words by ruling: nothing in this crate
//!    uses the bare word for both.
//! 4. The `BusDevice` / `BusDriver` protocols themselves, with minimal
//!    method sets derived from their actual consumers (match dispatch,
//!    removal walk, power transition, logging).
//!
//! The leaf boundary this crate keeps: no driver-model peer or upstream
//! library as a dependency; low-level kernel primitives (kspin, klist)
//! are inside the allowed perimeter.
//!
//! Linux counterpart (PRINCIPLES P11): `struct bus_type` callbacks
//! (`bus_register()` in drivers/base/bus.c — type registration) plus the
//! per-bus device list; NOT a like-for-like: this repo's `BusInstance` is a
//! multi-instance object (one child bus per PCI-to-PCI bridge) where Linux
//! has a single `bus_type` instance per bus kind. The two-word ruling
//! stands: `bus_register` = type registration, `bus_instance_add` =
//! instance birth (difference documented in the P2 family).
//! 5. Same-slot lookup: `find_device` / `find_driver` walk the bus's own
//!    roster with a caller predicate and return the first pinned handle
//!    that hits (Linux `pci_get_slot()` / `bus_find_device()` — search
//!    lives on the bus, not in a global table). Coordinate uniqueness is
//!    the publication gate's invariant; the find port does not restate or
//!    police it. `register_device` enforces uniqueness at the admission
//!    gate: a same-name late arrival self-removes (`Err(DuplicateName)`,
//!    no detach — admission never completed); link order is the arbiter.
//!    The planned global-lookup retirement enters through these ports:
//!    locate the bus instance, then find.

#![no_std]
#![deny(missing_docs)]

extern crate alloc;

mod instance;
mod proto;

pub use instance::BusInstance;
pub use proto::{BusDevice, BusDriver, BusNaming, RegisterError};
