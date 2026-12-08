# kpsi — Integration / Wiring Status

Build wiring and the stall/reclaim hooks are **wired**. This file records what
is connected, the contracts the connected pieces rely on, and what is still
outside this crate's ownership.

## 1. Build wiring (done)

- Root `Cargo.toml`: `kpsi = { path = "mm/kpsi" }` in `[workspace.dependencies]`,
  `"mm/kpsi"` in `members`.
- `mm/Kconfig`: `source "mm/kpsi/Kconfig"` (defines `KFEAT_PSI`).
- `api/kfeat/Cargo.toml`: feature `psi = ["dep:kpsi", "procfs/psi"]`, optional
  `kpsi` dependency, `"kpsi"` in `cargo-shear ignored`.
- `fs/filesystems/procfs/Cargo.toml`: `kpsi = { workspace = true, optional = true }`.
- `.config` sets `KFEAT_PSI=y`.

`KFEAT_PSI` → xconfig lowercase feature `psi` → `kfeat/psi` → links `kpsi` and
enables `procfs/psi`, which registers `/proc/pressure/{memory,cpu,io}`.

**No `ktask` feature is needed.** `ktask` cannot depend on `kpsi`
(`kpsi -> ksync -> ktask` would be a cycle), so the dependency is reversed:
`ktask` owns an always-compiled, sink-gated sampler and `kpsi` registers into it.
This mirrors `ktask::tracing_hooks` / `ktracing`. With `KFEAT_PSI=n` no sink is
registered and every sampler entry point costs one `Acquire` load.

## 2. Stall sampling hooks (done)

`kpsi::hooks::install()` registers `forward_stall` as `ktask`'s stall sink.
`ktask::psi` owns the per-task marks, the population counters and the exact
`some`/`full` interval math, and pushes deltas through the sink.

| Resource | Producer | Site |
|---|---|---|
| CPU `some` | `ktask::psi::note_task_state` | `TaskInner::set_state` / `transition_state`: `Ready` arms a runnable-wait timestamp, `Running` bills it |
| I/O `some`/`full` | `pagecache` folio waits | `Folio::wait_for_bit` takes `ktask::stall_guard(Io)` after the fast path fails, spanning all retries |
| I/O `some`/`full` | `fs/block` sync device I/O | `SeekableDisk::read` / `write` / `flush` take `ktask::stall_guard(Io)` around the submit→completion wait |
| I/O `some`/`full` | block-core bio completion wait | `kdriver::block_completion::HostBlockWaiter::wait_completion` takes `ktask::stall_guard(Io)` around `CompletionWait::wait`; the single host chokepoint every synchronous bio passes through (`BlockDevice::submit_bio_wait` → `BioWait::wait` → here) |
| I/O `some`/`full` | `memspace` fault admission | `MmUserHandle::resolve_page_fault` takes `ktask::stall_guard(Io)` around the retry `wait_for_fault` (file read-in/write) |
| Memory `some`/`full` | background reclaim | `kpsi::provider::MmReclaim::reclaim` takes `ktask::stall_guard(Memory)` around `pagecache::reclaim` |
| Memory `some`/`full` | fault-path direct reclaim | `kpsi::direct_reclaim::throttle` takes `ktask::stall_guard(Memory)` around a bounded `pagecache::reclaim` when the faulting task's memcg is over `memory.high`; installed into `memspace::direct_reclaim` |

Classification: folio `Locked` is held across read-in and `Writeback` across
writeout, so both are block-I/O stalls. System-level CPU `full` is not reported
(always 0), matching Linux.

Contracts the sampler relies on:

- The sink is called with IRQs masked, possibly under the sampler's spinlock.
  It must be lock-free, non-blocking and allocation-free. `forward_stall` only
  maps enums and calls `account::record_stall` (a relaxed atomic add).
- Lock order: run-queue scheduler lock → sampler `POPULATION` (a leaf).
- `stall_guard` is task-context only and RAII; `Exited` clears any leaked mark.

## 3. Periodic averaging tick (done)

`hooks::install` spawns one kernel task, `kpsid`, which every
`SAMPLE_PERIOD_NS` (2s) runs, in order:

1. `ktask::sample_stalls()` — bills the sampler's armed intervals so a stall
   still in progress contributes to this window.
