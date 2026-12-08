# kpsi — Security and Reliability

## Trust boundaries

| Boundary | Direction | Trust |
|---|---|---|
| Trigger command write (`/proc/pressure/*`) | userspace → kernel | **Untrusted.** Parsed and bounds-checked before registration. |
| Stall samples (`record_stall`) | `ktask` sampler → kpsi | Trusted kernel caller; duration is a `u64` ns. |
| Reclaim provider | `kalloc`/`pagecache` → kpsi | Trusted kernel implementation; counts are `u64` pages. |
| Stall sink registration (`hooks::install`) | kernel init → `ktask` | One-shot (`klazy::Once`); a second call cannot replace the sink. |
| procfs read/poll | kernel → userspace | Output is generated text; no user pointers dereferenced here. |

## Attack surface

- `trigger::parse_trigger_command`: the only userspace-controlled input. It
  rejects non-UTF-8, unknown kind tokens, non-numeric/overflowing values, extra
  tokens, and out-of-range bounds (`EINVAL`). Window is clamped to
  500ms..10s and threshold must be below window, preventing a trigger that
  fires every sample or never expires.
- Trigger count: each write appends one trigger to a per-open list capped at
  `TRIGGERS_PER_FILE_MAX` (8); a write beyond the cap is rejected (`OutOfRange`).
  This bounds the kernel memory one file description can pin. A process can still
  open many fds; a global trigger-count ceiling across all opens is follow-up
  hardening. The per-cgroup registry is likewise bounded by pruning retired
  cgroups (see below).

## Unsafe inventory

None. The crate uses atomics, `Mutex`, `Arc`, and `PollSet`; no `unsafe`, no
raw pointers, no FFI.

## Memory-safety invariants

- Totals/averages are `AtomicU64`; `record_stall` uses `fetch_add` (wrapping on
  overflow is acceptable for a monotonic counter; totals are ns since boot).
- `Trigger` identity is a unique `id`; `Drop` removes by id, never by pointer
  equality with `&mut self`, avoiding aliasing assumptions.
- `Arc<Trigger>` is owned by the procfs open file; dropping it unregisters
  exactly once.

## Thread-safety conditions

- `record_stall`: any context (relaxed atomic). It is also the stall-sink
  forwarder, which `ktask` may call with IRQs masked under its sampler spinlock;
  the forwarder therefore only maps enums and does the atomic add.
- `update`/`create`/`drop`/`check`: task/worker context; may block on mutex and
  wake pollers. Lock order: resource `triggers` list → trigger `state`. The
  `sample` mutex is independent and never held while taking `triggers`.
- `memcg` registry: the `REGISTRY` mutex is outermost; under it `update` may take
  a node's `sample`/`triggers` mutex and `memacct`'s tree lock. No path takes
  `REGISTRY` while holding any of those, so the order cannot invert. `attribute`
  takes `REGISTRY` (via `get_or_create`) without holding other locks.
- `PollSet::wake` is called after releasing the trigger list lock.

## Threat analysis

| Threat | Impact | Mitigation |
|---|---|---|
| Malformed trigger command | Invalid state / panic | Strict parse + bounds; `EINVAL`, no panic. |
| Trigger flooding | CPU/memory exhaustion in `evaluate` | Per-open lifetime; bounds; per-file cap (`TRIGGERS_PER_FILE_MAX`). Global ceiling is follow-up. |
| Per-cgroup registry growth | Memory exhaustion via many cgroups | Entries pruned once the cgroup is gone from `memacct`, no trigger remains, and the registry is the sole holder; identities never reused. |
| Overflow in threshold/window ns conversion | Wrong window | `validate` bounds window ≤ 10s, so `*1000` cannot overflow `u64`. |
| Stale trigger after close | Use-after-free / spurious wake | `Arc` + `Drop` unregister; `take_event` is one-shot. |
| Reclaim provider misreport | Spurious pressure stalls | Provider is trusted kernel code; counts are 0 before the page allocator is ready, and `StubReclaim` is a no-op. |
| Reclaim evicting a folio an owner still needs | Data loss / stale read | `pagecache::reclaim` detaches only clean, unlocked, non-writeback folios, re-validated under the index lock; existing pins keep their backing. |
| Stall-mark leak skewing `full` permanently | Wrong pressure reported to `lmkd` | Marks are RAII guards; `ktask` also clears every mark on `Exited`, and counters use idempotent per-task membership. |
| Registry growth without a consumer | Memory exhaustion | `pagecache` registers mappings only after `reclaim::enable()`; the pass prunes dead `Weak`s. |

## Failure handling

All fallible paths return `KResult`/`VfsResult` and propagate with `?`. No
`todo!`, `unimplemented!`, or reachable panic. Allocation failure in `create`
(vec push) propagates as `NoMemory` via the allocator; `format` uses `String`
which may fail allocation — procfs read surfaces that as `NoMemory`.

## Known limitations

- Per-file trigger cap is enforced; a global trigger-count ceiling across all
  opens is not yet implemented.
- Per-cgroup `full` is reported zero (no memcg-scoped population yet); only
  `some` is attributed, from the direct-reclaim throttle.
- `full` is reclassified at population transitions and at the 2s sample, not
  continuously; a non-idle population change while nothing is stalled is not
  integrated (it cannot change the classification in that case).
- Block-layer waits, fault-path direct reclaim and memcg throttling are sampled;
  Linux-style sleep-delay over-high throttling and global-watermark direct
  reclaim are not, so that pressure is under-reported.

## Audit checklist

- [ ] Trigger parse rejects all malformed inputs without panic.
- [ ] Window/threshold bounds prevent overflow and degenerate triggers.
- [ ] `Drop` unregisters exactly once; no stale triggers after close.
- [ ] Lock order (list → state) is consistent; wake outside list lock.
- [ ] `record_stall` is IRQ-safe (no lock/alloc), including as the sink forwarder.
- [ ] No `unsafe`; no reachable panic; errors propagate via `?`.
- [ ] Stall guards end on every return path; exit clears leaked marks.
- [ ] Reclaim never waits for a folio another task owns.
- [ ] `hooks::install` is idempotent; the worker is spawned once.