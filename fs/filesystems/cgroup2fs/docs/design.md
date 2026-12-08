# cgroup2fs — Design Document

## Fallible superblock preparation

Cgroup2 constructors return VfsResult and use SimpleFs's KERNEL private-owner
allocation before invoking the root-node builder. The namespace root has already
been sampled and no cgroup hierarchy lock is retained across allocation. Boot
construction means late-init sleepable task context, not early boot or IRQ
context; reclaim, I/O and filesystem callbacks must be allowed.

## Fallible directory iterators

CgroupDir child_names uses a KBox iterator with default KERNEL policy under
SimpleDirOps' sleepable-task contract. begin_operation returns a lifecycle
reservation, not a held hierarchy mutex: its transaction guard is released
before return. Child-name and inode-registry snapshot locks are also released
before iterator allocation; the iterator owns names rather than any guard.

## Positioning

`cgroup2fs` is the Linux cgroup v2 filesystem ABI adapter. The hierarchy, controller state and task
membership are held by `kcgroup`; process lookup and stable task identity validation are held by `kprocess`.
This crate translates VFS operations into owner API calls and owns the per-mount VFS node registry; the registry
only stores inode identity/metadata and does not duplicate hierarchy or membership state.

## Cross-crate interface

- `cgroup_from_file(&VfsFile) -> Option<Arc<Cgroup>>` (`src/lib.rs`): resolves a
  cgroup2 directory descriptor into its cgroup object for `posix/bpf`, which
  uses it as the attach target of the cgroup-v2 device controller commands
  (`BPF_PROG_ATTACH`/`DETACH`/`LINK_CREATE`/`QUERY`). Provider: cgroup2fs;
  call direction `bpf(2)` -> `cgroup_from_file` ->
  `state::CgroupFsState::cgroup_of(inode)` (per-mount registry lookup) ->
  `Arc<Cgroup>`. Descriptors outside this filesystem return `None` (mapped to
  `EBADF` by the caller).
