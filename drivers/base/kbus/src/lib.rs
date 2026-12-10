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
//!    bus-side intrusive list nodes (`Arc` wrappers carrying the handle,
//!    the stand-in for Linux's `knode_bus` — node under the bus's name,
//!    never inside the registrant) and read by a klist-protocol walk
//!    (the cursor's node pinned by the walk; yielded handles are
//!    device-level clones).
//!    Rosters are keyed by handle on both sides: unregister matches
//!    pointer equality, link order is registration order. The trait
//!    definitions are kbus-owned and MUST NOT reference upstream types
//!    (registration takes and returns nothing but the protocol handle, so
//!    no upstream type can leak in — if a consumer seems to require one,
//!    that is a stop-and-rule point, not a license to widen the leaf).
//! 3. The `BusDevice` / `BusDriver` protocols themselves, with minimal
//!    method sets derived from their actual consumers (match dispatch,
//!    removal walk, power transition, logging).
//!
//! The leaf boundary this crate keeps: no driver-model peer or upstream
//! library as a dependency; low-level kernel primitives (kspin,
//! intrusive-collections) are inside the allowed perimeter.
//!
//! Linux counterpart (PRINCIPLES P11): `struct bus_type` callbacks
//! (drivers/base/bus.c:941 bus_register — type registration) plus the
//! per-bus device list; NOT a like-for-like: this repo's `BusInstance` is a
//! multi-instance object (one child bus per PCI-to-PCI bridge) where Linux
//! has a single `bus_type` instance per bus kind. The two-word ruling
//! stands: `bus_register` = type registration, `bus_instance_add` =
//! instance birth (difference documented in the P2 family).

#![no_std]
#![deny(missing_docs)]

extern crate alloc;

mod instance;
mod proto;

pub use instance::{BusInstance, DeviceWalk, DriverWalk};
pub use proto::{BusDevice, BusDriver};
