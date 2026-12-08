# kpsi — Design

## Purpose and scope

`kpsi` implements Pressure Stall Information (PSI): how much time tasks spend
stalled on memory, CPU, or I/O, exposed through `/proc/pressure/{memory,cpu,io}`
and pollable triggers. Android's `lmkd` polls these triggers to decide which
apps to kill; `system_server` reads the averages to trim caches.

The crate owns six things:

- `account`: per-resource `some`/`full` stall-time totals, Linux-style
  10s/60s/300s fixed-point averaging, and the procfs text rendering.
- `trigger`: registration, validation, windowed evaluation, and one-shot poll
  events for `some|full <threshold_us> <window_us>` commands.
- `memcg`: per-cgroup memory pressure (the cgroup-v2 `memory.pressure` data
  plane), attributed from the fault-path direct-reclaim throttle.
- `reclaim`: watermark math and a kswapd-like check over a `ReclaimProvider`.
- `provider`: that trait implemented over `kalloc` page counts and
  `pagecache::reclaim`.
- `hooks`: registration of the scheduler stall sink and the periodic
  sampling/reclaim worker.

It does **not** own page ownership, cgroup membership, the scheduler, or the
procfs nodes. Stall samples are pushed in by `ktask`'s sampler; the procfs
adapter lives in `fs/filesystems/procfs`. See `WIRING.md` for what remains
outside this crate.

## Architecture

```text
ktask::psi sampler          Io stall guards                 provider reclaim guard
  (state transitions,         pagecache folio waits,          (stall_guard(Memory))
   stall marks)               fs/block SeekableDisk I/O,
                              memspace fault-admission wait
                              (each stall_guard(Io))
        │ ktask stall sink → hooks::forward_stall
        │ record_stall(resource, kind, ns)      [atomic add, any context]
        ▼
account::SYSTEM (Lazy<System>)
  per resource:
    total_ns[some/full]      AtomicU64           cumulative stall time
    avg[some/full × 3]       AtomicU64           fixed-point 10/60/300s
    sample                   Mutex<Sample>       2s sampling cursor
    triggers                 Mutex<Vec<Arc<Trigger>>>
    poll_set                 PollSet             broadcast wake
        │ hooks::sample_loop every 2s (kernel task "kpsid"):
        │   ktask::sample_stalls() → account::update(now_ns)
        │   → memcg::update(now_ns) → reclaim::check
        ▼
trigger::evaluate → event + poll_set.wake()
        ▲
procfs pressure file: read=format(), write=trigger::create() (bounded per-open
list), poll=take_event()+PRI|ERR, register_poll=account::register_poll()
cgroupfs memory.pressure (wired separately): kpsi::memcg::MemcgPressure
```

## Execution context

- `record_stall`: relaxed atomic add only; safe from IRQ/softirq/task context.
- `update`, `trigger::create`, `Trigger::drop`, `reclaim::check`: take mutexes
  and may wake poll waiters; task/worker context only.
- procfs `read`/`poll`: lock-free atomic snapshots plus a short trigger mutex;
  syscall context.

## State machines

### Averaging

Every `SAMPLE_PERIOD_NS` (2s), `update` computes `running = total > last_total`
per kind and applies `decay_avg(prev, exp, running)` for each window. A
continuously stalled resource converges to `FIXED_1` (100%); an idle one to 0.
`fixed_to_pct_x100` renders two-decimal percentages.

### Trigger

`create` snapshots the current total as `last_value` and `now` as
`last_update`. On each `evaluate`, once `now - last_update >= window`, growth
`total - last_value` is compared to `threshold`; reaching it sets the one-shot
`event` and wakes the resource `PollSet`. The window then restarts. `poll`
consumes the event (`take_event`), so it is reported once per wakeup. Dropping
the trigger handle unregisters it.

## Concurrency model

- Totals and averages are atomics; reads never lock.
- Per-resource `sample` mutex serializes the 2s fold.
- Per-resource `triggers` mutex guards the list; `evaluate` holds it while
  taking each trigger's `state` mutex (consistent order: list → state).
- `PollSet` is IRQ-safe broadcast; wake happens after releasing the list lock.

## Design decisions

