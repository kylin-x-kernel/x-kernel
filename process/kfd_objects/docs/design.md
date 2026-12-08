# kfd_objects — Design

## Fallible work callbacks

Timerfd's REALTIME/BOOTTIME refresh work owns `KBox<dyn Fn() + Send + Sync>`.
`sys_timerfd_create` prepares it before taking the descriptor-table lock to install
the file; the callback is allocated before clock-observer registration, with no
programming mutex or handler spinlock held. Default KERNEL allocation is allowed
only in the documented sleepable, reclaim-safe task context. `TimerFd::new`
rejects non-sleepable preparation before allocating any runtime, for all clocks.
MONOTONIC needs no refresh callback. Nested Arc/timer/work allocations are unchanged.

Kernel unit tests live in `ut-tests/` and are mounted from their original
source modules with `unittest::path_mod_test!` under `cfg(unittest)`.

Epoll test hooks own `KBox<dyn Fn() + Send>` callbacks. Taking the optional
slot before invocation preserves one-shot execution. Initial fixture setup
uses KERNEL allocation; callbacks installed during poll/rearm use NOWAIT so
allocation cannot enter reclaim under the caller's locks.

The eventfd and timerfd pending-I/O tests pin their locally polled futures on
the stack. Each future has its own lexical scope ending at the former owner
drop boundary, so poll registrations and buffer borrows are released before
the following assertions or operation. No future escapes that scope.

## Purpose and scope

This crate owns epoll, eventfd, inotify, signalfd and timerfd object state and
file operations. `src/lib.rs` publicly exposes `epoll`, `eventfd`, `inotify`,
`inotify_limits`, `signalfd` and `timerfd`, implemented in the corresponding
source files.
`ksyscall` decodes ABI
arguments, resolves descriptor tables and validates operation-specific flags;
`kfd_objects` accepts resolved `VfsFile` references and typed object inputs.
`anon_inodefs` creates anonymous files, `kvfs` dispatches their file operations,
`kpoll` owns poll registration, `ktask::future` supplies blocking, and
`ktask::Timer` supplies owned one-shot timer delivery and synchronous teardown.
Credentials are explicit constructor inputs captured by `VfsFile`, not duplicated
in object state. This crate does not own process descriptor-number allocation.

## Object architecture and direct flows

| Object | State and providers | Flow |
|---|---|---|
| `EventFd` | Atomic counter, semaphore flag, read/write `PollSet`s | `new_file` constructs anonymous private data; file read atomically decrements/reset-count, write conditionally adds, and each wakes the opposite side. |
| `TimerFd` | Owned `ktask::Timer<TimerFdHandler>` with embedded clock/count/poll state, programming `Mutex<()>` | `settime` validates and drains the old delivery before replacing state; callback/read/poll/gettime account elapsed periods. Read rearms the next periodic notification. |
| `Signalfd` | `RwLock<SignalSet>` | Each file read/poll resolves the current `ThreadSignalManager`, selects pending signals by the mask and serializes one 128-byte record per read. Signal configuration owns the shared notification source. |
| `Epoll` | `Arc<EpollInner>`, interest table, ready queue and poll set | `add`/`modify` register watched file poll sources; callbacks enqueue weak interest references; `poll_events` returns ready ABI events and rearms interests. |
| `Inotify` | Watch table (`Mutex<WatchTable>`: descriptor→entry map plus identity index), shared object registry, event queue (`Mutex<EventQueue>`), poll set | `add_watch` keys watches by the object identity the path resolved to (the pinned VFS inode, also used by event producers); `remove_watch` queues `IN_IGNORED`; `read` drains whole `struct inotify_event` records in order and reports `IN_Q_OVERFLOW` as a queued record the moment a push overruns the queue; `FIONREAD` reports the drain size. |

`from_file` retrieves the typed private data and rejects an unrelated file.
The anonymous file operations implement `kvfs::FileOperations`; eventfd/timerfd
and epoll implement `kpoll::Pollable`, while signalfd uses a current-thread access
wrapper. These are provider-to-object callbacks, distinct from syscall entry
points. A constructor/use example is in crate rustdoc.

## Execution context

