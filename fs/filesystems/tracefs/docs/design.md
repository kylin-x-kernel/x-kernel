# tracefs — Design Document

## Positioning

`tracefs` is a minimal synthetic pseudo filesystem that owns the `tracefs` mount
ABI (`mount -t tracefs`). It exists so Android's atrace HAL and `cutils-trace`
can mount tracefs, `stat` the `events` directory, and open `trace_marker` without
aborting. It does not implement ftrace event recording; the tree is a static,
Linux-shaped projection.

## Background

Android's `android.hardware.atrace@1.0-service` mounts tracefs at
`/sys/kernel/tracing` (falling back to `/sys/kernel/debug/tracing`) and then
`CHECK`s `stat(tracefs_event_root_) == 0`:

```text
Check failed: stat(tracefs_event_root_.c_str(), &st) == 0
  — tracefs must be mounted at either /sys/kernel/tracing or
    /sys/kernel/debug/tracing
```

Without a registered `tracefs` type the `mount(2)` fails `ENODEV` and atrace
aborts (boot gap G14, `docs/android/xkernel-boot-gap.md` §20). `cutils-trace`
likewise opens `/sys/kernel/tracing/trace_marker`. Linux pre-creates the
`/sys/kernel/tracing` mountpoint in sysfs; X-Kernel mirrors this in
`fs/filesystems/sysfs` (`kernel/tracing`, `kernel/debug/tracing`), the same way
`fs/selinux` is pre-created for selinuxfs.

## Scope

- `src/lib.rs`: the `tracefs` type registration, the static root tree, and the
  control/marker file helpers.
- `ut-tests/tracefs.rs`: mounted as the `tests` module by
  `unittest::path_mod_test!`, compiled under `cfg(unittest)`. Exercises the
  atrace mount/stat/open contract through the VFS.
- `docs/design.md`, `docs/security.md`: lifecycle and reliability contracts.

The mountpoint projection lives in `fs/filesystems/sysfs`; the mount itself is
performed by atrace/init, not by the kernel boot path.

## Architecture

```text
FileSystemType::nodev("tracefs")  ── register_init ──> kvfs::register_filesystem
        |
   get_tree (nodev)
        |
   SimpleFs(TRACEFS_MAGIC) root DirMapping
        ├── events/            (DirMapping: enable, header_page, header_event,
        │                        ftrace/, sched/)
        ├── trace_marker       (write no-op, read empty)
        ├── trace              (read empty)
        ├── trace_clock        (read-only default)
        ├── tracing_on         (read "1\n", write no-op)
        ├── current_tracer     (read "nop\n", write no-op)
        ├── available_tracers  (read-only "nop\n")
        ├── set_event / set_event_pid / trace_options / tracing_thresh /
        │   buffer_size_kb     (write no-op)
        ├── README             (read-only)
        └── per_cpu/cpu0/      (trace, buffer_size_kb)
```

Every file is a `kvfs::SimpleFile` backed by `CommandFile`: reads return a fixed
Linux-shaped default, writes are accepted as no-ops (read-only nodes reject
writes with `EINVAL`). No state is retained across writes; the tree is immutable
after construction.

## Execution context

`get_tree` runs in sleepable task context (mount). `SimpleFs::new_with_superblock_flags`
uses the fallible KERNEL allocation policy; `NoMemory` propagates through the
mount context before publication. File reads/writes run in the caller's task
context and take only the `CommandFile`/`SimpleFs` internal locks.

## Design decisions

1. **Static synthetic tree, not real ftrace.** atrace's contract is
   mount/stat/open; recording is out of scope for bring-up. Writes are accepted
   no-ops so atrace/init do not abort on a rejected control write.
2. **Mountpoint projected by sysfs, mount performed by atrace.** Mirrors the
   selinuxfs pattern: the kernel registers the type and pre-creates the
   mountpoint; userspace mounts it. This keeps the kernel boot path unchanged.
3. **`TRACEFS_MAGIC` (0x74726163)** matches Linux so `fstatfs` reports the
   expected filesystem type.

## Known limitations

- No event recording, no ring buffer, no per-cpu data; `trace` reads empty.
- Control writes are no-ops; `tracing_on`/`current_tracer` do not change state.
- `events/` projects only `ftrace`/`sched` subsystem stubs; real event
  enumeration is not populated.
- These are sufficient for atrace registration; real tracing is a later
  subsystem.