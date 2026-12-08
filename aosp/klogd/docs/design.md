# klogd — Design

## Purpose and scope

`klogd` is the kernel-side Android log service for X-Kernel. It provides the
three liblog endpoints and a log ring buffer so Android's `logcat` can dump and
stream records, and so log output is visible before the real userspace `logd`
starts.

**Current scope:** the ring buffer, record format, reader filters and control
surface are implemented and unit-tested; a socket service binds the endpoints
and serves them from kernel threads with a kernel-side tap.

## Ownership boundary

`klogd` owns the log ring buffer and the kernel-side socket service. It consumes:

| Provider | Boundary consumed |
|---|---|
| `knet` | Unix sockets (`UnixDomainSocket`, transports, `SocketOps`) |
| `kvfs` | `/dev/socket` directory creation (`Filename::mkdir_at`) |
| `ktask` | service threads (`spawn_with_name`) |
| `kprocess` / `kcred` | filesystem context and root credential |

It does not own socket transports or the VFS.

## Architecture

```text
src/
├── lib.rs      crate root, re-exports
├── entry.rs    android_log_header_t / logger_entry v4 parse, packet, text
├── buffer.rs   Filter, Logd ring buffer, reader_command, control surface
├── tap.rs      kernel-side printing of text records
└── service.rs  endpoint binding + kernel service threads
```

## Record format

- Write (logdw): `android_log_header_t` (lid u8, tid u16, sec u32, nsec u32 = 11
  bytes) followed by a payload. Text payloads carry priority u8, tag\0,
  message\0.
- Read (logdr): `logger_entry` v4 header (28 bytes: len u16, hdr_size u16, pid
  i32, tid u32, sec u32, nsec u32, lid u32, uid u32) followed by the payload.

## Ring buffer

One shared ring of `BUFFER_SIZE * LOG_ID_MAX` payload bytes (256 KiB per buffer
× 8). Oldest records are evicted once the cap is exceeded. `clear(lids)` removes
records by buffer id; `used(lids)` reports header+payload bytes.

## Reader protocol (logdr)

A reader sends one command: `dumpAndClose` or `stream`, with optional
`lids=0,3`, `tail=N`, `pid=P`, `start=S.N`. The service replies with one
`logger_entry` packet per matching record. `dumpAndClose` closes the connection
after the dump; `stream` registers the connection for live pushes from the logdw
loop and blocks until the peer closes.

## Control protocol (logd)

NUL-terminated commands, each answered with a NUL-terminated string: `clear`,
`getLogSize`, `getLogSizeUsed`, `getLogSizeReadable`, `setLogSize`,
`setPruneList`, `reinit`, `getPruneList`, `getStatistics`. Unknown verbs reply
`Invalid`.

## Execution context

`start` runs in sleepable task context (directory creation + pathname binding
need a filesystem context). Service loops run on spawned kernel threads and
block in `recv`/`accept`. No spinlock is held across a blocking socket call.

## Concurrency

The ring buffer is guarded by a `ksync::Mutex`. Live readers are a
`Mutex<Vec<(Arc<Socket>, Filter)>>`; the logdw loop pushes matching packets and
retains readers whose send succeeds. Lock order: ring buffer and readers are
never held simultaneously across a blocking send (the readers lock is held only
for the nonblocking push attempt).

## Known limitations

- The logdw receiver does not enable `SO_PASSCRED`; records carry pid/uid 0.
  Per-sender identity needs the recvmsg credential path.
- Coexistence with the real userspace logd (stopping the kernel service once
  logd binds its own sockets) is not yet wired.
- `setLogSize`/`setPruneList`/`reinit` reply success but do not reconfigure the
  ring (matches zeroemu's bring-up behavior).