Eventfd read/write and timerfd read use `kvfs::poll_file_io`: an initial operation
attempt and one post-signal attempt preserve ready/nonblocking behavior. A still-blocked
signal wait returns the file-wait marker, not a Linux restart code. The syscall
boundary and signal delivery own restart policy; ordinary errors keep their
existing meaning. Other object waits retain their own documented paths.

Signalfd read/poll registration subscribes to the accessing thread's shared
signal-configuration source. Mask updates notify that same source. Blocked
signals therefore wake signalfd waits even though they do not interrupt handler
delivery. The file remains independent of its creator: each access resolves the
current thread, and readiness/dequeue retain the thread/process pending mask
checks. The poll loop's register-then-recheck closes arrival races.

Epoll ADD captures an optional weak file poll source before publishing an
interest, including when the file is already ready or IN is not requested.
Signalfd supplies its registering thread's signal source. Rearm and MOD retain
that source; only DEL followed by ADD captures a new one. Expiration of a source
does not redirect registration or synthesize HUP. Readiness still uses the
current caller's pending queues. Files without a captured source retain their
ordinary `register_poll` path.

Edge-triggered interests recheck readiness after replacing their one-shot
source registrations. The recheck queues directions that were absent from the
event just consumed, preserving a read arrival while a write event is being
rearmed without repeatedly reporting unchanged writability. Deferred source
wakes always enqueue the interest, including when their readiness mask is
unchanged or the final sample is empty. A source wake can drain a one-shot
registration; its queued entry then owns the next readiness check and rearm.
There is no bounded restoration attempt that can exhaust its retries and
leave the interest with neither a live subscription nor queued work.
Each queued source notification is eligible for delivery even when its current
readiness mask equals the previous event. ET removes the consumed ready entry
instead of retaining it as LT does; it does not infer edges from mask changes.
This delivery rule matches Linux's `ep_send_events`. Source subscriptions
still use `kpoll`'s one-shot registrations rather than Linux's persistent
wait-queue callbacks. Multiple source wakes may coalesce into one queue entry;
consumption reports an event only if the current readiness matches.
Registration deferral and callback notification share one atomic state so a wake
cannot fall between ending deferral and collecting deferred notifications.
Callbacks become live before the final readiness sample: a notification arriving
after the sample must enqueue independently rather than be ignored using stale
readiness bits. Registration does not recursively retry after a wake. Each
`poll_events` call processes a bounded initial batch and reports an interest
at most once, leaving notifications during registration for a later check.
Sources must not manufacture notifications merely because they are registered:
an always-waking source can keep its consumer runnable even without readiness.
Concurrent consumers can drain the original ready batch while an interest is
requeued. Per-call deduplication retains that fresh entry when no level-triggered
entry was already kept, preserving its queue-membership flag and future wakes.
Each interest serializes consume/rearm and MOD with a sleepable operation mutex.
This keeps generation advancement, registration-owner replacement and readiness
rechecks in one transaction; an older consumer cannot cancel a newer owner's
registrations. Source callbacks use only the IRQ-safe enqueue path and never
take this mutex. Control operations acquire the control mutex first; no ready
consumer acquires it while holding an interest's operation mutex.

File construction requires allocator and initialized anonymous-inode filesystem.
`read`/`write` may block through their polling futures unless the file carries
NONBLOCK. The authoritative nonblocking flag is on `VfsFile`. Epoll control uses
a sleepable mutex and may allocate; it must run in task context. Signalfd data
access requires a current user thread; a kernel task gets
`OperationNotPermitted` on read and ERR readiness. Object construction itself
requires no current credentials because the caller supplies them.

Timer accounting requires initialized clock services. REALTIME/BOOTTIME construction
requires task context and initialized normal-work services; construction propagates
service errors. Poll only checks readiness and never programs hardware.
Timer settime and read serialize through a sleepable programming mutex. Neither
may run in IRQ context or while holding a lock needed by a pending callback.
Final TimerFd owner release synchronously drains delivery and must not prevent
the servicing CPU from progressing or run in that timer's callback.
Timer callbacks use IRQ-safe inner state and wake pollers after unlocking it.
Registered poll wakers must obey that hard-IRQ context contract.
Epoll's ready queue also uses an
IRQ-masking lock because source wakers may enqueue an interest directly from
timer IRQ context. Its config and table locks only disable preemption. Do not
infer interrupt-context support for arbitrary watched-file callbacks from the
object API. No API is a general early-boot or reentrant-syscall guarantee;
callers must satisfy provider context contracts and avoid holding locks across
calls that can block.

