# binder-raw-test — Security and Reliability

## Trust Boundary

This is a guest test program. It treats the kernel as the system under test and
the Binder wire protocol as untrusted input it constructs deliberately. It
runs at ordinary user privilege (EL0) and must not be able to crash the kernel
through malformed protocol input.

## Attack Surface Exercised

- **Wild object offset** (`binder_refs`): an offset near the top of the address
  space (`0xfffffffffffffff8`) must produce `BR_FAILED_REPLY`, not a kernel
  fault or out-of-bounds access.
- **Self-call** (`binder_refs`): a process calling its own context-manager
  handle must fail with `BR_FAILED_REPLY`.
- **Weak handle promotion** (`binder_refs`): acquiring a handle whose strong
  count already dropped must not wake a destroyed object.
- **Dead target / chain unwind** (`binder_unwind`): killing a process mid-call
  must unwind the transaction stack without use-after-free or double reply.
- **Close wakeup** (`binder_refs`): closing a binder fd must wake a parked
  reader thread rather than leaving it blocked forever.

## Memory Safety

The program is freestanding C with no heap allocator; all buffers are static or
stack arrays. `memset`/`memcpy` are bounded by their callers. The mmap arena is
`PROT_READ` only — the kernel writes receive buffers through its own mapping;
the guest never writes the arena.

## Reliability

- Each suite exits with a failure count; the runner sums them. A hang in any
  suite (e.g. a missing wakeup) blocks the runner; this is itself a reportable
  kernel defect, not a test bug.
- `await`/`expect`/`next_within` bound their polling (50–200 tries or a
  millisecond budget) so a missing command surfaces as a failure rather than an
  infinite loop, except where the protocol legitimately blocks (parked read).

## Known Limitations

- No runtime kernel defect has been confirmed from this environment (guest
  execution is pending; see `BUGS.md`).
- The test does not validate SELinux security contexts or scatter-gather.