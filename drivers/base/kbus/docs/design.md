# kbus — Design

## Purpose

`kbus` is x-kernel's bus object model crate: it owns the bus-side roster
(`BusInstance`), the two bus-side protocols (`BusDevice` / `BusDriver`),
and the controller-role contract (`attach_controller`). It is a model
foundation crate (PRINCIPLES P7): everything above it — mechanisms,
integration, subsystems — may build on these objects; kbus itself depends
only on same-tier foundations — `kspin`/`klist` (roster base), `kida`
(the fallback ordinal pool), `kmutex` (its sleeping lock, because kida
allocation carries task-context obligations) — and references no
upstream driver-model type. The guest
test-harness mount lives in the kernel-tests execution vehicle
(`util/kxarray/crates/kernel-tests`), not in this crate's own deps.

The intended audience is developers wiring a concrete bus (child buses
per PCI-to-PCI bridge, platform bus), implementing roster consumers, or
auditing the handle-identity model.

## Background

Linux's driver core hangs devices and drivers on per-bus klists whose
nodes (the `knode_bus`/`struct klist_node` fields in drivers/base/base.h) are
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

1. **The naming waterfall** (`settle_model_name`, a separate call the
   way Linux runs `dev_set_name` BEFORE `device_add`): override ->
   fallback -> refusal, mirroring `device_add`'s naming branches
   (drivers/base/core.c) one for one. The settled string is the
   registration path's property (the object's field from admission on);
   `register_device` links handles only and stores no name copy — one
   authority, no roster double-entry. The override branch is what bus
   kinds that own positional identity use: PCI composes its BDF string
   in `pci_setup_device()` (drivers/pci/probe.c), platform its
   `"%s.%d"` name.id in `platform_device_add()`
   (drivers/base/platform.c) — both settle names in their own backends
   before reaching kbus. The fallback branch runs
   `BusNaming::name_for(device, ordinal)` from this bus's private
   ordinal (Linux `dev->id`, also kept bus/subsystem-side; gaps after
   abandoned settlements are acceptable the way Linux `ida` gaps are).
   The whole settlement runs OUTSIDE any roster lock: composition
   allocates, and allocation-free roster critical sections are this
   crate's own discipline. Refusal is fail-closed at the settlement
   step: no name + no rule = `NoName` (the `-EINVAL` arm), empty name
   from either source = `InvalidName`; a refused COMPOSITION returns its
   ordinal to the pool at once (only admitted-object release waits for
   the object-unregistration chain). Roster admission is the separate,
   handle-idempotent step that enforces coordinate uniqueness at the
   gate: a same-name late arrival self-removes with `Err(DuplicateName)`
   (no detach notification — admission never completed); link order is
   the arbiter, concurrent late arrivals each self-remove independently.
   Naming refusal and name-duplication refusal are distinct arms of one
   table: the former is a settlement-time parameter bug, the latter an
   admission-time coordinate collision.
   Enforcement of "admitted objects carry names" lands where the name
   field lands (the device object's model-name member): the waterfall
   refuses the unnamed TODAY; the object field is the admission-time
   consumer that makes skipping settlement impossible, scheduled with
   the object move.

2. **Handle identity (no numbers).** A bus, a device, and a listing are
   all identified by `Arc` pointer equality. `BusInstance` carries no
   numeric id — display name only; outward numbering is an interface
   layer concern. Registration issues no receipt: the caller's `Arc` is
   already the key that unregisters (matching Linux, where
   `device_del(device)` takes the pointer and `knode_bus` is never
   handed out). Holding a handle makes address recycling structurally
   impossible, so no anti-ABA counter exists.

3. **Rosters delegate to the klist base.** Devices and drivers are
   listed on `KList` rosters from `util/klist` (its owning shape):
   node ownership, the lock, the build-outside/apply-inside discipline,
   count coherence and the thread-safety proof live in the base —
   `intrusive-collections` itself is no longer visible in this crate.
   What the facade keeps is the bus-side contract: handle-only keying
   with no receipt, and link order as registration order.

4. **Walk protocol (the base's).** `walk_devices` / `walk_drivers`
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

5. **Contracts.**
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
     `struct device *` (the `bridge` field of `struct pci_bus` in include/linux/pci.h), likewise with no
     separate "dead" state; bridge-specific expression stays in
     subsystem code.

6. **Leaf discipline.** Protocol traits reference no upstream types;
   the roster API takes and returns only protocol handles, so no
   upstream handle can leak in. A consumer that seems to require one is
   a stop-and-rule point, not a license to widen the leaf.

7. **Same-slot lookup ports** (`find_device` / `find_driver`, public):
   predicate walks of the bus's OWN rosters answering with the first
   pinned handle that hits — the Linux shape of `pci_get_slot()`
   (drivers/pci/search.c) and `bus_find_device()` (drivers/base/bus.c):
   the bus searches itself, the predicate runs outside any roster lock
   (the walk protocol never holds one across consumer code), and the
   answer carries its own reference (it outlives unregistration).
   Coordinate uniqueness is the admission gate's invariant
   (`register_device` rejects same-name late arrivals); the find port
   does not restate or police it — no duplicate counting, no logging.
   Global locate-then-search
   stays the P3 handoff: locate the bus instance, then find inside it.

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

Kernel lane (`ut-tests/kbus_inventory.rs`, seventeen groups, def_test
harness, mounted from the crate root): listing, idempotence,
unlink-before-notify, weak controller, handle-not-name identity,
bus-death self-recognition, walk-under-change refcount probes, the
`Send + Sync` compile-time pin, the detach-timing spec (group 9: the
callback observes an already-clean roster and a usable handle), the
naming waterfall groups (override verbatim, fallback composition,
per-bus ordinal advance, layered fail-closed refusals), the find-port
groups (predicate hit/miss, pinned answer, twins return first in
link order), and the
refused-composition ordinal-return pin (group 17). The suite is
kernel-coupled by its ordinal source (kida's search enters the RCU
read side, which has no host provider — CG-051 placement); kbus has no
kernel consumer yet; the execution vehicle is kxarray-kernel-tests
(temporary reverse-edge mount, architect-approved with P2 deadline:
migrates to kbus's own mount when the device-object move gives kbus
a kernel consumer). The suite runs in the guest UT image today.