## State machines and algorithms

Timer state is disarmed (`deadline=None`) or armed with a monotonic/realtime/boottime
deadline. Expiration of a one-shot timer increments the saturated count and
clears the deadline. A periodic timer counts overdue periods and advances its
deadline by that many intervals; representational overflow can clear the next
deadline. Read consumes accumulated expirations. `settime` with zero value clears
the interval/count/deadline. Validation happens before cancellation, preserving
the previous timer when a new deadline is unrepresentable.

Periodic notification is one-shot: after expiration the core node stays idle
until read consumes the count and arms the next deadline. Read, poll, gettime
and replacement account missed intervals arithmetically, anchored to the prior
deadline, without one callback per missed interval. Tiny intervals therefore
cannot keep IRQ dispatch busy merely because the file remains unread.
The callback still wakes waiters when poll has already accounted the expiration.
If realtime moved backwards and there is no unread expiration, the callback
rearms the converted deadline instead. This is not clock-change cancellation.
Business deadlines retain their full clock representation; only core scheduling
is capped at its u64-nanosecond runtime horizon, never truncated to an earlier
business expiration.

Eventfd reads return one and decrement the counter by one in semaphore mode.
Ordinary reads return the entire pre-update counter and reset it to zero.
A successful transfer is one native-endian `u64` in either mode; nonblocking
reads of an empty counter return WouldBlock without copying data. Write rejects
`u64::MAX` and only commits when the new counter is below it.

### Inotify record ABI, queues and limits

A record is the 16-byte `inotify_event` header plus the name NUL-terminated and
padded up to that header size (the same rounded length `len` reports);
a nameless record (`IN_IGNORED`, `IN_Q_OVERFLOW`) is exactly
the header, matching the `len`-field arithmetic Linux readers apply. The `len`
field itself reports the padded name-field length -- the NUL-inclusive length
rounded up to the header alignment, exactly the bytes the record occupies --
and 0 for a nameless record, so a reader stepping `sizeof(header) + len` per
record walks the array correctly. A buffer that cannot hold the next whole record fails with
`EINVAL` rather than a partial record; an empty queue returns `WouldBlock`.
Queued bytes are the
records a full drain would return; the overrun record is one of them, because
Linux appends its pre-allocated `FS_Q_OVERFLOW` event to the queue in place of
the event it could not admit.

### Inotify event sources

Directory-entry events are reported by the VFS syscalls through the injectable
notifier in `posix_fs::notify`, and delivered by object: the hook resolves the
changed entry's parent to its pinned inode -- what Linux reaches by
walking the dentry's parent inode in `fsnotify_parent()` -- and `notify_path`
looks that object up in the shared registry, handing the event to every watch
subscribed to its mask. The subscription is re-checked under the watch-table
lock so a concurrent removal cannot queue an event for a watch that is gone, and
because the key is the object, a watched directory keeps its watches when it is
renamed and the same directory spelt two ways is one watch.
Sources wired today: creating `open`, `mkdir`, `mknod` and `symlink`/`link`
(`IN_CREATE`, plus `IN_ISDIR` for a created directory), `unlinkat`/`rmdir`
(`IN_DELETE`, plus `IN_ISDIR` for a removed directory) and `renameat`
(`IN_MOVED_FROM` and `IN_MOVED_TO`, one shared non-zero cookie, `IN_ISDIR` for a
moved directory). Writes, vectored and positioned writes, file transfers,
truncation, truncating opens and successful allocation requests report
`IN_MODIFY`. Writes and transfers report only positive progress, once per
request and before offset copyout; a later copyout fault cannot undo the
completed change. Directory watches receive the entry name, and file watches
receive a nameless event. `O_PATH | O_TRUNC` does not truncate or generate
modification events. General metadata updates and close-class events have no
source yet.