1. **Push-based sampling with a reversed dependency.** `ktask` cannot depend on
   `kpsi` (`kpsi -> ksync -> ktask` would be a cycle), so `ktask` owns the
   sampler and `kpsi` registers a sink into it — the same arrangement as
   `ktask::tracing_hooks` and `ktracing`. The accounting stays unit-testable and
   `KFEAT_PSI` still gates only `kpsi`/`procfs`.
2. **Linux fixed-point averaging.** Reuses the `EXP_10s/60s/300s` decay shape so
   readouts match Linux semantics; no floating point.
3. **Provider-based reclaim.** `reclaim` keeps the watermark decision; the
   `provider` adapter supplies `kalloc` page counts and calls
   `pagecache::reclaim`. `StubReclaim` remains for tests and for a kernel without
   the provider, where `check` is a no-op.
4. **Bounded per-open triggers.** The procfs adapter appends one trigger per
   write to a per-open list capped at `TRIGGERS_PER_FILE_MAX` (8); close drops
   them all, matching Linux's per-fd trigger lifetime while bounding the kernel
   memory one file description can pin. Triggers are source-agnostic
   (`trigger::TriggerSource`), so the same machinery serves global resources and
   per-cgroup nodes.
5. **One worker for sampling and reclaim.** Both need sleepable context, and
   billing stalls before folding averages means a window always sees the stalls
   up to its own instant. Registration is idempotent (`klazy::Once`), so a second
   procfs instance does not respawn the worker.

## Resource lifecycle

`Trigger` is `Arc`-owned by the open file description; `Drop` removes it from
the resource list by id. `SYSTEM` is a `Lazy` singleton living for the kernel
lifetime. Averages/totals are never freed.

## Stall classification

| Resource | Producer | `some` | `full` |
|---|---|---|---|
| CPU | `ktask` state transitions: `Ready` timestamps, `Running` bills | sum of per-task runnable waits | not reported (always 0, as Linux) |
| Memory | `provider::MmReclaim::reclaim` guard (background pass); `direct_reclaim::throttle` guard (fault-path `memory.high` direct reclaim) | union interval, ≥1 task stalled | every non-idle task stalled |
| I/O | `pagecache` folio `Locked`/`Writeback` waits; `fs/block` `SeekableDisk` sync device I/O; `memspace` fault-admission retry wait; `kdriver` `HostBlockWaiter::wait_completion` (block-core bio submit→completion wait) | union interval, ≥1 task stalled | every non-idle task stalled |

The folio content lock is held across read-in and the writeback bit across
writeout, so both folio waits are block-I/O stalls. `SeekableDisk::read`/`write`/
`flush` bill the filesystem-facing submit→completion wait, and
`resolve_page_fault`'s admission retry bills the file read-in/write wait; all are
I/O. The host block wait provider (`kdriver::block_completion`) bills the
block-core bio submit→completion wait that every synchronous bio passes through,
covering raw block I/O outside the page cache and `SeekableDisk`. Nested Io guards
on one task are idempotent, so the population is not double-counted. `ktask` owns
the population counters and the exact interval math; see `task/ktask/src/psi.rs`.

## Direct-reclaim throttle (memory.high)

`direct_reclaim` is the allocator-side Memory-stall producer. `memspace`'s waiting
fault path (`resolve_page_fault`) calls a provider hook before each fault; `kpsi`
installs `direct_reclaim::throttle` into it. When the faulting task's memory cgroup
is over `memory.high`, the throttle reclaims a bounded batch of clean page-cache
folios itself (direct reclaim) under `stall_guard(Memory)`, then returns. The
dependency is reversed (`kpsi -> memspace`, never the reverse) so core MM does not
depend on the pressure crate; the hook is a once-published function pointer, inert
(one `Acquire` load) when PSI is disabled.

This is a minimal bounded throttle, not Linux's full `mem_cgroup_handle_over_high`:
one bounded batch per fault, no sleep-delay loop, no per-cgroup target negotiation,
and no global-watermark direct reclaim (the background pass covers global
watermarks). The guard is taken only when a reclaim pass actually runs, so a fault
within `memory.high` is never billed.

## Per-cgroup memory pressure (memory.pressure)

`memcg` is the data plane behind cgroup-v2 `memory.pressure`. Because `memacct`
cannot depend on `kpsi` (`kpsi -> memacct` already), the per-cgroup state is keyed
here by `MemcgId` in a registry rather than embedded in the accounting node.

