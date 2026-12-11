# Safety and Ownership

Integration task entry preparation uses KERNEL outside read scopes and writer
locks. Allocation failure fails the fixture before its new task is activated;
prepared tasks release captures through the existing task lifecycle. This does
not make stacks, Arc owners or nested fixture allocations recoverable under OOM.

## Entry allocation boundary

Entry preparation precedes publication and writer locking. A rejected allocation
cannot change list topology; dropping an unpublished entry releases its payload
once. Flag-rejection tests check this ownership boundary without forcing global
OOM. Existing host, delayed-reader and callback tests now exercise KBox nodes.
The callback's nonblocking destructor requirement is unchanged and independent
of the flags used to allocate the node.


## Trust Boundary

This crate accepts kernel-owned Rust values, not user pointers, firmware tables
or MMIO. Consumers validate any externally sourced handler identity or payload.
The unsafe mutation contracts are a trusted kernel boundary, not runtime sandboxing.
The crate does not log payloads or provide memory wiping guarantees.

## Publication

Only consumed Entry allocations are published. Writer exclusion protects head,
tail and predecessor updates; the edge operations themselves are the list base's
(`klist::Published::publish_node`, a `Release` store) and this crate adds no atomic
access of its own. T must be Send + Sync + 'static. Those bounds do not authorize
destructor context or unsynchronized mutation of T.

## Readers

Iterators require a genuine krcu scope and borrow the list for their full lifetime.
The scope is what the iterator vouches through: `Protection::new` is minted exactly
there, and its `# Safety` clause is this crate's obligation, not the base's — the base
cannot know that a read scope defers reclamation. Within that window the base cursor's
`Acquire` loads establish initialization, and a detached node's own forward link is
untouched by any operation this crate can reach, so a reader that stepped onto a
removed node still finishes the walk. Readers cannot escape the scope, mutate or
republish nodes. Untrusted payloads must be validated by consumers before handler
invocation.

## Reclamation

`Entry::get_mut` accesses only uniquely owned unpublished payload storage.
Publication consumes Entry, preventing mutable access after readers can see it.

Every linked allocation has one owning list. `Published::detach` returns
`klist::Unlinked`, which can be read and turned into an address but offers no write to
either edge; that address is the sole input to `krcu::retire`, which transfers the
retirement right to the embedded callback. Field projection and offset_of preserve allocation
provenance without assuming a particular Rust field order. No exclusive Node
reference is created while readers can observe it. Callback destruction is shallow:
it never follows next, which may already refer to reclaimed storage.

Submission rejection retains storage. Cancellation is not a GP and must not free
the enclosing node. This leak is only an invariant-failure containment measure,
not the ordinary error policy. Admission failure before mutation leaves the list
unchanged. No raw detached handle is exposed to safe callers.

Prepared task removal in `src/take.rs` instead retains the unique raw allocation
in an opaque `RetiredListEntry`; its embedded callback is never submitted.
`withdraw_first` has the same task-origin and nonblocking predicate obligations
as the existing writer path. It may run under a consumer short lock only after
wait preparation. `reclaim` is unsafe because the preparing task must restore
watched sleepable execution with no reader/progress locks before waiting.
The prepared GP is submitted after unlink; only successful completion permits
KBox recovery and transfer of T. There is no callback access to T and no unsafe
claim that Send/Sync makes its destructor nonblocking. Final T destruction stays
with its task owner. Independently owned operations still require consumer drain.