2. `account::update(account::now_ns())` — folds averages, evaluates triggers.
3. `reclaim::check(&MmReclaim)` — the kswapd-like pass.

The two clocks are deliberately separate: the sampler timestamps with
`khal::time::monotonic_time_nanos()` and reads it itself, while `account` uses
its own `now_ns()` for trigger windows. No delta is ever taken across the two.

Registration is idempotent (`klazy::Once` for the worker, `Once` for the sink),
so a second procfs instance does not respawn anything.

## 4. Reclaim provider (done)

`kpsi::provider::MmReclaim` implements `ReclaimProvider`:

- `ram_pages` / `free_pages`: `kalloc::global_allocator().total_pages()` /
  `available_pages()`, both gated on `kalloc::is_page_allocator_ready()` so an
  uninitialized allocator reports an empty machine and `check` is a no-op.
- `reclaim`: `pagecache::reclaim::reclaim(target_pages)`.

`pagecache::reclaim` is the new public shrink API:

- `enable()` starts registering mappings; `reclaim(target_pages) -> u64` walks
  them and detaches clean folios.
- `MappingPages::state` became `Arc<Mutex<MappingPagesState>>` so the registry
  can hold a `Weak` to an index that is an embedded field of the VFS address
  space. Every `self.state.lock()` caller is unchanged; only
  `writeback.rs`'s `core::ptr::eq` site needs an explicit `&*` (the generic
  `ptr::eq` cannot infer through the `Arc`).
- Only a folio that is resident, unlocked, clean and not under writeback is
  detached, re-validated under the index lock after its content lock is taken —
  the same protocol as `invalidate_pages_range`. Reclaim never waits for a folio
  another task owns.
- Registration happens only after `enable()`, so a kernel without PSI never
  grows the registry; the pass prunes dead `Weak`s.

The former nominal stall proxy in `reclaim::check` is **removed**. Stall time is
now measured by the hooks above; `check` only keeps the `scanned`/`short`
counters.

## 5. procfs adapter (done)

`fs/filesystems/procfs/src/pressure_nodes/` registers the three files under the
`psi` feature and calls `kpsi::hooks::install()` from `add_root_entries`:

- `read` → `kpsi::account::format(resource)`
- `write` → `kpsi::trigger::parse_trigger_command` + `create`, appended to a
  per-open list bounded by `kpsi::trigger::TRIGGERS_PER_FILE_MAX`
- `poll` → `IN | OUT`, plus `PRI | ERR` when any per-open `Trigger::take_event()`
- `register_poll` → `kpsi::account::register_poll(resource, ctx)`

## 6. Still outside this crate (for the parent to route)

1. **Block-layer I/O waits — done.** The block-core bio submit→completion wait is
   sampled at the host wait provider, `kdriver::block_completion::HostBlockWaiter::
   wait_completion` (the single chokepoint every synchronous bio passes through:
   `BlockDevice::submit_bio_wait` → `BioWait::wait` → `wait_completion`). This
   covers non-page-cache, non-`SeekableDisk` bios, including virtio-blk. The guard
   lives in the X-Kernel host adapter (`kdriver`), not the OS-neutral `block`
   contract crate, because `drivers/contracts/block` must not depend on `ktask`
   (driver-subsystem boundary). `fs/block` `SeekableDisk` and `pagecache` folio
   waits remain sampled; nested Io guards are idempotent.
2. **Direct reclaim and memcg throttling — minimal version present.** A fault-path
   `memory.high` direct-reclaim throttle now exists: `memspace::direct_reclaim`
   owns a once-published provider hook called at the entry of `resolve_page_fault`
   (sleepable, outside MM serialization); `kpsi::direct_reclaim::install` registers
   `throttle`, which reclaims a bounded batch under `stall_guard(Memory)` when the
   faulting task's memcg is over `memory.high`. The dependency is reversed
   (`kpsi -> memspace`), so core MM does not depend on `kpsi`. The same span is now
   also attributed to the faulting task's memcg and ancestors (`kpsi::memcg`).
   Still absent: Linux-style sleep-delay throttling, per-cgroup reclaim-target
   negotiation, and global-watermark direct reclaim (the background pass covers
   global watermarks). `memacct` charge still returns `NoMemory` on `max` and never
   blocks; the throttle is a pre-fault reclaim, not a charge-path block.
