# fusectl design

## Purpose

Minimal `fusectl` virtual filesystem so Android's `vold` can enumerate
`/sys/fs/fuse/connections`. Without a registered `fusectl` type the
`mount -t fusectl` fails `ENODEV`; vold's C++
`std::filesystem::directory_iterator` then throws an uncaught
`filesystem_error` and vold aborts (`reboot,vold-failed`).

## Tree

The mountpoint `/sys/fs/fuse/connections` **is** the connections directory.
Linux fusectl's root holds one subdirectory per active FUSE connection
directly (no extra `connections/` level). Bring-up establishes no FUSE
connection, so the root is an empty `DirMapping`; vold's enumeration and
`abort_fuse` loop iterate nothing and proceed.

## Mountpoint projection

sysfs pre-creates `fs/fuse/connections` (same pattern as `fs/selinux` and
`kernel/tracing`) so vold/init can mount over it without a prior mkdir.

## Registration

`FileSystemType::nodev("fusectl", …)` registered once via `register_init`.
The crate is linked for its init entry through `api/kfeat`
(`extern crate fusectl as _` under `fs_fusectl`), mirroring tracefs.

## Bring-up limits

No per-connection `abort`/`waiting` control files; real FUSE connection
control is a later subsystem. The empty root is sufficient for vold's
startup contract.