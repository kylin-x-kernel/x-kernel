# procfs - Design

## Private commitment reporting

`/proc/meminfo` reports `Committed_AS` from `memspace::committed_pages()` in
KiB. It counts outstanding private anonymous/file COW commitments across MMs,
including inherited accounted mappings. It is independent of page residency,
`MemFree` and `RLIMIT_AS`; the default overcommit policy does not enforce it as
a global hard limit. Shared object quota/residency is not included in this
private commitment counter.

## CPU information

`src/basic_nodes/cpuinfo.rs` formats `/proc/cpuinfo`; `root.rs` only registers
the read-only SimpleFile. Each present logical CPU retains its original ID and
one blank-line-separated section. The legacy `cpu cores` field still means total
present logical CPUs, not physical cores per package; `architecture` is retained.
These compatibility fields and present-CPU enumeration are not a claim of full
Linux topology/hotplug compatibility (Linux normally enumerates online CPUs).

On x86_64, procfs reads `kcpu::cpu_info` snapshots, adding `vendor_id`, `cpu family`,
`model`, `stepping`, `model name`, and `flags`. A present CPU that has not completed
identification has unknown identity and an empty flags line, never another CPU's
snapshot. No CPUID instruction runs during file reads. Linux v6.12
[cpufeatures.h](https://github.com/torvalds/linux/blob/v6.12/arch/x86/include/asm/cpufeatures.h)
provides the names, including `pni` for SSE3. The table is a subset: absent names
do not prove hardware absence. CPU/OS support filtering belongs to kcpu, not
procfs. AVX/XSAVE-related flags require kcpu's enabled state contract as well
as the corresponding hardware bits; FXSAVE fallback CPUs omit them.

SimpleFile retains its generated-file partial-read behavior: each read regenerates
the text and slices it at the supplied offset. CPU snapshots are immutable after
bring-up, but opening during AP identification can observe changing output.

All architectures consume the same `kcpu::cpu_info(LogicalCpuId)` entry point:

- AArch64 prints Linux `Features`, `CPU implementer`, `CPU architecture`,
  `CPU variant`, `CPU part` and `CPU revision` fields from its register snapshot.
- RISC-V prints the selected ISA subset as a Linux `isa` string plus optional
  firmware `mvendorid`, `marchid` and `mimpid`. Base letters remain contiguous;
  multi-letter extensions have underscore separators. Unsupported vector state
  is omitted. Firmware identification may precede AP startup; absent snapshots
  have an empty ISA line and unknown IDs.
- LoongArch prints `CPU Family`, `Model Name`, `CPU Revision`, `ISA` and
  `Features`. CPUCFG has no marketing name, so `Model Name` identifies the raw
  PRID explicitly. Unknown implementers are not relabeled as Loongson.

Linux v6.12's per-architecture cpuinfo implementations define these field names.
Snapshots and usable-feature filtering belong to kcpu; procfs only selects
presentation names. Feature tables are conservative subsets, not complete Linux
cpuinfo implementations. In particular, arm64 Linux normally reports the common
HWCAP intersection, while these fields describe each CPU's snapshot. ELF
AT_HWCAP/AT_HWCAP2 remains independent and is not changed by this procfs adapter.

Regression tests in `ut-tests/cpuinfo.rs` check section identity, naming and
unsupported flags; `basic_nodes_root.rs` exercises short VFS reads and write
rejection. kcpu tests inject CPUID values to cover positive and negative feature
cases without depending on the test host's CPU model. Cross-architecture tests
check field presence, unknown identities, feature spelling uniqueness and
state-policy filtering; common kcpu tests cover sparse snapshot slots.


## `/proc/interrupts` view

`/proc/interrupts` is one read-only `SeqFileInode` installed directly in the
procfs root. Each traversal captures the online logical CPU set through
`kcpu_id_map::for_each_online_logical_cpu`; an empty online set returns
`ENODATA`. The header therefore names logical CPU identities, not the
interrupt-ready subset, and every row in that traversal uses the captured order.
Rewind drops the capture and samples the online set again. CPU storage is a
`KBox` sized to the configured CPU capacity; only the initialized online prefix
is exposed, so a concurrent offline transition cannot expose uninitialized
slots.

Rows come from `kirq::next_irq_line` plus `stats_snapshot`. Only `Countable`
Lines with an action or a nonzero historical count are shown. `Nmi` and
`NoFlow` are skipped in this first view; a retired/replaced handle is a weak row
disappearance and is skipped rather than treated as EOF. Snapshot allocation,
identity and lock errors (`NoMemory`, `CapacityChanged`, `Overflow`,
`InvalidContext`) are mapped to VFS errors and are never converted to EOF.
Formatting uses the real named-action list only as text: unnamed actions still
keep `has_actions()` true and therefore keep the row.

The text order is Virq, one right-aligned per-CPU count, controller family,
hardware IRQ, trigger, then optional action names. Counters are sampled per
traversal: timer and IPI Lines keep counting on other CPUs, so two traversals
are not byte-identical while the system is live. The record sink is fallible:
`FileTooLarge` and `NoMemory` from the `SeqFile` buffer are preserved.
`max_record_bytes` is `isize::MAX as usize`; a row larger than the initial 4 KiB
buffer grows dynamically and is not truncated.

`ut-tests/interrupts.rs` covers the header, named and unnamed rows, hidden
zero/no-action rows, NMI/NoFlow skips, retired-row continuation, historical
counts, partial/pread/readv/rewind (comparing snapshots with the live count
columns masked), a record over 4 KiB, `SEEK_END` rejection, read-only behaviour
and forced observation-error propagation.

## IRQ affinity view

`/proc/irq` is a non-cacheable `SimpleDir` formed by
`static(default_smp_affinity).chain(sparse RootSource)` and rooted in a
per-superblock `IrqNamespace`. The static default file is created lazily and
retained by the namespace; the sparse side walks `next_irq_line` and publishes only
current Lines whose KIRQ `has_action_history` is true. It has no fixed 4096-name
or 64 KiB name cap; names come from the same sparse Virq walk and are formatted
as canonical decimal. Enumeration is deliberately weak: insert/remove between
getdents calls can shift or repeat ordinal results. The root source does not
retain a Line handle.

`/proc/irq/default_smp_affinity` is a 0644 bitmap file over KIRQ's global
default. It is not tied to a Line, and its write path calls
`kirq::set_default_smp_affinity`; only future ordinary `IrqAffinity::Any`
registrations consume the new value. Existing requested/effective snapshots are
never migrated. The file exists even with no Line directories, and the static
prefix is sampled once by the chained sparse cursor; two sparse sides are
rejected as `InvalidData`.

`IrqNamespace` is owned by the root source and holds strong `LineRecord`s for
stable metadata. Each record owns the stable Line directory, six stable file
inodes, a strong `IrqLineHandle`, and a weak retirement observer/subscription.
Inodes never hold a strong record reference, so record -> inode -> record cycles
are absent. The first lookup while KIRQ still exposes the same current Line
creates the record; subsequent lookups reuse it. Candidate construction, inode
creation and subscription registration happen outside the namespace lock. The
commit itself is one namespace critical section: it re-queries KIRQ's
authoritative current Line, reuses an existing record for that exact Line, and
only inserts a candidate whose handle still equals the authoritative Line.
Otherwise it leaves the map untouched and the caller retries a bounded number of
times. A stale lookup never replaces or deletes a successor record. `is_same_line`
compares underlying Line identity, not wrapper allocation. Unadopted records and
subscriptions are destroyed only after the namespace guard is released.

The Line directory is a non-cacheable `SimpleDir` over a six-entry
`DirMapping`; file inodes are created once and installed as persistent mapping
entries. Names and modes are:

| File | Mode | Owner |
| --- | --- | --- |
| `smp_affinity` | 0644 ordinary / 0444 fixed+source-managed | requested bitmap |
| `smp_affinity_list` | 0644 ordinary / 0444 fixed+source-managed | requested CPU list |
| `effective_affinity` | 0444 | effective bitmap |
| `effective_affinity_list` | 0444 | effective CPU list |
| `affinity_hint` | 0444 | advisory hint bitmap |
| `spurious` | 0444 | count/unhandled/streak diagnostics |

Initial requested mode is selected once from KIRQ's static source capability:
ordinary immediate/deferred `Any` sources may start 0644; fixed, PerCpu/NMI/MSI,
no-flow and controllerless sources start 0444. Action restrictions, action
removal and later writes do not rewrite mode/uid/gid.

`spurious` is a 0444 diagnostic file with exactly three lines:

```text
count <u64>
unhandled <u64>
streak <u64>
```

`count` is the saturating sum of the line's lifetime per-CPU receive counters,
`unhandled` is the lifetime fully-unclaimed total, and `streak` is the current
consecutive-unclaimed count. This deliberately differs from Linux:

- Linux `irq_count` increments only while unhandled is nonzero; we expose the
  honest lifetime receive count under the same `count` field name;
- Linux `irqs_unhandled` has a 100 ms reset window; our `streak` resets only
  after a handled dispatch, and is a separate line;
- Linux's `last_unhandled` line is a `jiffies`-derived uptime oddity; it is not
  implemented and adds no clock state.

There is no `affinity_status` file.

All six files use `SeqFileInode` with one scalar record and lazy open. Open
checks the retained identity but does not read affinity. A missing requested or
effective observation fails the first read with `ENODATA`; `affinity_hint`
instead renders an unset/empty hint as the canonical zero bitmap line. No
status text is fabricated. The runtime `CpuTextDomain` is captured once at
`LineRecord` creation and is shared by all six stable files; parser and
formatter live in
`kcpu_id_map::text`, not procfs. The current domain is present-only:
`possible == present` and no hotplug/possible expansion is claimed. A requested
file accepts a complete bounded
command through the existing kvfs command transport. Write offset is ignored,
commands over the 128-byte procfs budget return `FileTooLarge`, empty commands
reach the parser and then KIRQ's checked setter (`EINVAL` for a settable line),
and `set_user_affinity` is the only mutation path. The policy precheck maps
unsupported/fixed/owner-restricted writes to `EPERM`; read-side
unsupported/fixed observations remain `EOPNOTSUPP`. Effective files are
read-only. `SEEK_END` is rejected because reported size is zero.

Retirement moves the KIRQ subscription list under the Line lock and invokes the
namespace observer only after KIRQ locks are released. The observer removes the
record only when its handle is still the exact Line recorded for that Virq.
Already-open old directories/files keep their stable inodes and old handle;
fresh lookup of the retired Virq fails. A successor gets a new record and new
inode because the old record's inode is never reused.

`LineDirOps::validate_open` and child lookup use `IrqLineHandle::affinity_snapshot`
through `ensure_live`; unsupported/owner-fixed live Lines remain readable, while
retired A returns `ENOENT`. The requested/effective iterators also read
`affinity_snapshot` directly and do not require settable capability.

Tests in `ut-tests/irq_nodes.rs` cover sparse root enumeration and short
cookies, insert/remove visibility, stable inode reuse, actionless Line
hiding, maximum Virq, retirement/record removal, old dentry/file isolation,
successor inode replacement, lazy requested files, effective `ENODATA`, DAC,
protected/deferred/hardware/owner-fixed writes, policy recheck after action
replacement, chmod/chown persistence across full-path reopen and superblock
isolation, successor mode reset, source-class initial modes, an end-to-end
synthetic MSI `free_msi_if_unused()` path whose observer sees the namespace
record removed, and direct `ut-tests/irq_namespace.rs` strong-record-count/
observer-delay tests. Those namespace tests also order pre-built same-Line and
stale-A candidates deterministically; they do not run two threads, so real
concurrent stress remains an integration concern. Generic generation, copy
fault, readv, poll and concurrent replacement tests live in kvfs.

## Fallible superblock preparation

Procfs constructors return VfsResult and use SimpleFs's KERNEL allocation for
mount-private ownership before building root nodes. They require sleepable task
context with IRQs/preemption enabled, outside non-sleepable RCU and without locks
needed by reclaim, I/O or filesystem callbacks.

`/proc/tracing/capture_stats` is a read-only per-open text snapshot of ktracing's
retained, overwritten, oversized and uninitialized record counters. Reopening
refreshes it without initializing tracing. Formatting takes place outside the
capture spinlock; the trace snapshot ABI and header remain unchanged.

## Fallible directory iterators

Task, namespace, TEE and tracing directory child_names implementations return
KBox iterators with default KERNEL policy and propagate allocation failure.
Thread/process/tracing helpers return owned snapshots; fd-table read guards
end at the snapshot statement. Static-name and empty iterators retain no locks.
All allocations obey SimpleDirOps' sleepable-task and reclaim-safe-lock contract.

Kernel unit tests live in `ut-tests/` and are mounted from their original
source modules with `unittest::path_mod_test!` under `cfg(unittest)`.

`/proc/devices` combines hardware topology records with snapshots of named
KVFS cdev registrations. Virtual tty name/major values come from successful
registrations, not hardcoded entries. Failed or removed cdevs are absent from
subsequent snapshots; the existing no-devices fallback is retained when both
sources are empty. Existing topology rows retain core DeviceRecord IDs; named
cdevs use a separate `Registered character devices (major:minor)` section with
explicit major:minor values. These identifier namespaces are not mixed in one
column. This is a snapshot view, not a held device lifetime.

## Purpose and Background

`procfs` is a `no_std` virtual filesystem exposing process information, kernel
statistics, and selected control files through `kvfs`. It formats subsystem-owned
state; it does not own process lifecycle, address-space replacement, mapping
policy, or hardware activation. `src/lib.rs` registers the device-less `proc`
filesystem and constructs a `SimpleFs` superblock with magic `0x9fa0`.

## Scope and Architecture

Paths in this table are relative to `fs/filesystems/procfs/`.

| Source | Responsibility |
| --- | --- |
| `src/lib.rs`, `src/root.rs` | Registration, superblock construction, composition of static (`/proc` and `/proc/sys`) and dynamic entries |
| `src/name.rs` | Strict canonical-decimal parsing of numeric proc entry names (Linux `name_to_int()`) |
| `src/task_nodes/root.rs` | PID/TID directories, task metadata, maps, FD magic links, fdinfo rendering (including inotify watches), namespaces, process controls |
| `src/task_nodes/mounts.rs` | Mount-tree traversal and mounts/mountinfo/mountstats formatting |
| `src/task_nodes/diag.rs` | Per-task `wchan`, `stack`, `syscall` diagnostics over `ktask::diag` and the compact symbol table |
| `src/task_nodes/tee.rs` | Feature-gated TA metadata through `tee_task_iface` |
| `src/basic_nodes/root.rs` | Boot command line, core root entries, filesystem information, `/proc/sys/kernel` settings and `/proc/sys/fs` (`inotify`, `quota`) controls |
| `src/basic_nodes/cpuinfo.rs` | Per-CPU text formatting and Linux feature-name table over kcpu snapshots |
| `src/net_nodes/root.rs` | Feature-gated `/proc/net` and `/proc/sys/net` entries backed by `knet` and `kns` |
| `src/boot_id.rs` | Per-boot random UUID behind `/proc/sys/kernel/random/boot_id`, drawn once from the entropy pool |
| `src/mem_nodes/root.rs` | Allocator-derived memory statistics |
| `src/device_nodes/root.rs` | Device, bus, driver, and topology views through `kdevice` |
| `src/trace_nodes/root.rs` | Trace records, event metadata and enable controls through `ktracing` |
| `src/sysrq_nodes/root.rs` | Optional task-backtrace trigger |
| `src/irq_nodes/{root,dir,namespace,file,error}.rs` | Stable per-superblock `/proc/irq/<virq>/` namespace, KIRQ error mapping and checked write entrance |
| `src/irq_nodes/interrupts.rs` | `/proc/interrupts` online-CPU columns, KIRQ snapshot rows and owned text formatting |
| `src/cpu_text_error.rs` | procfs errno adaptation shared by task/status and IRQ; does not depend on either consumer module |

Numeric entry names (`<pid>`, `<tid>`, `fd`, and `fdinfo`) are parsed by
`src/name.rs`, a port of Linux's `name_to_int()`. Only canonical decimal text is
accepted: signs, whitespace, `0x`, multi-digit leading zeroes, and values above
the `(u32::MAX - 9) / 10` guard do not resolve, so a path `ls` would not list
cannot be opened through a lax spelling.

`src/root.rs` also gates lock statistics, scheduler statistics, and VM diagnostics
on Cargo features. `kvfs` owns dentries, inodes, permissions, open-file state,
buffering, and offsets. `kprocess` owns process resources and live-MM capture;
`memspace` owns VMA metadata and MM-user teardown rules. `kfd_objects` owns
inotify instances and the per-euid instance/watch ledger behind the
`/proc/sys/fs/inotify/` limits, and supplies the watch snapshots rendered in
fdinfo. Procfs consumes these interfaces without introducing a separate MM or
file-object lifecycle.

Static directory mappings retain the inodes of their declared entries,
including the inotify sysctl nodes with custom permission operations. Repeated
lookups reuse those objects even when the dentry cache is disabled, preserving
file watches and content-event routing. Dynamic task and descriptor entries
continue to be materialized by their lookup callbacks.

`sys/kernel/pty/max` and `sys/kernel/pty/nr` expose decimal values followed by
a newline through read-only `SimpleFile` closures with mode `0444`. The `ktty`
provider owns both the fixed limit and reservation accounting. `nr` includes
unpublished reservations and pairs retained by surviving slave opens; it is not
a count of visible pts entries. Each read samples the provider without retaining
a PTY resource. Unlike Linux's writable `pty/max`, this interface reports a fixed
limit of 16 pairs and does not support runtime resizing.

### fdinfo and inotify controls

`/proc/<pid>/fdinfo/<fd>` and `/proc/<pid>/task/<tid>/fdinfo/<fd>` render the
generic `pos`, `flags`, `mnt_id` and `ino` lines in Linux's order. The read
closure revalidates the descriptor before formatting it and reports a
descriptor that disappeared after lookup as `ENOENT`, matching Linux's
read-time `files_lookup_fd_locked()`. It then runs
`kprocess::ptrace::check_read_fs_creds_access` for a user caller and fails with
`EACCES` when the `PTRACE_MODE_READ_FSCREDS`-style check denies access. An
inotify file appends one `inotify wd:... ino:... sdev:... mask:...
ignored_mask:...` line per live watch, using the instance's watch snapshot.

A pidfd appends Linux's `Pid:` line for glibc/systemd pidfd-to-pid resolution.
The value is the `pid_nr_ns` view: the process's number in the reading task's
active PID namespace, and `0` when it has no projection there. This is the
`fdinfo` reader's view; the procfs instance itself captures the mounting task's
active PID namespace as `observer_ns`, and `/proc/<pid>` directory names,
lookup, `/proc/self`, `status`, and `stat` use that PID namespace instead. A
kernel-task reader has no active namespace and falls back to the internal
number instead of panicking. A pidfd reports `-1` only once its process has been
reaped: Linux computes the number while the pid still has a task attached
(`pid_has_task`), which includes an exited child that has not been waited for,
so a waitable zombie keeps naming its pid and only the reaped state reads as
unidentifiable.

`/proc/sys/kernel/{hostname,domainname}` are `0644` nodes backed by the
caller's UTS namespace, so `uname(2)` and the sysctl always agree. Reads report
the namespace bytes verbatim plus one newline — the UTS owner accepts non-UTF-8
names and `uname(2)` returns them unchanged, so no decoding happens here.
Writes follow Linux `proc_dostring` under the default strict mode: they start
at the file position, stop at the first NUL or newline, truncate the stored
value there, and accept a write that begins past the current value as a
successful no-op. Both directions require a caller with a UTS namespace, so a
kernel task gets `ENOENT`; writing requires global root euid
(`has_root_euid()`, Linux `test_perm()`), not a namespace capability.

`/proc/sys/fs/inotify/{max_queued_events,max_user_instances,max_user_watches}`
are `0644` nodes with a per-inode permission hook that authorizes an open for
write on the opener's euid, matching Linux's `proc_sys_permission` rather than
generic DAC's fsuid. Reads sample the `kfd_objects` ledger. Writes pass the
writing task's current credential to the provider, which parses Linux's base-0
number format (`0..=i32::MAX`), rechecks `euid == 0` on every write, and mutates
the live limit only after validation succeeds.

### Task wait-point and kernel-stack diagnostics

`/proc/<pid>/{wchan,stack,syscall}` and the per-thread
`/proc/<pid>/task/<tid>/{wchan,stack,syscall}` are the standard procfs entries
debuggerd reads when it dumps a native backtrace (`debuggerd -b <pid>`). They
live in `src/task_nodes/diag.rs` and are materialized by the same `ThreadDir`
lookup as the other task files, so the process-leader and per-thread paths
share one implementation.

- `wchan` reports the kernel symbol a blocked task waits in, with no trailing
  newline, and `0` when the task is not blocked or no wait point resolves
  (Linux `proc_pid_wchan`). It is world-readable (`0444`) and sampled per read.
  The wait point comes from `ktask::diag::wchan`, which unwinds the target's
  saved context-switch frame and skips the scheduler machinery
  (`context_switch`, `switch_to`, `blocked_resched`, `park_task`, …) so the
  reported name is the wait site (futex, epoll, completion), not the switch.
- `stack` renders the symbolized kernel stack, one
  `[<addr>] symbol+0xoff/0xsize` line per frame (Linux `proc_pid_stack`). It is
  an open-time snapshot (`SimpleFile::new_snapshot_with_owner`), owner-read
  (`0400`), and gated by `PTRACE_MODE_ATTACH_REALCREDS`
  (`check_attach_real_creds_access`). Frames come from
  `ktask::diag::kernel_backtrace`; a task running on another CPU has no stable
  stack to walk and reports an empty file, as Linux does.
- `syscall` renders `nr arg0..arg5 sp pc` (hex arguments) for a task stopped in
  a syscall, `running` for a task in user mode, and `-1 0x0 0x0` for a blocked
  task with no recorded entry (Linux `proc_pid_syscall`). It is an open-time
  snapshot, owner-read, gated by `PTRACE_MODE_READ_FSCREDS`. The entry site is
  recorded by the syscall layer (`ksyscall`) into `ktask::syscall_site` at
  dispatch entry and cleared on return.

Symbol names come from the compact embedded symbol table
(`backtrace::lookup_symbol`, `KFEAT_SYMTAB`). Without it the files degrade
gracefully rather than failing: `wchan` reports `0` and `stack` prints raw
addresses. The wait-point and saved-stack queries refuse a task that is still
`on_cpu` mid-switch, so they never walk a stack another CPU is mutating.

## Calling Constraints and Execution Context

Task `status` renders UID/GID columns from one immutable objective credential
snapshot of the selected thread (`Thread::real_cred`), in real, effective,
saved-set, and filesystem order. The process leader and per-thread paths share
this iterator; neither substitutes the reader's credentials. Cloning the
credential `Arc` releases its read lock before formatting. The existing
`SeqFile` buffer generates one status record on first read, then serves its
remaining bytes across short reads. A zero-offset read regenerates the record;
opening alone does not capture credentials. No procfs credential cache is added,
and unrelated fields are not a globally atomic task snapshot. Stored credential IDs are in initial-user-namespace coordinates; the `status`
formatter projects `Uid:`/`Gid:` through `Kuid::to_inside`/`Kgid::to_inside`
into the reader's user namespace and renders unmapped IDs as 65534.

`status` uses the shared `kcpu_id_map::text` formatter for
`Cpus_allowed`/`Cpus_allowed_list`, with a domain sampled once per status record;
the former private formatter is removed. CPU text errors are mapped through the
procfs `cpu_text_error` adapter, never through IRQ's private error module. It
emits a Linux-compatible subset in
Linux field order. `SigPnd`,
`ShdPnd`, and `SigBlk` come from one `ThreadSignalManager::masks()` snapshot, so
they describe one `SigLock` critical section; `SigIgn`/`SigCgt` need the separate
handler lock and may reflect a different instant. `VmSize` is the sum of VMA
lengths, not the fixed address-space window span; it is omitted when the task
has no live MM, while the positional `stat` field remains numeric `0`.
`Threads` uses the unreleased membership count, so an exited-but-unreaped group
leader still counts. `Cpus_allowed` and `Cpus_allowed_list` use the runtime CPU
count for the top-chunk width and list bounds; `Mems_allowed` and
`Mems_allowed_list` are the documented single-node constants.

`Name` escapes only line feed and backslash (`\n` and `\\`) so one task name
cannot inject an extra status line; other bytes pass through. Raw `stat.comm`
does not escape, matching Linux's `proc_task_name(..., false)` and allowing
parsers to split on the final `)`.

Regression fixtures publish inactive targets with distinct credentials, restore
reader credentials with a scope guard, and abort their owned publications on
drop. Tests cover root/non-root columns, all four ID roles, sibling isolation,
reader changes, both VFS status paths with short reads, and retained/reclaimed
target lifetime. A current-thread credential change between partial reads checks
record consistency, independent opens, and refresh after rewind. The fixture
restores credentials and does not activate additional workload threads.

Normal lookup, open, read, write, and release paths require task context with
allocation and subsystem initialization available. They can take sleeping locks
and are not interrupt-context or pre-scheduler early-boot interfaces. Filesystem
registration runs through the init hook after the registry is available.
`self` and cgroup-relative rendering require a current process thread; explicit
PID views use the selected task. CPU and device reporting depends on initialized
provider state; RISC-V `instret` uses the architecture counter accessor.

Separate opens have separate sequential iterators. Reads of one open sequential
file serialize through the `kvfs` private-state mutex. Recursive entry while
holding that mutex or the captured MM mutex is unsupported. Releasing a maps
iterator must be sleepable and outside spinlocks and the MM mutex because the
last MM-user release may tear down mappings.

## Task-directory Link Counts

`task_nodes::root::ProcessTaskDir` retains a weak reference to its selected
Process. Each getattr returns two base links plus the process-owned unreleased
member count (`kprocess::procfs::thread_group_member_count`). An exited leader
remains a member until wait/autoreap releases the identity, although TID lookup
and scheduler queries already exclude it. Thus an opened single-thread child's
directory reports 3 during its zombie-before-wait window and 2 after reap, even
if a strong Process observer remains. Inherited fds never switch to the caller.
Failed Weak upgrade also returns 2. No directory-layer exit-state adjustment,
extra counter or ownership of the target is introduced.

An exited leader remains a member until wait/autoreap releases the identity, or
until a non-leader `exec` takeover successfully moves the group identity onto
the survivor. That transition drops the retained leader slot in kprocess, so
the count stays one without any procfs compensation or count-only leader alias.
A failed takeover leaves the original leader slot authoritative. See kprocess
design.md for the identity-transition boundary.

The query scans stored slots under membership/slot spinlocks, with no allocation.
Publication can interleave; this is not an atomic group snapshot. Each getattr
incurs O(stored slots) work; no performance improvement is claimed. The distinct
scheduler facade intentionally counts published tasks and is unsuitable here.

The callback runs after the node metadata-copy lock is released. Dynamic nlink
changes only the returned getattr copy; cached metadata and directory enumeration
retain their existing inode/type semantics. The live fixture explicitly checks
its own TID is published (unittest_support uses start_user_task). A separate
single-owner identity exercises Weak failure. kprocess exit/reap definitions
check unreleased-member lifetime, including leader-before-sibling exit. kvfs
tests compare same-source metadata fields and document the existing block_size
normalization difference between getattr and metadata(). Definitions are not
execution evidence and await this head's CI/local regression.

The userspace ABI validation requirements remain synchronized counts 3 / 6 / 3,
inherited parent fd 6 versus child self 3, plus a pre-opened single-thread child's
fd reporting 3 after exit but before wait and 2 after wait. No sleep-based zombie
race is acceptable: use an explicit wait-without-consume observation or other
deterministic readiness signal before checking, then reap and check again.

## Maps Capture and Iteration

MM and heap capture is implemented by `MapsIter` in `src/task_nodes/root.rs`
and the following repository-relative provider paths:

- `process/kprocess/src/process_runtime/runtime_state.rs`:
  `ProcessRuntimeState::address_space` captures an active `MmUserHandle` and the
  corresponding heap `Arc<AtomicUsize>` under one process-binding lock.
- `process/kprocess/src/process/runtime_access.rs`: `Process::address_space`
  returns `LiveAddressSpace`; its `heap_top()` performs an Acquire load without
  reacquiring the binding lock.
- `fs/kvfs/src/seq_file.rs`: `SeqFileInode` creates the iterator at open time and
  manages subsequent buffered reads and rewinds.

1. Opening maps upgrades the weak task reference and calls `MapsIter::new`.
   Capture fails with `NoSuchProcess` if the task is reclaimed or its live MM
   is no longer available. The iterator stores only the capability, copied
   entries, and a cursor; it has no separately acquired heap handle.
2. `rewind` clears the entries and cursor, locks the captured MM, and copies its
   VMAs into `MapsEntry` values. Heap classification calls
   `self.aspace.heap_top()` while that MM mutex is held. File metadata is copied
   from VMA backends; stack and signal-trampoline labels use layout constants.
3. `next` clones a copied entry and `show` formats it after the MM lock is gone.
   Zero-offset reads and discontinuous offsets cause the seq-file adapter to
   rebuild the view; `start` also rewinds. Sequential continuation consumes the
   collected entries rather than refreshing every line.

## Concurrency Model

The binding lock establishes the identity of the MM/heap pair, then is released
before VMA iteration. The MM mutex protects the VMA walk; heap reads use Acquire
loads paired with the provider's Release stores. Procfs does not look up the
process's current heap while holding the captured MM mutex.

This is a retained identity with live contents, not an immutable image snapshot.
Same-image heap and mapping changes can appear on later collections. An atomic
heap load is not a transaction over all process metadata or even a promise of
one heap value across every copied row. A future binding replacement cannot
retarget an already captured capability to another MM or heap handle.

Other nodes have different observation boundaries: most task callbacks upgrade
weak references when invoked; mount iteration retains a root `Path` and walks
children incrementally; FD links resolve the numbered descriptor anew using a
resource snapshot. Dynamic task directories disable dentry caching. These
mechanisms do not make all procfs reads transactional.

## Decisions and Limitations

Keeping the active MM user and matching heap inside one capability prevents
cross-image heap labeling without adding another aggregate ownership object.
The existing per-process fork/`CLONE_VM` heap policy is unchanged. This contract
preserves a retained view independently of the process binding. Procfs implements
neither exec nor an MM-replacement operation. It does not claim Linux-exact
open-file or post-exit lifetime semantics.

Maps retains an O(VMA-count) copied list and clones path strings while holding
the MM mutex. Addresses use a minimum width of 12 hex digits and device numbers
are rendered as `00:00`. Status is a subset rather than Linux's full field set.
MM has no resident-page accounting, so `VmRSS` is omitted and `stat.rss` is a
positional `0` placeholder, not a measurement. `Mems_allowed*` are fixed
single-node values, not a rendering of Linux's `MAX_NUMNODES`-wide mask. Status
samples each subsystem in sequence and does not promise a global atomic
snapshot. Namespace inode numbers come from each owning subsystem's allocator
(PID, user, mount, net, IPC, UTS and cgroup); they are not globally coordinated,
so numbers from different subsystems can collide. Mount reporting
uses synthetic device identities and is not a globally frozen namespace
snapshot. `printk` keeps its historical
single-value contract: it reads the console default level as a number in
X-Kernel's order (`0=off … 5=trace`) and a privileged write of a level name or
number changes that level, leaving the module filter untouched — a target with a
surviving override therefore keeps printing, and full silence comes from writing
`off`/`0` to `sys/kernel/log_filter`, which drops every rule. The filter spec
lives in `sys/kernel/log_filter` (format described in security.md); the value domain
is X-Kernel-private and *not* Linux's inverted `console_loglevel`.

`/proc/<pid>/ns/<type>` inode numbers come from per-subsystem ID allocators
(the `kcred` namespace allocator for mnt/net/ipc/uts/cgroup and user, and the
`kidentity` PID-namespace counter for pid). These counters are independent, so a collision across
subsystems is possible; Linux avoids it with one global nsfs inode space.
A shared namespace-inode registry is a prerequisite for nsfs-style magic
symlinks and bind-mount identity.

Namespace files for `ns/net` pin their namespace object at lookup, the way
nsfs does: the dentry refers to the namespace, not to the task, so a bind mount
of `/proc/<pid>/ns/<type>` still opens and can be handed to `setns(2)` after
the task that created it exited. Container runtimes rely on that ordering — a
setup thread bind-mounts the sandbox namespaces and the container init joins
them from the bind mount later.

## Drop and Resource Release

Task dentries and ordinary task-file closures generally hold weak task/process
references, so retaining them does not itself keep a task alive. An opened maps
iterator instead owns an active MM-user capability and its paired heap handle:
process exit cannot perform last-user mapping teardown while that capability
survives. This does not prevent normal mapping changes in the retained MM.

Dropping the open-file state drops the iterator, copied entries, and capability.
The provider applies existing last-user cleanup rules without holding the
process-binding lock. Mount iterators release their retained `Path` and mount
references through ordinary ownership cleanup. Procfs adds no custom teardown
state machine.

## Quota and build introspection

`/proc/sys/fs/quota/allocated_dquots` derives its value from resident records in
the registered superblocks' canonical quota caches, without a second counter.
`/proc/config.gz` exposes the resolved build configuration generated by xconfig
as a deterministic gzip stream. Mount reports append each filesystem's
show_options output and expose the source block-device identity where present.