Watch registration accepts an `Arc<kvfs::VfsInode>`. The registry and each
instance's duplicate-registration index use the pinned object's address;
`WatchIdentity` is only fdinfo display data. Bind aliases therefore share watches.
Registry entries cache subscription masks and recompute the inode's aggregate
mask on additions, mask changes and removals under the registry mutex. Updates
take instance watches before registry; delivery releases registry before taking
instance watches. Object references are dropped outside the registry lock.

Content routing snapshots the dentry's actual parent, name and unlink state.
Only parents interested in the event allocate names. Special-file access/modify
events skip the parent, while object subscriptions remain eligible. Delivery
rechecks the current mask and `IN_EXCL_UNLINK` under the instance lock; namespace
events do not apply the content-event unlink filter.

A watch also ends the way Linux ends it: when the watched object is removed, the
syscalls report its identity *before* the removal, and the watches on it are
retired with `IN_DELETE_SELF` (when subscribed) and `IN_IGNORED`. An object that
is merely *moved* keeps its watches and only hears `IN_MOVE_SELF`; the object
replaced by a rename is retired. Retiring matters for more than reporting: inode
numbers are reused, so a watch that outlived its object would silently adopt the
next object to receive that number -- the same hazard a path-keyed table has with
recreated names.

The ceilings follow Linux's defaults and its *per-user* accounting: instances
and watches are charged to the creator's euid across instances by the
`inotify_limits` ledger (128 instances, 8192 watches), which also backs the
three `/proc/sys/fs/inotify/` nodes, and each instance snapshots the
16384-event queue ceiling when it is created — lowering the sysctl does not
shrink a live queue. An overflow push drops the arriving event and queues the
preallocated `wd = -1, IN_Q_OVERFLOW` record right at the overflow point,
under the queue lock, in place of it; only one overrun record is queued at a
time, and reading it re-arms the marker, so the loss is observable without a
special empty-queue read. Watch exhaustion returns `ENOSPC`.

Accounting is reservation-based. `Inotify::new` takes an instance slot from
`reserve_instance`, and `add_watch` takes a watch slot from `reserve_watch`
before inserting the entry. Each call returns a non-cloneable `Reservation`
that carries the ledger and the owning uid: the instance holds its slot for its
lifetime, each watch-table entry holds one slot, and `Drop` returns the slot
exactly once, including when an instance tears down all of its watches. A
failed insertion simply drops the reservation it had acquired, so a rejected
`add_watch` leaves neither a watch nor a usage charge behind. Rejected
reservations leave no per-uid entry, and lowering a sysctl never revokes slots
already held; the reduced ceiling applies to later reservations.

Event sourcing is the object-identity registry: the
filesystem hooks (`open(O_CREAT)`, `mkdir`, `mknod`, `symlink`, `link`,
`unlink`, `rmdir`, `rename`) report entries and self-events through the
one-shot installer into the inode-object-keyed table above, and the
kernel-generated records (`IN_IGNORED`, `IN_Q_OVERFLOW`) join the same queue;
delivery skips every lookup once `REGISTRY_NON_EMPTY` says no watch is
registered anywhere.

Epoll `TriggerMode` has Level, Edge and OneShot `{ fired }` states. OneShot
consumption sets `fired=true`; `modify` rearms by replacing configuration on the
same interest identity. Level-ready interests are deferred for the next poll;
Edge/OneShot consumption removes the current ready entry and handles rearming.
The ready scan is bounded by the queue length at entry and deduplicates keys,
so synchronous requeue cannot keep one call running indefinitely. A key contains
both fd number and weak file identity. Generation checks reject stale wakers.

`EpollFlags` accepts `EDGE_TRIGGER`(EPOLLET) and `ONESHOT`(EPOLLONESHOT), which
select `TriggerMode`, plus `WAKEUP`(EPOLLWAKEUP) and `EXCLUSIVE`(EPOLLEXCLUSIVE),
which are orthogonal to the trigger mode. WAKEUP/EXCLUSIVE are accepted but inert
for bring-up: there is no suspend path (so no wakeup-source is held) and interests
are notified individually (no exclusive-wakeup throttling). Android
`HealthLoop`/`AlarmManagerService` arm wakealarm interests with `EPOLLIN|EPOLLWAKEUP`;
accepting the bit (rather than `epoll_ctl` EINVAL) is what lets those services arm.

