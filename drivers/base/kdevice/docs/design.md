# kdevice — Design

## Purpose

`kdevice` is x-kernel's device object model crate: the home of the
`DeviceObject` stable identity and its data vocabulary. It is a model
foundation crate (PRINCIPLES P7) — mechanisms (registry, lifecycle,
dispatch, topology) live in `drvcore` and depend on this crate, never
the reverse. Upper layers (subsystems, integration, fs/io) may consume
the model directly.

The intended audience is developers adding device-model members, or
auditing what belongs to the model versus the machinery around it.

## Birth doctrines

1. **One member, one vote.** Membership is granted item by item, each
   through its own reviewed ruling; the crate admits nothing wholesale.
   A member list lives in this document and grows exactly as fast as
   rulings land.
2. **Identity is the handle.** Objects enter `Arc`-shaped: identity is
   handle pointer equality. The crate forges no numeric ids of its own;
   legacy numeric identity in the mechanism layer is a retirement
   target (the gate rule of §23/P13: unregistering tears down every
   in-register record first, then releases), not a pattern to copy.
3. **No location vocabulary in the generic layer.** Position is
   subsystem knowledge (the PCI side owns slot indices; firmware
   nodes reach devices through the fwnode handle; the bus owns naming).
   The device model carries parent handle + model name — the Linux
   shape taken to its end.

## Admitted members

| # | Field | Type | Ruling | Linux anchor |
|---|-------|------|--------|--------------|
| 1 | `name` | `String` (private) | constructor-required, read via `name() -> &str` | `kobject.name` (kobject.h), `dev_set_name()` (core.c), `dev_name()` (device.h) |

Divergence from Linux: the name is constructor-required (no unnamed
window), whereas Linux writes it via `dev_set_name()` inside
`device_add()` after construction. Tighter birth form: microkernel
adaptation, no unnamed publication is reachable.

Non-emptiness and uniqueness are NOT object invariants: the settlement
gate (`InvalidName`) and the bus admission gate (`DuplicateName`)
enforce them upstream. The object only holds.

## Linux counterpart

`struct device` (include/linux/device.h:703) and its value vocabulary:
`dev_t` numbering (fs/char_dev.c), the `driver_data` opaque pointer,
`dev_name`/kobject name (lib/kobject.c). Mechanism-bearing Linux
functions — `device_add`/`device_del` (drivers/base/core.c),
`bus_find_device` (drivers/base/bus.c) — have counterparts that stay
in `drvcore`: this crate owns the noun, not the verb.

## Members

### `DeviceState` (`src/state.rs`)

The device lifecycle enum — `Discovered / Matched / Bound / Active /
Removing / Removed` — with the `#[repr(u8)]` atomic codecs
(`as_u8`/`from_u8`/`as_str`) that back lock-free hot reads. Only the
VOCABULARY lives here; every state TRANSITION (store sites, ordering,
the `DeviceUse` admission rollback) stays in `drvcore` with the
binding runtime. Linux has no single state machine: the semantics are
spread across `dev->driver` presence, `dev->p->dead`, and the runtime
PM status (include/linux/pm_runtime.h) — this linear six-state form
is the documented P2 aggregation serving the single-atomic read need.

## Surface rule

The crate carries exactly its admitted members and nothing else: no
registry access, no allocation counters, no upstream mechanism
imports. Dependencies: `unittest` (the cfg(unittest) test-harness
mount, same tier as kxarray/kclass); any future member that would
import a mechanism crate is a stop-and-rule point, not a license to
widen the edge.
