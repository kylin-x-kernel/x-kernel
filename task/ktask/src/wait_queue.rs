// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Blocking wait queue built on event listeners and timers.

use event_listener::{Event, listener};
#[cfg(unittest)]
use kalloc_types::KBox;
use khal::time::monotonic_time;
use ktime_types::TimeSpan;

use crate::future::{block_on, timeout_at};

unittest::path_mod_test!(tests, "../ut-tests/wait_queue.rs");

/// A queue to store sleeping tasks.
///
/// # Examples
///
/// ```
/// use core::sync::atomic::{AtomicU32, Ordering};
///
/// use ktask::WaitQueue;
///
/// static VALUE: AtomicU32 = AtomicU32::new(0);
/// static WQ: WaitQueue = WaitQueue::new();
///
/// ktask::init_scheduler();
/// // spawn a new task that updates `VALUE` and notifies the main task
/// ktask::spawn(|| {
///     assert_eq!(VALUE.load(Ordering::Acquire), 0);
///     VALUE.fetch_add(1, Ordering::Release);
///     WQ.notify_one(true); // wake up the main task
/// });
///
/// WQ.wait(); // block until `notify()` is called
/// assert_eq!(VALUE.load(Ordering::Acquire), 1);
/// ```
pub struct WaitQueue {
    event: Event,
    #[cfg(unittest)]
    on_wait_until_registered: Option<KBox<dyn Fn() + Send + Sync>>,
}

impl Default for WaitQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl WaitQueue {
    /// Creates an empty wait queue.
    pub const fn new() -> Self {
        Self {
            event: Event::new(),
            #[cfg(unittest)]
            on_wait_until_registered: None,
        }
    }

    /// Installs a test hook on this queue. Each pending `wait_until` calls it
    /// after registering its listener and rechecking the predicate, with no
    /// queue lock held. A notification during the hook reaches that listener.
    #[cfg(unittest)]
    pub fn on_wait_until_registered_for_test(&mut self, hook: KBox<dyn Fn() + Send + Sync>) {
        self.on_wait_until_registered = Some(hook);
    }

    /// Blocks the current task and put it into the wait queue, until other task
    /// notifies it.
    pub fn wait(&self) {
        listener!(self.event => listener);
        block_on(listener)
    }

    /// Blocks the current task and put it into the wait queue, until the given
    /// `condition` becomes true.
    ///
    /// Note that even other tasks notify this task, it will not wake up until
    /// the condition becomes true.
    pub fn wait_until<F>(&self, mut condition: F)
    where
        F: FnMut() -> bool,
    {
        block_on(async {
            loop {
                if condition() {
                    break;
                }
                listener!(self.event => listener);
                if condition() {
                    break;
                }
                #[cfg(unittest)]
                if let Some(hook) = &self.on_wait_until_registered {
                    hook();
                }
                listener.await;
            }
        });
    }

    /// Blocks until `condition` becomes true or a fatal signal is pending.
    ///
    /// Like [`Self::wait_until`], but a pending `SIGKILL` / `exit_group` ends
    /// the wait (Linux `wait_event_killable`). Returns `true` if the wait ended
    /// because a fatal signal is pending, `false` if the condition became true.
    ///
    /// The wait is interruptible at the scheduler level so the signal-zap path
    /// (`ktask::signal_task`) actually wakes the parked listener; a non-fatal
    /// interrupt is consumed and the wait resumes, leaving the signal pending
    /// for userspace delivery (killable, not interruptible, semantics). The
    /// caller must still recheck its own predicate after a `false` return.
    pub fn wait_until_killable<F>(&self, mut condition: F) -> bool
    where
        F: FnMut() -> bool,
    {
        loop {
            if condition() {
                return false;
            }
            if crate::current_fatal_signal_pending() {
                return true;
            }
            let outcome = crate::future::block_on_interruptible(async {
                listener!(self.event => listener);
                if condition() {
                    return false;
                }
                if crate::current_fatal_signal_pending() {
                    return true;
                }
                #[cfg(unittest)]
                if let Some(hook) = &self.on_wait_until_registered {
                    hook();
                }
                listener.await;
                false
            });
            match outcome {
                Ok(killed) => {
                    if killed {
                        return true;
                    }
                    // Condition ready or event-woken: recheck at the loop top.
                }
                Err(_) => {
                    // A signal interrupted the wait. Only a fatal signal ends
                    // it; otherwise resume waiting (signal stays pending).
                    if crate::current_fatal_signal_pending() {
                        return true;
                    }
                }
            }
        }
    }

    /// Blocks the current task and put it into the wait queue, until other tasks
    /// notify it, or the given duration has elapsed.
    pub fn wait_timeout(&self, dur: TimeSpan) -> bool {
        let deadline = monotonic_time() + dur;
        block_on(async {
            listener!(self.event => listener);
            timeout_at(Some(deadline), listener).await.is_err()
        })
    }

    /// Blocks the current task and put it into the wait queue, until the given
    /// `condition` becomes true, or the given duration has elapsed.
    ///
    /// Note that even other tasks notify this task, it will not wake up until
    /// the above conditions are met.
    pub fn wait_timeout_until<F>(&self, dur: TimeSpan, mut condition: F) -> bool
    where
        F: FnMut() -> bool,
    {
        let deadline = monotonic_time() + dur;
        block_on(async {
            loop {
                if condition() {
                    return false;
                }
                if monotonic_time() >= deadline {
                    return true;
                }
                listener!(self.event => listener);
                // ACK may arrive between the first check and listener registration.
                if condition() {
                    return false;
                }
                // Notification and timeout both resume the loop, which rechecks the deadline.
                let _ = timeout_at(Some(deadline), listener).await;
            }
        })
    }

    /// Wakes up one task in the wait queue, usually the first one.
    /// This function should not be called in a loop, use `notify_many` instead.
    ///
    /// If `resched` is true, the current task will yield.
    pub fn notify_one(&self, resched: bool) -> bool {
        self.notify_many(1, resched) == 1
    }

    /// Wakes up to `count` tasks in the wait queue.
    ///
    /// If `resched` is true, the current task will yield.
    pub fn notify_many(&self, count: usize, resched: bool) -> usize {
        let n = self.event.notify(count);
        if resched {
            crate::yield_now();
        }
        n
    }

    /// Wakes all tasks in the wait queue.
    ///
    /// If `resched` is true, the current task will yield.
    pub fn notify_all(&self, resched: bool) {
        self.notify_many(usize::MAX, resched);
    }
}