- `cgroup_clone_target(&VfsFile) -> VfsResult<Arc<Cgroup>>` (`src/lib.rs`):
  resolves and authorizes a `clone3(CLONE_INTO_CGROUP)` target directory.
  Provider: cgroup2fs; consumer: `ksyscall` (clone3); call direction
  `clone3(2)` -> `clone_cgroup_target` -> `cgroup_clone_target` ->
  (mount view-root visibility check + target and common-ancestor
  `cgroup.procs` `MAY_WRITE` against the caller's **current** credentials) ->
  `Arc<Cgroup>`. Fallible result set: `EBADF` (not a cgroup2 directory),
  `ENODEV` (removed target), `ENOENT` (endpoint outside the mount view),
  `EXDEV` (cross-hierarchy), `EACCES` (delegation write denied). Unlike
  `cgroup_from_file`, this performs authorization and returns a typed error
  rather than `Option`; the fork path only ever sees the resolved
  `Arc<Cgroup>`, never the user descriptor.

## Scope

Kernel unit tests are located in `ut-tests/lib.rs`, are mounted as the `tests` module by
`unittest::path_mod_test!` in `src/lib.rs`, and are compiled under `cfg(unittest)`.

```text
src/
├── lib.rs         # crate entry and public exports
├── mount.rs       # filesystem type, FsContext, superblock
├── state.rs       # per-mount stable directory/control-file inode registry
├── dir.rs         # dynamic directory enumeration, lookup, mkdir, rmdir
├── control.rs     # control file mode
├── command.rs     # control command parsing in kernel buffers
├── controller.rs  # controller registry and generic control files
├── pids.rs        # pids controller file adaptation
├── memory.rs      # memory controller file adaptation (+ psi extra_files)
├── pressure.rs    # memory.pressure node (cfg psi), per-memcg kpsi data plane
└── process.rs     # cgroup.procs display, authorization and process migration
```

## Architecture

```text
VFS
 │
 ├─ user mount ─────────────> current CgroupNamespace root
 ├─ fs_boot mount ──────────> initial CgroupNamespace root
 └─ CgroupFsState ──────────> stable VFS inode identity
     └─ dir.rs
         ├─ process.rs ─────> kprocess cgroup facade
         └─ controller.rs ──> pids.rs ─────> kcgroup
```

`state.rs` constructs the directory inode and the fixed control-file inodes once for each `Arc<Cgroup>`. Repeated lookups in `dir.rs`
only create or reuse dentries pointing to these inodes. Controller file visibility is determined from the canonical cgroup state on each
lookup/readdir. When adding a new controller, add the corresponding entries to the file declarations in state
and to the adapter in `controller.rs`.

Each `ControllerAdapter` contributes two lists: `files` (the `SimpleFile`
control files) and `extra_files` (custom inodes that implement
`InodeOperations`/`FileOperations` directly, such as `memory.pressure`).
`state.rs` inserts both with the same adapter visibility gate, so a custom
inode stays hidden until its controller is live on the cgroup, exactly like the
`SimpleFile` controls.

## Calling Constraints / Execution Context

Ordinary user mounts and file operations require the current task to be a user process thread, and the scheduler, process
registry, VFS and cgroup namespace to be initialized. `new_initial_cgroup2fs()` is used only for the `fs_boot`
boot-time mount and does not require a current process. Paths use sleepable locks and must not be called from IRQ, softirq
or contexts holding a spinlock. The input has already been copied into the kernel by the VFS; this crate does not access user pointers.

## Algorithm Flow

### Mounting

An ordinary mount obtains the view root from the current process's `CgroupNamespace`.
The type declares `FS_USERNS_MOUNT`, so a task in a non-initial user namespace may
mount it when it holds `CAP_SYS_ADMIN` in the mount namespace owner; the superblock
records that owner as `s_user_ns`. When `KFEAT_FS_CGROUP2=y`,
`fs_boot` mounts the initial namespace hierarchy at `/sys/fs/cgroup` before any user process is created. Each
superblock creates one `CgroupFsState` and first materializes the stable root inode.

### Control Files

`command.rs` rejects non-UTF-8 input, embedded NUL, empty `subtree_control` commands, and operations missing a `+`/`-` prefix.
The controller registry resolves all names before mutation. All writable control files use the KVFS
`CommandFile`: a single write is at most 4096 bytes and is handled as an independent command; the file offset and
earlier writes do not take part in concatenation. `pids.max` accepts only `max` or a numeric value within the Linux PID domain.

### Directories and Inode Identity

`mkdir` uses the parent inode, the prepared mode and the credential passed in by the VFS, and initializes the owner through
`inode_init_owner()`. `rmdir` uses the already-locked victim dentry, and deletes only after verifying that the
inode it references is the same as the target cgroup inode in the registry. After a node is deleted, the registry keeps a tombstone
inode until unmount; old fds continue to point to the old identity, and recreating the same name yields a new cgroup and a new inode.

### Process Display and Migration

`process.rs` obtains deduplicated PIDs through `kprocess::cgroup_member_process_ids()`. The facade verifies the
`Arc<PidHandle>` identity of the registry task and the membership, avoiding incorrect mapping caused by TID reuse.

When `cgroup.procs` is written, `kprocess` hands the stable source and destination to the adapter inside the process cgroup gate.
The adapter verifies that both ends are located under the mount view root, finds the nearest common ancestor, and uses the
credential saved when the fd was opened to check write permission on the common ancestor's `cgroup.procs` inode; only after this passes
is the migration of the whole group committed.

## Concurrency Model

`CgroupFsState` protects the node registry with a mutex and uses `Weak<SimpleFs>` to avoid reference cycles. Each
control-file operation first acquires the `kcgroup` operation guard: while the guard is alive, removal returns `EBUSY`, and
after the node is deleted, new operations return `ENODEV`. Hierarchy transactions are serialized by `kcgroup`, and process publication and
whole-group migration are serialized by `kprocess`. The directory dentry cache is kept disabled so that, after a controller is activated, a stale
negative lookup does not hide newly visible files; each lookup still reuses the stable inode identity in the registry.

## Design Decisions

- The per-mount registry belongs to the VFS adapter rather than to `Cgroup`, so that the core hierarchy does not depend on the filesystem.
- hierarchy/controller mutation uses VFS directory/control-file DAC, without layering on a hidden
  current-process administrator check.
- `cgroup.procs` additionally performs the mount view and common-ancestor write permission checks, using the opener credential.
- The boot mount explicitly selects the initial view and does not implicitly fall back when there is no current process.

## Drop / Resource Release

The registry holds the stable inode and cgroup node of each live cgroup; `rmdir` drops the entry via `remove_node`, and remaining entries are released with the superblock. Old fds keep their inode alive through their own `Arc`. Membership, controller charge and hierarchy lifetime remain managed by `kcgroup`.


## Memory and CPU controllers

`memory` renders `memory.current`, `peak`, `max`, `high`, `low`, `swap.*`,
`events`, and `stat` from the `memacct` tree. `cpu` renders weight and
bandwidth controls, while `cpuset` renders requested and effective CPU/memory
masks. Controller state is owned by `kcgroup`; this filesystem only parses
values and projects the accounting/control state.

`memory.max` and `cpu.max` are enforced by their owning subsystems, not by the
filesystem adapter. A write validates the Linux domain before mutating state;
a rejected write leaves the previous value in place. `cpu.weight` is applied
to existing members and sampled by new or migrated tasks. `cpuset.cpus`/`mems`
writes roll back both controller masks and task affinity when member application
fails; cgroups without their own cpuset controller apply the nearest ancestor's
effective masks.

### memory.pressure (cfg psi)

`memory.pressure` is a custom inode (`pressure.rs`), not a `SimpleFile`, because
it needs per-open trigger state and poll wakeups. It mirrors the procfs
`/proc/pressure/<resource>` node pattern but reads the per-memcg data plane owned
by `kpsi::memcg`:

- The accounting state is keyed by `memacct::MemcgId`, not embedded here:
  `memacct` cannot depend on `kpsi` (`kpsi -> memacct` already), so `kpsi::memcg`
  owns a registry keyed by id and this adapter only resolves the cgroup's
  effective memcg.
- `open` resolves `cgroup.effective_memcg().id()` and stores
  `kpsi::memcg::get_or_create(id)` in per-open private data, so the state outlives
  registry pruning while the file is open. A `NONE` identity reads the all-zero
  shape.
- `read` renders `some`/`full` averages; `write` parses a trigger command
  (`trigger::parse_trigger_command`) and appends it, bounded by
  `trigger::TRIGGERS_PER_FILE_MAX` per open; `poll` reports `IN|OUT` and adds
  `PRI|ERR` when any registered trigger fires; `register_poll` waits on the
  memcg's trigger wake source.
- `full` is reported as zero by `kpsi::memcg` (a memcg-scoped stall population in
  the scheduler sampler does not exist yet); the adapter does not fabricate it.

The node is contributed through `memory::extra_files` and the `psi` feature
(`cgroup2fs/psi`, enabled by `kfeat/psi`). Without the feature the memory
controller contributes no custom inodes.

## cgroup v1 compatibility surface

Android's `libprocessgroup` (and OCI/runc containers) mount the legacy v1
controllers through the `cgroup` type name and cpuset through the dedicated
`cpuset` type name. Both aliases resolve to the **same unified kcgroup
hierarchy** as `cgroup2`, but project a v1 control surface
(`CgroupFsState::new(..., v1_compat = true)`):

- `tasks` is the v1 membership file; it reuses `process::membership_file` so
  process-migration semantics are identical to `cgroup.procs`.
- `v1::files` projects the v1-named controller knobs (`cpus`, `mems`,
  `cpu.shares`, `cpu.uclamp.*`, `blkio.weight`, `blkio.bfq.weight`,
  `blkio.group_idle`, `memory.limit_in_bytes`, `memory.swappiness`,
  `notify_on_release`, `release_agent`, …). These are **ungated** (no
  `ControllerAdapter`): v1 exposes every mounted controller's files regardless
  of subtree activation, unlike the v2 view which hides a controller's files
  until it is live.
- Bring-up posture: writable knobs accept writes and read back sane defaults
  without a live accounting subsystem; read-only knobs reject writes. This lets
  libprocessgroup set up process groups and apply `task_profiles.json` without
  aborting boot. Full v1 accounting (scheduler/cpuacct/blkio/memory enforcement,
  cpuset affinity through `cpus`) is a follow-up.

### v1 file permissions

v1 control files (and `cgroup.procs` on a v1 mount) use
`control::v1_writable_mode()` (world-writable). libprocessgroup mounts the
controllers as root, `chown`s the mount-point directory to `system`, then adds
tasks from many different service UIDs. The control files materialize at mount
time with a root owner, so an owner-only write mode would reject those cross-UID
writes — both the `tasks` open and the migration's `cgroup.procs` permission
check. The v2 mount keeps the owner-writable `control::writable_mode()`.

Each mount owns its own `CgroupFsState` (and node cache), so a v1 mount and a v2
mount over the same hierarchy project independent file surfaces while sharing
the underlying cgroup objects and `HIERARCHY_OWNERS` permission metadata.