- **Attribution.** The fault-path `direct_reclaim::throttle` measures its reclaim
  span and calls `memcg::attribute(node, Some, ns)`, which bills the node **and
  every ancestor**, so a parent's pressure includes its descendants (hierarchical,
  as Linux). This is the per-task Memory-stall producer the kernel has; background
  reclaim is system-wide and not attributed to a single cgroup.
- **`some` vs `full`.** `some` is the attributed stall time. `full` is reported
  zero: a per-cgroup `full` needs a memcg-scoped stall population in the `ktask`
  sampler, which does not exist yet. Zero is reported rather than fabricating a
  classification from `some`.
- **Averaging/triggers.** Each node reuses `account::Averager` and a
  `trigger::TriggerSource`, so the decay math and trigger window logic have one
  implementation. `memcg::update` (called by the same 2s worker) folds averages,
  evaluates triggers, and prunes retired cgroups.
- **Lifetime.** The registry holds an `Arc` per observed cgroup; a cgroupfs open
  keeps its own `Arc` via `get_or_create`. An entry is pruned once its cgroup is
  gone from `memacct`, no trigger remains, and the registry is the sole holder.
  Identities are never reused, so a late lookup cannot alias a newer cgroup.
- **File node.** The cgroupfs `memory.pressure` file is wired separately
  (`fs/filesystems/cgroup2fs`, outside this crate); see `WIRING.md` §6.4.

## Second-chance page-cache reclaim

`pagecache::reclaim` is not a true LRU. Folios carry a `REFERENCED` bit set on
access (one relaxed atomic OR in the read/write funnels); reclaim clears the bit
and skips a marked folio for one pass, evicting it on a later pass only if it was
not re-accessed. This clock / second-chance scheme approximates LRU without an
intrusive list or a hot-path lock. A true LRU (exact order, O(1) move-to-front)
would need an intrusive per-folio link, a global LRU lock, and changes to every
folio lifecycle path; that larger change is deliberately out of scope.

## Known limitations

- Per-cgroup PSI data plane is present (`memcg`); the cgroupfs `memory.pressure`
  file node and a memcg-scoped `full` population are not yet wired.
- Block-layer I/O is sampled end to end: the `kdriver` host block wait provider
  bills the block-core bio submit→completion wait (every synchronous bio),
  `fs/block` `SeekableDisk` bills filesystem sync I/O, the `memspace`
  fault-admission retry bills file read-in/write, and `pagecache` folio waits
  bill read-in/writeout. Nested Io guards are idempotent.
- Memory stalls are sampled at the background reclaim pass and at the fault-path
  `memory.high` direct-reclaim throttle (`direct_reclaim`). The throttle is a
  minimal bounded batch, not Linux's full over-high handling: no sleep-delay
  loop, no per-cgroup target negotiation, no global-watermark direct reclaim.
- `pagecache::reclaim` uses a second-chance clock over registration-order /
  ascending-index traversal, not a true global LRU.
- `full` is reclassified at stall-population and non-idle-population transitions
  and at the 2s sample, not continuously.
- Trigger evaluation is window-gated at the 2s sample, an approximation of
  Linux's per-update growth check.
- `psi=0` disables installation; there is no runtime re-enable toggle beyond
  Kconfig and the boot parameter. Per-file trigger count is capped; a global
  trigger-count ceiling across all opens is not yet enforced.
## Byte-heap pressure reclaim (`heap_reclaim`)

`kpsi::heap_reclaim::check` runs from the `kpsid` worker after the page-watermark
`reclaim::check`. The page-watermark pass only fires when free *pages* are low;
the kernel byte allocator (`kalloc` `balloc`) can exhaust while pages remain
free, because VFS dentry/inode and pagecache folio/index metadata are byte-heap
objects. When `available_bytes < heap/4` the hook takes a Memory-stall guard and
drives, in sleepable context: the kvfs dcache shrinker
(`kvfs::shrinker::shrink_dcache`), a forced clean-folio reclaim
(`pagecache::reclaim::reclaim_force`, bypassing the second-chance reference
grace), and under severe pressure (`avail < heap/8`) a `kvfs::sync_filesystems()`
writeback so dirty folios become reclaimable. Each step is bounded per pass.

This reclaims *cache* metadata only; it cannot reclaim the resident working set
a running system_server pins through mappings and open files. See
`docs/android/xkernel-boot-gap.md` §62.1 for the boot-OOM investigation and the
remaining gap (pinned working-set metadata).
