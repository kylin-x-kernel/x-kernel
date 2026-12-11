# kbus — Design

## Purpose

`kbus` is x-kernel's bus object model crate: it owns the bus-side roster
(`BusInstance`), the two bus-side protocols (`BusDevice` / `BusDriver`),
and the controller-role contract (`attach_controller`). It is a model
foundation crate (PRINCIPLES P7): everything above it — mechanisms,
integration, subsystems — may build on these objects; kbus itself depends
only on low-level primitives (`kspin`, `klist`) and references no
upstream driver-model type.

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

2. **Rosters delegate to the klist base.** Devices and drivers are
   listed on `KList` rosters from `util/klist` (its owning shape):
   node ownership, the lock, the build-outside/apply-inside discipline,
   count coherence and the thread-safety proof live in the base —
   `intrusive-collections` itself is no longer visible in this crate.
   What the facade keeps is the bus-side contract: handle-only keying
   with no receipt, and link order as registration order.

3. **Walk protocol (the base's).** `walk_devices` / `walk_drivers`
   return the base's `KWalk`: exactly one cursor node pinned per step,
   yielded handles are device-level clones, consumer code never runs
   under a roster lock, and an unlinked node dies when roster and
   walk have both let go (protocol and Linux anchors in
   `util/klist/src/list.rs`). The consumer duty stays documented HERE,
   where teardown callers meet it: the walk STOPS when its cursor's
   node is concurrently unregistered (the base's documented divergence
   from Linux relinking, P2 family), so walk-while-removing consumers
   contract to restart-style or pre-snapshot shape, ruled at their
   design review.

4. **Contracts.**
   - Detach notification (`on_bus_detach`): runs AFTER the entry
     leaves the roster, with no base lock held and the returned
     handle fully live (the internal node is already retired at notify
     time — pinned by test group 9); re-registering from inside it is
     forbidden by contract. It is the `device_del` unlink→notify
     ordering, not binding semantics.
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

Host lane (`tests/kbus_inventory.rs`, nine groups): listing,
idempotence, unlink-before-notify, weak controller, handle-not-name
identity, bus-death self-recognition, walk-under-change refcount
probes, the `Send + Sync` compile-time pin, and the detach-timing
spec (group 9: the callback observes an already-clean roster and a
usable handle — the migrated shape pinned as behaviour, not footnote). kbus rides the host
lane because a crate without a kernel consumer is not linked into the
kernel test image.
