# kbus — Design

## Purpose

`kbus` is x-kernel's bus object model crate: it owns the bus-side roster
(`BusInstance`), the two bus-side protocols (`BusDevice` / `BusDriver`),
and the controller-role contract (`attach_controller`). It is a model
foundation crate (PRINCIPLES P7): everything above it — mechanisms,
integration, subsystems — may build on these objects; kbus itself depends
only on low-level primitives (`kspin`, `intrusive-collections`) and
references no upstream driver-model type.

The intended audience is developers wiring a concrete bus (child buses
per PCI-to-PCI bridge, platform bus), implementing roster consumers, or
auditing the handle-identity model.

## Background

Linux's driver core hangs devices and drivers on per-bus klists whose
nodes (`knode_bus`, `struct klist_node` in `drivers/base/base.h:83`) are
embedded inside each object's private data, iterated by the
`klist_iter`/`klist_next` refcounted walk (`lib/klist.c`). The two
mechanisms that machinery exists to provide — stable iteration under
concurrent mutation, and late destruction of unlinked nodes — are native
to a reference-counted language, so kbus keeps the SHAPE (bus-side
roster, per-step node pin, unlink-before-notify) without the embedded
node: the roster owns a wrapper node per listing, and registrants stay
link-free.

`BusInstance` is a multi-instance object (one child bus per bridge),
where Linux has one `bus_type` instance per bus kind. The two-verb
ruling stands (documented in the P2 difference family): `bus_register` =
type registration, `bus_instance_add` = instance birth.

## Design

1. **Handle identity (no numbers).** A bus, a device, and a listing are
   all identified by `Arc` pointer equality. `BusInstance` carries no
   numeric id — display name only; outward numbering is an interface
   layer concern. Registration issues no receipt: the caller's `Arc` is
   already the key that unregisters (matching Linux, where
   `device_del(device)` takes the pointer and `knode_bus` is never
   handed out). Holding a handle makes address recycling structurally
   impossible, so no anti-ABA counter exists.

2. **Bus-side intrusive rosters.** Devices and drivers are listed as
   `Arc` wrapper nodes (`{handle, link}`) on an intrusive linked list
   under one `SpinNoPreempt` per roster. The node is built outside the
   lock; the critical section only links or unlinks — allocation never
   runs under the lock, which is what backs the interrupt-reachability
   promise for hotplug-era callers (deferred-probe queue discipline,
   `drivers/base/drvcore/src/lifecycle/deferred.rs` header).

3. **Walk protocol (klist shape).** `walk_devices` / `walk_drivers`
   return iterators that pin exactly one node at a time — the walk's
   own cursor anchor, the Rust `n_ref` — while yielded handles are
   device-level clones on their own account. The roster is never
   emptied while walked, consumer code never runs under the lock, and
   an unlinked node dies exactly when roster and walk have both let
   go. Divergence from Linux (P2): where `klist_next` relinks around
   dead nodes, this safe port STOPS when the cursor's node is
   concurrently unregistered — walk-while-removing consumers must
   contract to restart-style or pre-snapshot shape, ruled at their
   design review.

4. **Contracts.**
   - Detach notification (`on_bus_detach`): runs AFTER unlink, outside
     the lock; re-registering from inside it is forbidden; it is the
     `device_del` unlink→notify ordering, not binding semantics.
   - Controller role: `attach_controller` is attestation, not
     validation — kbus neither verifies nor can verify who produced a
     bus (no parent roster). The weak back-reference means the bus
     never keeps its controller alive. The `controller_alive` probe
     returns `false` for two distinct shapes — never-attached (the
     assembly window) and attached-then-gone (the bus-death reading:
     an upgrade failure) — so an assembly-phase caller must not read
     `false` as death; attachment is its next step, not a post-mortem
     fact. Linux counterpart: `pci_bus->bridge` is a plain
     `struct device *` (`include/linux/pci.h:730`), likewise with no
     separate "dead" state; bridge-specific expression stays in
     subsystem code.

5. **Leaf discipline.** Protocol traits reference no upstream types;
   the roster API takes and returns only protocol handles, so no
   upstream handle can leak in. A consumer that seems to require one is
   a stop-and-rule point, not a license to widen the leaf.

## Shape history

Rosters began as credential-keyed ordered maps (`BTreeMap` + issued
receipts). Two corrections moved them here: the map allocated under the
lock (contradicting this crate's own critical-section rule), and once
unregistration scans anyway, a receipt is a redundant alias for the
handle the caller already holds. The credential type was removed
entirely; the walk protocol replaced snapshot cloning. The recorded
misdiagnosis along the way (a test expectation contradicting the
documented stop-on-removal contract was first blamed on a nonexistent
use-after-free) is kept in the PR history as a process case.

## Testing

Host lane (`tests/kbus_inventory.rs`, eight groups): listing,
idempotence, unlink-before-notify, weak controller, handle-not-name
identity, bus-death self-recognition, walk-under-change refcount
probes, and the `Send + Sync` compile-time pin. kbus rides the host
lane because a crate without a kernel consumer is not linked into the
kernel test image.