3. **Global LRU — second-chance approximation present.** `pagecache` folios carry
   a `REFERENCED` bit set on access (`with_folio`, `with_initialized_folio`,
   `with_write_folio`, `with_resident_folio`); `reclaim` clears it and skips a
   marked folio for one pass (clock / second chance). This is the minimal LRU
   approximation: one relaxed atomic OR per access, no intrusive list, no hot-path
   lock. A **true** LRU (exact order, O(1) move-to-front) still needs an intrusive
   per-folio link plus a global LRU lock and changes to every folio lifecycle path
   (read, write, fault-in, invalidate, truncate, writeback, drop); that is a
   separate, larger change and is deliberately not done here.
4. **Per-cgroup PSI — data plane present; cgroupfs file wiring outstanding.**
   `kpsi::memcg` owns per-memcg `some` totals + averaging + triggers, attributed
   from the direct-reclaim throttle to the node and its ancestors. `full` is
   reported zero (a memcg-scoped `full` needs per-cgroup populations in `ktask`,
   not yet present). **The cgroup-v2 `memory.pressure` file node is not wired** —
   `fs/filesystems/cgroup2fs` is outside this crate's ownership. Turnkey wiring:
   - Add a `psi` feature to `cgroup2fs` (`psi = ["dep:kpsi"]`, optional `kpsi`
     dep) and a `kfeat` edge so `KFEAT_PSI` enables it (e.g. extend the existing
     `psi` feature: `psi = ["dep:kpsi", "procfs/psi", "cgroup2fs/psi"]`).
   - In the memory controller's file list, add `memory.pressure` (mode 0o644).
     On open, store `kpsi::memcg::get_or_create(memcg_id)` (an
     `Arc<kpsi::memcg::MemcgPressure>`) in the file's private data; `None`
     (root/NONE identity) → an empty/zero node.
     - `read` → `pressure.format()`.
     - `write` → `kpsi::trigger::parse_trigger_command`, then
       `pressure.create_trigger(kind, threshold_us, window_us)`, appending to a
       per-open `Vec` bounded by `kpsi::trigger::TRIGGERS_PER_FILE_MAX` (reject
       beyond the cap, as procfs does).
     - `poll` → `IN | OUT`, plus `PRI | ERR` when any per-open trigger
       `take_event()`; `register_poll` → `pressure.register_poll(ctx)`.
   - No `memacct` change is needed; the state is keyed by `MemcgId` in `kpsi`.
5. **`psi=` boot parameter — done.** `kpsi::hooks::install` reads `khal::cmdline()`
   and skips installation on `psi=0` (Linux's `psi=` toggle). **Per-file trigger
   cap — done.** `kpsi::trigger::TRIGGERS_PER_FILE_MAX` (8) bounds triggers per
   open; the procfs pressure node enforces it (and the cgroupfs node must too, per
   item 4). Remaining hardening: a global trigger-count ceiling across all opens.

## 7. Validation

```bash
cp platforms/kplat-aarch64/qemu_defconfig .config
# set KFEAT_PSI=y
make defconfig
make build
make clippy
make dylint
make unittest UNITTEST_CRATE=kpsi,ktask,pagecache
make run            # guest: cat /proc/pressure/memory; write a trigger; poll
```

Targeted type/lint self-check used during this change (not a substitute for the
gates above; a bare `cargo check -p kpsi` fails without the Kconfig-generated
feature selection):

```bash
cargo clippy --no-deps -p kpsi -p memspace -p memacct -p pagecache -p ktask -p procfs \
  -p block -p kclass -p entropy -p console-driver -p kio -p kalloc -p page_table \
  -p kipi -p ktimer-core \
  --target aarch64-unknown-none-softfloat \
  --features kalloc/slab,page_table/smp,page_table/copy-from,ktask/smp,ktask/ipi,\
kipi/reschedule,kipi/timer-reprogram,ktimer-core/smp,memspace/smp,procfs/psi,kclass/block,\
kclass/char,kclass/hwrng,kclass/display,kclass/input,kclass/net,kclass/vsock,\
entropy/entropy_jitter,entropy/entropy_arch_cpu,console-driver/pl011,kio/alloc
```

Guest regression still to add: read format, trigger write + epoll wakeup, and
stall accumulation under real memory/I/O pressure (now that hooks exist, totals
should move without any proxy).