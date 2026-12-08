// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

use alloc::{
    string::String,
    sync::{Arc, Weak},
};
use core::{mem::MaybeUninit, task::Waker};

use char_driver::CharDevice;
use console_driver::{
    runtime::stdout_console,
    serial::{self, SerialPort},
};
use kalloc_types::{AllocFlags, KBox};
use kclass::{CharDeviceImpl, ClassDevice};
use kerrno::KResult;
use klazy::Once;
use kspin::SpinNoPreempt;
use ktime_types::TimeSpan;
use kvfs::{CharacterDeviceRegistration, DeviceId, cdev_add_named};
use kworkng::DelayedWorkHandle;

use super::{Tty, TtyKind};
use crate::port::{ProcessMode, TtyConfig, TtyRead, TtyWrite};

/// Native TTY whose I/O and input notification share one stdout connection.
pub type NTtyDriver = Tty<Arc<ConsoleConnection>, Arc<ConsoleConnection>>;

/// The native terminal's boot port and optional runtime access to that same port.
///
/// Runtime access is adopted in task context. Global console selection does not
/// redirect this established connection. The early port is kernel-lifetime;
/// retaining its runtime wrapper does not provide general hot-unplug support.
/// Without an input IRQ, the connection also owns periodic input Work submission.
pub struct ConsoleConnection {
    boot_port: Option<Arc<SerialPort>>,
    runtime: SpinNoPreempt<Option<ClassDevice<CharDeviceImpl>>>,
    input_poller: SpinNoPreempt<Option<Arc<ConsoleInputPoller>>>,
}

// Only consoles without an input IRQ need periodic backend progress. The
// input Work publishes readability; this timer never wakes file waiters.
struct ConsoleInputPoller {
    work: DelayedWorkHandle<KBox<dyn Fn() + Send + Sync>>,
}

impl ConsoleInputPoller {
    /// Requires late-init sleepable task context with normal workers available.
    /// Reserves callback storage with NOWAIT before cyclic-owner construction:
    /// native Once initialization and the caller's VT mutex must not enter reclaim.
    /// Failure releases the supplied waker without constructing or queueing work.
    fn new(input_waker: Waker) -> KResult<Arc<Self>> {
        Self::new_with_callback(
            move |weak| {
                move || {
                    if let Some(poller) = weak.upgrade() {
                        input_waker.wake_by_ref();
                        poller.queue();
                    }
                }
            },
            KBox::<_>::new_uninit_with_flags,
        )
    }

    fn new_with_callback<F>(
        build: impl FnOnce(Weak<Self>) -> F,
        reserve: impl FnOnce(AllocFlags) -> KResult<KBox<MaybeUninit<F>>>,
    ) -> KResult<Arc<Self>>
    where
        F: Fn() + Send + Sync + 'static,
    {
        let storage = reserve(AllocFlags::NOWAIT)?;
        Ok(Arc::new_cyclic(|weak: &Weak<Self>| {
            let callback: KBox<F> = KBox::write(storage, build(weak.clone()));
            let callback: KBox<dyn Fn() + Send + Sync> = callback;
            #[expect(
                clippy::expect_used,
                reason = "CG-021-no-panic-on-reachable-failure: native input Work was already \
                          prepared in sleepable context after normal-worker startup"
            )]
            let work = DelayedWorkHandle::new(callback)
                .expect("console input polling requires normal workers");
            Self { work }
        }))
    }

    fn queue(&self) {
        if let Err(error) = self.work.queue_default(TimeSpan::from_millis(10), None) {
            warn!("console input polling could not be queued: {error:?}");
        }
    }
}

impl ConsoleConnection {
    fn new() -> Self {
        Self {
            boot_port: serial::stdout_port(),
            runtime: SpinNoPreempt::new(None),
            input_poller: SpinNoPreempt::new(None),
        }
    }

    fn attach_input(&self, waker: Waker) {
        #[expect(
            clippy::expect_used,
            reason = "CG-021-no-panic-on-reachable-failure: The singleton N_TTY binds once after \
                      console IRQ initialization has installed the stdout port and prepared its \
                      input buffer"
        )]
        self.boot_port
            .as_ref()
            .expect("console input IRQ requires a stdout port")
            .attach_input_waker(waker)
            .expect("failed to connect console input notification");
    }

    fn poll_input(&self, waker: Waker) -> KResult<()> {
        self.poll_input_with(waker, ConsoleInputPoller::new)
    }

    fn poll_input_with(
        &self,
        waker: Waker,
        prepare: impl FnOnce(Waker) -> KResult<Arc<ConsoleInputPoller>>,
    ) -> KResult<()> {
        let poller = prepare(waker.clone())?;
        poller.queue();
        *self.input_poller.lock() = Some(poller);
        waker.wake_by_ref();
        Ok(())
    }

    fn try_handoff(&self) {
        if self.boot_port.is_none() || self.runtime.lock().is_some() {
            return;
        }
        // Serial publication guarantees this wrapper adopts the early stdout
        // instance. The active console is not evidence of that identity.
        let Some(handle) = stdout_console() else {
            return;
        };
        let id = handle.id();
        let mut runtime = self.runtime.lock();
        if runtime.is_none() {
            *runtime = Some(handle);
            drop(runtime);
            info!("tty: runtime stdout attached ({id:?})");
        }
    }

    fn runtime_handle(&self) -> Option<ClassDevice<CharDeviceImpl>> {
        let handle = self.runtime.lock().clone()?;
        if handle.is_available() {
            Some(handle)
        } else {
            self.fallback(&handle);
            None
        }
    }

    fn fallback(&self, failed: &ClassDevice<CharDeviceImpl>) {
        let removed = {
            let mut runtime = self.runtime.lock();
            if runtime
                .as_ref()
                .is_some_and(|current| current.id() == failed.id())
            {
                runtime.take()
            } else {
                None
            }
        };
        drop(removed);
    }

    fn read(&self, buf: &mut [u8]) -> usize {
        if let Some(handle) = self.runtime_handle() {
            match handle.read(buf) {
                Ok(count) => return count,
                Err(error) => {
                    self.fallback(&handle);
                    warn!("tty: runtime stdout read failed ({error:?}), using boot port");
                }
            }
        }
        if let Some(port) = &self.boot_port {
            port.read_data(buf)
        } else {
            khal::console::read_data(buf)
        }
    }
}