Both handles are task-bound and cannot escape the prepared wait's stack scope.
An unmatched withdrawal has no raw owner and skips waiting. Dropping a matched
retirement without reclamation intentionally leaks its node; the cancelled wait
does not authorize freeing it. Forgetting the handle also leaks its wait marker.
No detached link is reset, reused or traversed by reclamation. Both sides of the
transaction borrow the list: the enclosing prepared-take call holds it across its
body, and the retirement handle holds it too, because withdrawal returns a detach
token that carries the list's `'list` lifetime alongside the prepared wait. The token
is what keeps the detached node readable — a read of it is tied to the token, so
turning it over for reclamation (`into_raw`) ends every read the compiler can see —
and neither side's borrow makes reclamation safe by itself: that is the completed
grace period's job. The window minted for the withdrawal certifies the nodes the scan
reached while the guard was held, plus this token's own reads for as long as the token
lives; freeing the detached node is possible only through the token, and that consumes
it, so no read the window was asked to cover outlives the free.

## Context

Unsafe writer contracts exclude interrupt-origin mutation and reentrancy.
Asynchronous removal additionally requires watched sleepable task context and a
nonblocking, nonunwinding complete destructor chain. Prepared removal instead
returns the payload to its task owner after reclamation; that owner must choose
a context suitable for its destructor. Predicate execution occurs under writer
exclusion. No allocation, scheduling or execution-context transition is permitted
there. Existing IRQ/NMI read admission belongs to krcu, not this container.

Exclusive list destruction is synchronous in the dropping context; callers must
use a context suitable for T just as for ordinary owned Rust containers. It does
not flush callbacks. Consumer teardown must separately ensure code and resources
referenced by deferred callbacks outlive their execution.

## Unsafe Inventory and Failure Modes

| Path | Enforced invariant | Remaining caller obligation |
| --- | --- | --- |
| `src/lib.rs`: push_back/withdraw | Same-list writer exclusion, one owned allocation per publish; edges are the base's published links | Task-origin mutation; nonblocking predicate; the `Protection` minted for the scan is backed by the held writer guard |
| `src/lib.rs`: `Protection::new` (read path, scan path) | Nothing — it is a vouch, not a mechanism | The read scope (or the held writer guard) must actually outlive every borrow it certifies |
| `src/lib.rs`: Iter::next | Base cursor over acquired edges; scope and list borrows | Obey krcu scope execution rules |
| `src/lib.rs`: Drop | Exclusive list ownership; no submitted live node | Valid context for the entire payload release chain |
| `src/node.rs`: `RetireInPlace` impl (`release`/`cancel`, `CALLBACK`) and `Node::retire` | `CALLBACK` names this type's own field, so recovery subtracts what the primitive added; one embedded submission right; `release` runs only post-GP and consumes the allocation, `cancel` runs pre-GP and retains it | Nonblocking, non-unwinding callback destruction; permanent service; the detached address is used for no borrow after the token is dropped |
| `src/take.rs`: withdraw_first/reclaim | Unique opaque retirement, stack/task binding, post-unlink GP | Task-origin predicate; restore sleepable watched context without reader/progress locks before reclaim |

Threadability carries one manual assertion and it is unchanged by this
container's link source: `unsafe impl Send for Writers<T>` (the writer guard owns
the tail, which points into an allocation whose `T` is transferable).
`RcuList<T>: Send + Sync` is NOT asserted here — it follows from the field types,
since the head edge is a single `AtomicPtr` inside `klist::RcuLink`, the writer
state sits behind `SpinNoPreempt`, and the ownership marker is a `PhantomData`.
That derivation is why the container declares no `Sync` impl of its own: a manual
`Sync` here would only restate what `RcuLink<Node<T>>` already guarantees, and a
type-level assertion is exactly what needs a stated model (CG-017).

| Failure | Effect | Containment |
| --- | --- | --- |
| Invalid removal context or unavailable service | Operation rejected | No predicate call or unlink |
| Unexpected submission rejection after unlink | Invariant panic | Retain allocation rather than free before GP |
| Long reader or callback backlog | Delayed release and memory growth | Existing RCU progress; no arbitrary container backlog limit |
| Blocking/reentrant predicate or destructor | Deadlock or execution-context violation | Explicit unsafe contract; not dynamically proven by Send/Sync |

Audit link preservation, one-shot ownership, release ordering, and callback
independence whenever these paths change; a change to the base's published operations
additionally requires `make check_intrusive_collections` and the Loom models in
`util/klist/tests/models/`. This container provides neither resource
quotas nor handler execution cancellation, reverse traversal or CPU hotplug policy.
