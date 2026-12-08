// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

use alloc::{sync::Arc, vec::Vec};
use core::{future::poll_fn, task::Poll};

use kerrno::KError;
use kpoll::{IoEvents, PollRegistrations, Pollable};
use ktask::future::block_on;
use kvfs::DeviceFileOps;
use unittest::def_test;

use super::{Tty, TtyKind, pty::create_pty_pair};
use crate::port::{ProcessMode, TtyConfig, TtyRead, TtyWrite};

#[derive(Clone)]
struct EmptyIo;

impl TtyRead for EmptyIo {
    fn read(&mut self, _buf: &mut [u8]) -> usize {
        0
    }
}

impl TtyWrite for EmptyIo {
    fn write(&self, buf: &[u8]) -> kerrno::KResult<usize> {
        Ok(buf.len())
    }
}

#[def_test(user, serial)]
fn pty_master_cannot_become_controlling_terminal() {
    let (master, _) = create_pty_pair().unwrap();
    let process = kprocess::current_user_process();

    assert_eq!(master.bind_to(&process), Err(KError::NotATty));
}

#[def_test(user, serial)]
fn master_identity_does_not_depend_on_input_processing() {
    let master = Tty::new(
        Arc::default(),
        TtyKind::PtyMaster,
        TtyConfig {
            reader: EmptyIo,
            writer: EmptyIo,
            process_mode: ProcessMode::Manual,
        },
    )
    .unwrap();
    let process = kprocess::current_user_process();
    assert_eq!(master.bind_to(&process), Err(KError::NotATty));
}

/// One-shot serial source delivering a fixed byte script, then nothing.
struct ScriptedReader {
    bytes: Vec<u8>,
}

impl TtyRead for ScriptedReader {
    fn read(&mut self, buf: &mut [u8]) -> usize {
        let count = buf.len().min(self.bytes.len());
        for (destination, byte) in buf[..count].iter_mut().zip(self.bytes.drain(..count)) {
            *destination = byte;
        }
        count
    }
}

/// Regression for the Android root-console input stall: init (PID 1) owns the
/// serial terminal's session and foreground group, so the console service —
/// which runs in its own session and cannot acquire the terminal — used to be
/// treated as a background job and its reads blocked forever while the line
/// discipline kept echoing. Linux `job_control()` restricts reads only inside
/// the terminal's controlling session, so a foreign-session reader must get
/// both poll IN readiness and the cooked line.
#[def_test(user, serial)]
fn foreign_session_foreground_still_delivers_console_input() {
    let tty = Tty::new(
        Arc::default(),
        TtyKind::Terminal,
        TtyConfig {
            reader: ScriptedReader {
                bytes: b"id\n".to_vec(),
            },
            writer: EmptyIo,
            process_mode: ProcessMode::Work(khal::percpu::this_cpu_id()),
        },
    )
    .unwrap();
    let (work, input_waker) = {
        let input = tty.input.lock();
        (input.input_work().unwrap(), input.input_waker().unwrap())
    };

    // The terminal belongs to another session's foreground group, exactly as
    // when init bound /dev/ttyS0 before the console service opened it.
    let owner_group = kprocess::ProcessGroup::new_isolated_for_test();
    let owner_session = owner_group.session();
    let job_control = &tty.terminal.job_control;
    assert!(job_control.ensure_session(&owner_session).unwrap());
    job_control.set_foreground(&owner_group).unwrap();
    assert!(job_control.can_current_read());

    // No line has been processed yet: the reader must not see IN.
    assert!(!Pollable::poll(&*tty).contains(IoEvents::IN));

    // RX arrives; the input work publishes the canonical line and wakes the
    // registered IN waiter even though the reader is outside the owning session.
    input_waker.wake_by_ref();
    let mut registrations = PollRegistrations::new();
    block_on(poll_fn(|cx| {
        let mut context = registrations.context(cx);
        Pollable::register(&*tty, &mut context, IoEvents::IN).unwrap();
        drop(context);
        if Pollable::poll(&*tty).contains(IoEvents::IN) {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }));
    drop(registrations);

    let root = kprocess::current_fs_context().lock().root().clone();
    let file = kvfs::dentry_open(root, 0, kprocess::current_cred()).unwrap();
    let mut bytes = [0; 16];
    assert_eq!(DeviceFileOps::read(&*tty, &file, &mut bytes, 0), Ok(3));
    assert_eq!(&bytes[..3], b"id\n");

    assert!(job_control.clear_session_if_matches(&owner_session));
    work.shutdown();
}