impl TtyRead for Arc<ConsoleConnection> {
    fn read(&mut self, buf: &mut [u8]) -> usize {
        let count = ConsoleConnection::read(self, buf);
        if let Some(port) = &self.boot_port {
            let dropped = port.take_input_dropped_bytes();
            if dropped != 0 {
                warn!("tty: console receive buffer dropped {dropped} input bytes");
            }
        }
        count
    }
}

impl TtyWrite for Arc<ConsoleConnection> {
    fn handles_output_processing(&self) -> bool {
        true
    }

    // Native output preserves its existing best-effort contract; reported bytes
    // do not establish a lossless transport or hardware drain guarantee.
    fn write(&self, buf: &[u8]) -> KResult<usize> {
        if let Some(handle) = self.runtime_handle() {
            match handle.write(buf) {
                Ok(_) => return Ok(buf.len()),
                Err(error) => {
                    self.fallback(&handle);
                    warn!("tty: runtime stdout write failed ({error:?}), using boot port");
                }
            }
        }
        if let Some(port) = &self.boot_port {
            port.write_data(buf);
        } else {
            khal::console::write_data(buf);
        }
        Ok(buf.len())
    }
}

/// Connects native input and adopts runtime access to the same boot stdout port.
///
/// Called in late-init task context after normal workers and device discovery.
/// No runtime candidate leaves direct boot access intact; repeated calls are
/// harmless. Input already collected before attachment receives an initial wake.
/// Returns native-terminal preparation errors; the boot console remains usable.
pub fn try_handoff_console() -> KResult<()> {
    native_tty()?.writer.try_handoff();
    Ok(())
}

static N_TTY: Once<Arc<NTtyDriver>> = Once::new();

/// Returns the native terminal, retrying initialization after preparation failure.
///
/// Requires sleepable task context after normal worker and console input setup.
/// Callback ownership uses NOWAIT because singleton initialization and callers
/// holding the VT output mutex must not enter reclaim. No notification is
/// attached on allocation failure; nested allocations remain infallible.
pub fn native_tty() -> KResult<Arc<NTtyDriver>> {
    N_TTY.try_call_once(new_n_tty).cloned()
}

fn new_n_tty() -> KResult<Arc<NTtyDriver>> {
    let has_input_irq = khal::console::interrupt_id().is_some();
    let connection = Arc::new(ConsoleConnection::new());
    let tty = Tty::new_with_flags(
        Arc::default(),
        TtyKind::Terminal,
        TtyConfig {
            reader: connection.clone(),
            writer: connection.clone(),
            process_mode: ProcessMode::Work(khal::percpu::this_cpu_id()),
        },
        None,
        kalloc_types::AllocFlags::NOWAIT,
    )?;
    #[expect(
        clippy::unwrap_used,
        reason = "CG-021-no-panic-on-reachable-failure: native TTY uses ProcessMode::Work, which \
                  always installs an input waker"
    )]
    let waker = tty.input.lock().input_waker().unwrap();
    if has_input_irq {
        connection.attach_input(waker);
    } else {
        connection.poll_input(waker)?;
    }
    Ok(tty)
}

static SERIAL_DEVICES: Once<KResult<[CharacterDeviceRegistration; 1]>> = Once::new();

/// Registers the native serial console as the Linux `ttyS0` alias (major 4,
/// minor 64), returning its cdev-owned identity so devfs can publish
/// `/dev/ttyS0`.
///
/// Android passes `console=ttyS0` and its init/console service opens
/// `/dev/ttyS0`; `/dev/console` (major 5, minor 1) already reaches this same
/// native terminal, but the `ttyS0` node is the name userspace expects. The
/// alias shares the native terminal object, so it carries the same serial
/// input/output, session and line discipline — not a second hardware port.
///
/// Requires sleepable task context (devfs mount). Initialization is cached;
/// registration conflicts propagate from KVFS.
///
/// # Errors
/// Propagates native-terminal preparation failure and cdev registration errors.
pub fn register_fixed_serial_devices() -> KResult<[CharacterDeviceRegistration; 1]> {
    SERIAL_DEVICES
        .call_once(|| {
            let console = native_tty()?;
            let reg = cdev_add_named(
                DeviceId::new(4, 64),
                String::from("ttyS0"),
                String::from("tty"),
                console,
            )?;
            info!("ttyS0: native serial console registered as 4:64");
            Ok([reg])
        })
        .clone()
}

unittest::path_mod_test!(tests, "../../ut-tests/tty_ntty.rs");
