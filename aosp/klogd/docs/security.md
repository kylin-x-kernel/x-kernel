# klogd — Security and Reliability

## Current state

The ring buffer, record parsing and control surface are implemented and
unit-tested. The socket service binds kernel endpoints and serves them from
kernel threads. There is no `unsafe`.

## Trust boundaries

| Boundary | Direction | Trust |
|---|---|---|
| logdw datagrams | userspace → kernel | **Untrusted.** Header lid/tid/sec/nsec and payload are parsed defensively; short headers and out-of-range lids are dropped. |
| logdr reader commands | userspace → kernel | **Untrusted.** Command words are parsed with `unwrap_or` defaults; no panic on malformed input. |
| logd control commands | userspace → kernel | **Untrusted.** Unknown verbs reply `Invalid`; buffer ids are range-checked. |
| Endpoint sockets | kernel internal | Bound with restrictive modes (logdw 0o222, logdr/logd 0o666) under `/dev/socket`. |

## Unsafe inventory

None.

## Memory-safety invariants

- Record payloads are bounded by `PAYLOAD_MAX` at parse time; a datagram cannot
  allocate an unbounded payload.
- The ring evicts oldest records once the payload byte cap is exceeded, bounding
  memory use.
- Sockets and readers are `Arc`-owned; a reader is removed when its send fails or
  its connection closes.

## Thread-safety conditions

The ring buffer and the readers list are each guarded by a `ksync::Mutex`. The
logdw loop holds the readers lock only for a nonblocking push attempt, never
across a blocking `recv`/`accept`. Service threads block in socket calls without
holding spinlocks.

## Threat analysis

| Threat | Impact | Mitigation |
|---|---|---|
| Malformed / short datagram | Out-of-bounds read | `Entry::parse` checks `len > HEADER` and lid range; `le32` uses checked slicing. |
| Oversized payload | Memory exhaustion | Payload truncated to `PAYLOAD_MAX`; ring byte cap evicts oldest. |
| Malformed reader/control command | Panic / undefined behavior | All numeric parses use `unwrap_or` defaults; unknown verbs reply `Invalid`. |
| Unbounded reader accumulation | Memory exhaustion | Readers retained only while their send succeeds; removed on close. |
| Spoofed sender identity | Misattributed logs | Documented limitation: pid/uid 0 until `SO_PASSCRED` is wired; no privilege is granted from the claimed identity. |

## Failure handling

Errors propagate via `?` or are handled by `continue`/`break` in service loops.
No reachable panic; no `todo!`/`unimplemented!`. Socket errors terminate or retry
the loop rather than panicking.

## Known limitations

- pid/uid are 0 (no `SO_PASSCRED`); identity is not yet trustworthy.
- The kernel service is not yet stopped when the real logd takes over.
- `setLogSize`/`setPruneList`/`reinit` are accepted no-ops.

## Audit checklist

- [ ] Record parse bounds-checks header and lid.
- [ ] Payload bounded by `PAYLOAD_MAX`; ring byte cap enforced.
- [ ] Command parsing uses fallible defaults, no panic.
- [ ] No `unsafe`, errors via `?`/loop handling.
- [ ] Readers removed on send failure / close.
- [ ] No spinlock held across blocking socket calls.