A failed MOD restores the previous configuration, but source registration has
already advanced the waker generation. Enabled interests are therefore queued
for a readiness check and rearm retry, waking epoll waiters without relying on
the invalidated old callback. This is a retry hint, not a fabricated file event:
consumption still checks the file. Persistent registration failure uses the
existing bounded poll-error/retry path. A previously fired OneShot stays disabled.

## Concurrency and resource lifecycle

Eventfd uses acquire loads and release/acquire fetch-update loops for its counter.
Timer settime/read take the programming mutex before the IRQ-safe inner lock.
Settime synchronously cancels before taking the inner lock, so it never waits
for a callback while owning the callback's state lock. Read/start may take a
core queue lock while holding inner state; core dispatch releases queue locks
before invoking the handler, so that direction is not inverted. The callback,
poll and gettime never acquire the programming mutex. Wake calls are outside
the inner lock; settime also drops the programming mutex before waking.

The FD owns an Arc runtime containing the timer and programming mutex.
REALTIME/BOOTTIME objects also own a persistent clock subscription and prepared
normal work. The observer accounts committed clock samples without an I/O waiter;
normal work serializes cancellation and reprogramming. Observer callbacks release
inner state before queueing work and never acquire the programming mutex.
Final FD release marks the runtime closed, unregisters, then drains delivery.
Late callbacks/work cannot rearm a closed runtime. The prepared work captures a
strong runtime reference: observer destruction in IRQ context releases its direct
runtime field before WorkHandle defers capture reclamation to task context.
This prevents final timer destruction in the clock notification IRQ path.
Registration and work storage are allocated at construction, not on clock writes.

Signalfd mask changes release the RwLock before notifying the updater's shared
signal source. Reads consume pending without a file-level broadcast. Signal queues belong to
`ksignal`, not this object. Epoll's `ctl_lock` serializes ADD/MOD/DEL including
registration failure rollback. `SpinNoPreempt` locks protect the table and
per-interest configuration; `SpinNoIrq` protects the IRQ-reachable ready queue.
Atomics track queue membership and waker generation. Registration owners are
replaced under their lock and dropped outside it to avoid nested unregister
locks. The table owns interests; ready entries, watched files and callback owner
references use weak links where specified by their structures, so expired
targets can be removed while polling.

## Decisions and limitations

Keeping backend state here allows syscall adapters to handle descriptor lookup
without creating process dependencies for each object. Stable MOD identities
prevent queued events from referring to an abandoned configuration object.
Timer deadlines preserve MONOTONIC, BOOTTIME and absolute REALTIME; relative
REALTIME uses MONOTONIC. The adapter validates signed ABI IDs and passes a `TimerFdClock` enum. Signalfd mask
filtering (including uncatchable signals) belongs to its syscall adapter. This
backend does not promise complete Linux epoll graph/cycle validation, timer
clock-change cancellation. Timerfd
teardown applies to final object ownership, not every descriptor close.

### timerfd clock changes

BOOTTIME uses `BoottimeInstant`; relative REALTIME selects MONOTONIC when armed,
while absolute REALTIME keeps `SystemTime`. Old settings are accounted in their
original domain before replacement. REALTIME/BOOTTIME files hold runtime
subscriptions from creation, independent of read/poll/epoll registration.
Observers immediately account expirations using the committed sample, then normal
work rearms the timer. A forward step past a deadline followed by a rollback does
not erase accumulated expirations. Arming identities reject delayed updates from
before the current arming. `settime` wakes only for actual expiration, without an
extra broadcast for domain changes.

### Typed timerfd clock selection

`TimerFd::new` and `new_file` accept `TimerFdClock` (Realtime, Monotonic or
Boottime). Handler state, current-time selection and absolute-deadline conversion
use this enum with exhaustive matches. The backend no longer defaults unknown
integer IDs to REALTIME. Relative REALTIME still selects a monotonic deadline.
