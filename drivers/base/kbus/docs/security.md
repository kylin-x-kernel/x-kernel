# kbus — Security and Reliability Analysis

## Scope

The whole crate: `src/lib.rs`, `src/instance.rs` (rosters, walk
protocol, controller role), `src/proto.rs` (protocol traits), plus the
host-lane suite in `tests/`. kbus holds no I/O, no firmware input, no
syscalls; its trust surface is purely concurrency and unsafe Rust.

## Trust Model

```text
caller threads (bus subsystems, later mechanisms)
   |
   | inputs: Arc<dyn BusDevice|BusDriver> handles, &Arc keys
   v
BusInstance  (one SpinNoPreempt per roster)
   +-- Safe boundary: all roster access serialised by the roster lock
   +-- unsafe core: three pointer operations in the walk pin step
   v
yielded handles (Arc clones; caller-owned lifetime)
```

Callers are trusted to obey the documented contracts (detach callbacks
do not re-enter; controller attachment attests relations kbus cannot
verify). Breaking those contracts degrades callers, not the crate's
memory safety.

## Unsafe surface (complete audit list)

1. `pin` / `pin_driver` (`src/instance.rs`):
   `Arc::increment_strong_count` + `Arc::from_raw` on a raw node
   pointer. Preconditions, restated at each of the four call sites with
   SAFETY comments:
   - pointer source: the node is a live roster member whose ownership
     handle is exactly `Arc<DeviceNode>` / `Arc<DriverNode>` (the
     adapter's pointer ops), so the rebuild is symmetric; the pointer
     comes from `NonNull::from(&*cursor.get())` or `Arc::as_ptr` of a
     node the walk itself pins;
   - pin lifetime: the strong count is incremented before the `Arc` is
     handed out, so the node cannot die while any returned owner
     exists; owners drop outside the roster lock;
   - lock timing: every call runs with the roster lock held — the same
     lock serialises every unlink, so no concurrent removal can race a
     cursor read; the cursor anchor's liveness is additionally held by
     the walk's own `Option<Arc<..>>`;
   - `debug_assert!` guards the non-null precondition (CG-044).

2. `intrusive_adapter!` expansions (two, `src/instance.rs`): macro-owned
   unsafe impls (`Adapter`, link offset) over private node types whose
   `link` field is never exposed — the offset is generated from
   `offset_of!`, no hand-written pointer arithmetic.

3. `unsafe impl Send/Sync` for `DeviceRoster` / `DriverRoster`:
   justification is that reachability is lock-only, list links are
   touched nowhere outside the lock, and every payload handle is
   `Send + Sync` by the protocol trait bound. A compile-time pin in
   the host suite (`bus_instance_is_send_sync`) keeps this from being
   silently lost.

## Concurrency invariants

- No allocation, log call, or callback runs inside a roster lock.
- Unlink-before-notify ordering is the detach contract (Linux
  `device_del` shape); walkers pin the cursor node, so a node unlinked
  under a walker cannot be freed until the walk releases it.
- Roster `count` is lock-guarded bookkeeping; the suite pins
  `count == walk.count` after every operation sequence.

## Resource limits

Lists are bounded by system reality (tens of entries per bus instance).
Unregistration scans are O(n) pointer compares — documented, not
audited as DoS surface; no untrusted input reaches kbus APIs.

## Residual risks

- Callback re-entry into roster operations from `on_bus_detach`
  self-deadlocks the spinlock: documented as forbidden, not
  mechanically prevented (same posture as the deferred-probe queues).
- The stop-on-current-removal walk truncation can silently shorten
  walk-while-removing consumers that skip the restart-or-collect design
  ruling; mitigated by the contract text in `DeviceWalk` docs.
