# tracefs — Security and Reliability

## Trust boundary

tracefs is a synthetic control surface mounted by privileged userspace
(atrace/init). Its files accept writes from any opener that passes the VFS
permission check; the tree itself holds no secrets and no kernel state. The
boundary is the standard VFS open/permission path, not tracefs-specific logic.

## Unsafe inventory

None. The crate contains no `unsafe` blocks. All files are `kvfs::SimpleFile` /
`CommandFile` helpers; allocation goes through the fallible `SimpleFs` KERNEL
policy.

## Memory-safety invariants

- The root tree is built once at mount and immutable afterwards; `DirMapping`
  entries are `Arc`-shared and locked internally by kvfs.
- File content is fixed `&'static str` defaults copied into owned `Vec<u8>` on
  read; no pointer into kernel memory is exposed to userspace.
- `marker_file`/`control_file` closures capture only `Arc<SimpleFs>` and static
  strings; no dangling references.

## Thread-safety

`CommandFile` handlers are `Send + Sync` closures over `Arc<SimpleFs>` and
`&'static str`. Reads/writes take only kvfs-internal locks; there is no
tracefs-global mutable state, so concurrent opens are independent.

## Failure handling

- Mount allocation failure propagates `NoMemory` through `get_tree` before the
  superblock is published (no partial mount).
- Read-only nodes reject writes with `EINVAL`; writable control nodes accept
  writes as no-ops and return the written length.
- No reachable `panic!`/`unwrap()`/`expect()` in the data path. The single
  `expect` is the one-time filesystem registration in `register_init`
  (CG-021 fatal-boot: a statically named filesystem registers once).

## Threat analysis (bring-up)

| Threat | Impact | Mitigation |
|---|---|---|
| Unprivileged write to tracer control | none (no-op, no state) | writes record nothing; VFS permission still applies |
| Large write to `trace_marker` | bounded by `CommandFile` 4 KiB complete-command cap | accepted no-op, no allocation proportional to user length |
| Mount allocation exhaustion | mount fails cleanly | fallible KERNEL policy, `NoMemory` before publication |

## Known limitations

- No real tracing state, so no confidentiality/integrity concern beyond the
  static defaults.
- Real ftrace recording (and its access control) is a later subsystem.