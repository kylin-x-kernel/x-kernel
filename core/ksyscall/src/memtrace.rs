// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Boot-time heap-growth diagnostic (`xkernel.memtrace=1`).
//!
//! Long Android boots accumulate kernel heap until `kalloc` OOMs. This module
//! spawns a periodic monitor that prints the byte-allocator usage split by
//! [`kalloc::UsageKind`] together with live process/task counts, so the growing
//! category (Rust heap structures, user virtual memory, page cache, page
//! tables, DMA) can be identified without per-allocation backtrace tracking.
//!
//! Diagnostic-only: gated off by default, the monitor never returns but only
//! sleeps and prints, and it touches no subsystem state beyond read-only
//! snapshots. The one exception is `xkernel.schedtrace=1`, which arms the
//! `ktracing` sched_wakeup/sched_switch tracepoints so the stall snapshot ends
//! with the recent wake/switch history (read-only ring capture per event).

use alloc::{string::String, vec::Vec};

use ktime_types::TimeSpan;

/// Sampling period: coarse enough to stay out of the boot hot path, fine enough
/// to localize the growth window before OOM.
const PERIOD: TimeSpan = TimeSpan::from_secs(10);

/// Honors the `xkernel.memtrace=1` boot parameter; absent/other values disable.
fn memtrace_enabled() -> bool {
    khal::cmdline()
        .unwrap_or("")
        .split_ascii_whitespace()
        .any(|arg| arg == "xkernel.memtrace=1")
}

/// Honors the `xkernel.schedtrace=1` boot parameter; absent/other values disable.
fn schedtrace_enabled() -> bool {
    khal::cmdline()
        .unwrap_or("")
        .split_ascii_whitespace()
        .any(|arg| arg == "xkernel.schedtrace=1")
}

/// Arms the `sched_wakeup`/`sched_switch` tracepoints when `xkernel.schedtrace=1`.
///
/// Must run in sleepable task context after runtime kernel mapping admission:
/// enabling an event patches kernel text through the address-space mutex
/// (`ktracing::write_event_enable`). Called at the top of the spawned
/// snapshot/monitor tasks, so recording starts before Android userspace boot
/// and the bounded ring holds the wake/switch history leading into the stall.
fn enable_sched_trace() {
    if !schedtrace_enabled() {
        return;
    }
    for event in ["sched_wakeup", "sched_switch"] {
        if !ktracing::write_event_enable("sched", event, b"1") {
            kprintln!("[sched] failed to enable sched/{event} tracepoint");
        }
    }
}

/// One-shot sched wake/switch history dump for the stall snapshot.
///
/// The bounded recent-event ring lets the lock-holder diagnosis distinguish the three
/// wake failure classes directly: no `sched_wakeup` for the holder (nobody woke
/// it), a wakeup without a following `sched_switch` into it (woke but never ran),
/// or a switch-in followed by another park without progress (lost/repeated wake).
/// Each line is prefixed `[sched]` so the snapshot log is greppable as one block.
fn dump_sched_trace() {
    if !schedtrace_enabled() {
        kprintln!("[sched] history disabled (add xkernel.schedtrace=1 to record wake/switch)");
        return;
    }
    let stats = ktracing::trace_capture_stats();
    kprintln!(
        "[sched] wake/switch history: retained={} overwritten={} oversized={} uninitialized={}",
        stats.retained_records,
        stats.overwritten_records,
        stats.oversized_records,
        stats.uninitialized_records
    );
    for line in ktracing::dump_trace_records().lines() {
        kprintln!("[sched] {line}");
    }
}

/// Spawns the heap monitor when enabled. Runs in late-init task context.
#[macros::register_init]
fn register_memtrace() {
    let cmd = khal::cmdline().unwrap_or("");
    let snaponly = cmd
        .split_ascii_whitespace()
        .any(|a| a == "xkernel.snaponly=1");
    if snaponly {
        // G56 lightweight one-shot: a single ktask sleeps to the snapat window,
        // dumps the full task-stack + futex owner chain once, then exits. No
        // periodic monitor loop runs, so the boot reaches the persistent PMS
        // deadlock unperturbed (no Watchdog overhead) and the heavy contention
        // is present at snapshot time.
        let snapat: u32 = cmd
            .split_ascii_whitespace()
            .find_map(|a| a.strip_prefix("xkernel.snapat="))
            .and_then(|v| v.parse().ok())
            .unwrap_or(40);
        ktask::spawn_with_name(move || snapshot_oneshot(snapat), String::from("ksnaponly"));
        return;
    }
    if !memtrace_enabled() {
        return;
    }
    ktask::spawn_with_name(monitor_loop, String::from("kmemtrace"));
}

/// G56 one-shot snapshot ktask: sleep to `snapat`*10s guest, dump the full
/// task-stack + binder census + futex PI/waiters/live-words/owner window + ART
/// thread map + monitor identity (park vs fat-monitor vs native, with the guarded
/// object's class descriptor) + sched wake/switch history once, then exit (no
/// 持续 overhead).
fn snapshot_oneshot(snapat: u32) {
    // Arm sched wake/switch recording before the sleep window so the ring holds
    // the history leading into the stall, not just events after the snapshot.
    enable_sched_trace();
    for _ in 0..snapat {
        ktask::sleep(TimeSpan::from_secs(10));
    }
    ktask::trigger_task_snapshot("g54-oneshot");
    kbinder::device::dump_pending();
    kfutex::global_table().dump_pi();
    kfutex::global_table().dump_waiters();
    dump_futex_live_words();
    dump_futex_owners();
    dump_monitor_identity();
    dump_sched_trace();
}

/// Periodic read-only heap/usage snapshot; never returns.
/// Parses the G43 hardware watchpoint cmdline gates and configures kcpu.
///
/// `xkernel.g43wp=1` arms DR0; `g43wp_off` overrides the slot offset (default
/// 0x9e8 = `held_mutexes[72]`); `g43wp_fs` targets one thread's `FS_BASE` (0 = any).
#[cfg(target_arch = "x86_64")]
/// Arms the lock-free allocation-site profiler from the cmdline gate.
fn configure_allocprof() {
    let allocprof = khal::cmdline()
        .unwrap_or("")
        .split_ascii_whitespace()
        .any(|arg| arg == "xkernel.allocprof=1");
    kalloc::allocprof_set_enabled(allocprof);
}

fn configure_g43wp() {
    let cmd = khal::cmdline().unwrap_or("");
    let wp = cmd
        .split_ascii_whitespace()
        .any(|arg| arg == "xkernel.g43wp=1");
    let off = cmd
        .split_ascii_whitespace()
        .find_map(|arg| arg.strip_prefix("xkernel.g43wp_off="))
        .and_then(|v| u64::from_str_radix(v.trim_start_matches("0x"), 16).ok())
        .unwrap_or(0x9e8);
    let target_fs = cmd
        .split_ascii_whitespace()
        .find_map(|arg| arg.strip_prefix("xkernel.g43wp_fs="))
        .and_then(|v| u64::from_str_radix(v.trim_start_matches("0x"), 16).ok())
        .unwrap_or(0);
    kcpu::g43wp::configure(wp, off, target_fs);
    let mut exec = [0u64; 4];
    if let Some(list) = cmd
        .split_ascii_whitespace()
        .find_map(|arg| arg.strip_prefix("xkernel.g43wp_exec="))
    {
        for (slot, part) in exec.iter_mut().zip(list.split(',')) {
            *slot = u64::from_str_radix(part.trim_start_matches("0x"), 16).unwrap_or(0);
        }
    }
    kcpu::g43wp::configure_exec(&exec);
    let mut exec_off = [0u64; 4];
    if let Some(list) = cmd
        .split_ascii_whitespace()
        .find_map(|arg| arg.strip_prefix("xkernel.g43wp_exec_off="))
    {
        for (slot, part) in exec_off.iter_mut().zip(list.split(',')) {
            *slot = u64::from_str_radix(part.trim_start_matches("0x"), 16).unwrap_or(0);
        }
    }
    kcpu::g43wp::configure_exec_off(&exec_off);
    let tf = cmd
        .split_ascii_whitespace()
        .any(|arg| arg == "xkernel.g43tf=1");
    kcpu::g43wp::configure_tf(tf);
    let tf_rip = cmd
        .split_ascii_whitespace()
        .find_map(|a| a.strip_prefix("xkernel.g43tf_rip="))
        .and_then(|v| u64::from_str_radix(v.trim_start_matches("0x"), 16).ok())
        .unwrap_or(0);
    kcpu::g43wp::configure_tf_rip(tf_rip);
    let deref = cmd
        .split_ascii_whitespace()
        .any(|arg| arg == "xkernel.g43wp_deref=1");
    kcpu::g43wp::configure_deref(deref);
    let add = cmd
        .split_ascii_whitespace()
        .find_map(|a| a.strip_prefix("xkernel.g43wp_add="))
        .and_then(|v| u64::from_str_radix(v.trim_start_matches("0x"), 16).ok())
        .unwrap_or(0);
    kcpu::g43wp::configure_add(add);
    let comb = cmd
        .split_ascii_whitespace()
        .any(|arg| arg == "xkernel.g43wp_comb=1");
    kcpu::g43wp::configure_comb(comb);
}

fn monitor_loop() {
    // Arm sched wake/switch recording early (same gate as the snaponly path).
    enable_sched_trace();
    // Arm the lock-free allocation-site profiler when requested. kalloc cannot
    // read the cmdline itself (khal dependency cycle), so parse it here.
    configure_allocprof();
    // G42 stall diagnosis: periodically dump every task's kernel backtrace so
    // a silent system_server (Watchdog not firing) can be localized to the
    // exact blocking syscall. Gated by `xkernel.g42snap=1`; no-op otherwise.
    let g42snap = khal::cmdline()
        .unwrap_or("")
        .split_ascii_whitespace()
        .any(|arg| arg == "xkernel.g42snap=1");
    // G42 binder reply-stall diagnosis: dump pending sync callers + targets.
    let bindertrace = khal::cmdline()
        .unwrap_or("")
        .split_ascii_whitespace()
        .any(|arg| arg == "xkernel.bindertrace=1");
    // G43 binder delivery hop logging: distinguish a userspace handler stall
    // (DELIVER logged, no TARGET_REPLY) from a kernel delivery/wake loss (no
    // DELIVER). Wired to kbinder so the txn38297 getService stall is localized.
    let binderdeliver = khal::cmdline()
        .unwrap_or("")
        .split_ascii_whitespace()
        .any(|arg| arg == "xkernel.binderdeliver=1");
    kbinder::device::set_binderdeliver(binderdeliver);
    // G45 PI-futex stall diagnosis: dump every PI lock's owner + waiter TIDs so
    // a stuck monitor (owner idle/runnable vs blocked on a waiter) is visible.
    let pitrace = khal::cmdline()
        .unwrap_or("")
        .split_ascii_whitespace()
        .any(|arg| arg == "xkernel.pitrace=1");
    // G53 regular-futex stall diagnosis: dump queued (non-PI) waiters' TID+uaddr
    // so a system_server main thread blocked on a Java monitor can be correlated
    // with the monitor owner. Gated by `xkernel.futextrace=1`.
    let futextrace = khal::cmdline()
        .unwrap_or("")
        .split_ascii_whitespace()
        .any(|arg| arg == "xkernel.futextrace=1");
    // G54 folio read-token leak diagnosis: periodically dump read-ownership
    // parts alive >1s so a leaked FolioReadPart that keeps a folio locked after
    // its bio retired is localized even before a waiter stalls >3s. Gated by
    // `xkernel.foliotrace=1`; no-op otherwise.
    let foliotrace = khal::cmdline()
        .unwrap_or("")
        .split_ascii_whitespace()
        .any(|arg| arg == "xkernel.foliotrace=1");
    // G54 one-shot stall snapshot: `xkernel.snapat=N` triggers a single full
    // task-stack dump at sample N (N*10s guest), then never again. Minimal
    // overhead (one dump) so the boot reaches the late stall window unperturbed,
    // unlike periodic g42snap which slows boot enough to open a different stall.
    let snapat: u32 = khal::cmdline()
        .unwrap_or("")
        .split_ascii_whitespace()
        .find_map(|arg| arg.strip_prefix("xkernel.snapat="))
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut snap_done = false;
    let mut samples: u32 = 0;
    // G43 hardware write-watchpoint on the ART held_mutexes[72] slot. kcpu cannot
    // read the cmdline (khal dependency cycle), so parse and configure it here.
    #[cfg(target_arch = "x86_64")]
    configure_g43wp();
    loop {
        ktask::sleep(PERIOD);
        samples = samples.wrapping_add(1);
        if snapat > 0 && !snap_done && samples >= snapat {
            snap_done = true;
            ktask::trigger_task_snapshot("g54-oneshot");
            kbinder::device::dump_pending();
            // G55: correlate the Java-monitor owner chain with the task stacks
            // in the same unperturbed one-shot window (PI owners + queued
            // non-PI waiters' tid/uaddr).
            kfutex::global_table().dump_pi();
            kfutex::global_table().dump_waiters();
            dump_futex_live_words();
            if khal::cmdline()
                .unwrap_or("")
                .split_ascii_whitespace()
                .any(|arg| arg == "xkernel.futexowner=1")
            {
                dump_futex_owners();
            }
            dump_monitor_identity();
            dump_sched_trace();
        }
        if g42snap && samples.is_multiple_of(2) {
            ktask::trigger_task_snapshot("g42-stall");
        }
        if bindertrace {
            kbinder::device::dump_pending();
        }
        if pitrace {
            kfutex::global_table().dump_pi();
        }
        if futextrace {
            kfutex::global_table().dump_waiters();
        }
        if foliotrace {
            pagecache::diag::dump_stale_read_parts(1_000_000_000);
        }
        #[cfg(target_arch = "x86_64")]
        if samples.is_multiple_of(4) {
            kcpu::g43wp::dump();
        }
        let alloc = kalloc::global_allocator();
        let used = alloc.used_bytes();
        let avail = alloc.available_bytes();
        let usage = alloc.usages();
        let mib = |bytes: usize| bytes >> 20;
        let processes = kprocess::system_view::process_count();
        let tasks = kprocess::system_view::task_snapshot().len();
        let mmspaces = memspace::live_mmspace_count();
        let vmas = memspace::live_vma_count();
        let free_pages_mib = (alloc.available_pages() * 4096) >> 20;
        kprintln!(
            "[memtrace] heap used={}MiB avail={}MiB freepages={}MiB | rustheap={} virtmem={} \
             pagecache={} pagetable={} dma={} global={} MiB | procs={} tasks={} mmspaces={} \
             vmas={}",
            mib(used),
            mib(avail),
            free_pages_mib,
            mib(usage.get(kalloc::UsageKind::RustHeap)),
            mib(usage.get(kalloc::UsageKind::VirtMem)),
            mib(usage.get(kalloc::UsageKind::PageCache)),
            mib(usage.get(kalloc::UsageKind::PageTable)),
            mib(usage.get(kalloc::UsageKind::Dma)),
            mib(usage.get(kalloc::UsageKind::Global)),
            processes,
            tasks,
            mmspaces,
            vmas,
        );
        // Live Rust-heap bytes by allocation size class (relaxed-atomic
        // histogram, no tracking lock): identifies the object size that
        // dominates the growth without perturbing the boot.
        let hist = kalloc::size_histogram();
        let mut line = alloc::string::String::from("[memtrace] sizeclass KiB:");
        for (min_bytes, live) in hist {
            if live > 0 {
                line.push_str(&alloc::format!(" {}={}", min_bytes, live >> 10));
            }
        }
        kprintln!("{line}");
        // Hottest sampled allocation sites (raw IPs for host addr2line). Names
        // the churning subsystem behind the 128 B / 2048 B heap growth.
        kalloc::allocprof_dump();
    }
}

/// G55 lost-wake probe: for every queued regular-futex waiter, read the live
/// user word through the waiter's own address space and compare it with the
/// value the waiter expects. A waiter still queued while its word already
/// differs from `expected` should have been woken (or returned `EAGAIN` at
/// enqueue) — that mismatch is a lost FUTEX_WAKE. A waiter whose word still
/// equals `expected` is genuinely waiting for an owner that has not released.
fn dump_futex_live_words() {
    for (tid, uaddr, expected) in kfutex::global_table().queued_waiter_diag() {
        if tid == 0 {
            continue;
        }
        let word = read_waiter_word(tid as u32, uaddr);
        match word {
            Some(current) => {
                let stale = current != expected;
                kprintln!(
                    "[futexword] tid={tid} uaddr={uaddr:#x} expected={expected:#x} \
                     current={current:#x} {}",
                    if stale {
                        "STALE-LOST-WAKE"
                    } else {
                        "waiting-owner"
                    }
                );
            }
            None => {
                kprintln!(
                    "[futexword] tid={tid} uaddr={uaddr:#x} expected={expected:#x} unreadable"
                );
            }
        }
    }
}

/// Reads a 32-bit user word from the address space of the task named by `tid`.
/// Returns `None` if the task is gone or the word is not currently mapped.
fn read_waiter_word(tid: u32, uaddr: usize) -> Option<u32> {
    use kprocess::AsThread;
    let task = kprocess::task_by_tid(tid).ok()?;
    let thread = task.try_as_thread()?;
    let process = thread.process();
    let aspace = process.address_space().ok()?;
    let mm = aspace.lock();
    let mut buf = [0u8; 4];
    mm.read(memaddr::VirtAddr::from(uaddr), &mut buf).ok()?;
    Some(u32::from_le_bytes(buf))
}

/// G56 monitor-owner probe: for each distinct contended futex word, dump a
/// window of the owning userspace object so the ART thin-lock owner TID
/// (`word >> 2`) or the fat-monitor / AQS `exclusiveOwnerThread` slot can be
/// decoded offline. A waiter parked with `current == expected` is held by an
/// owner that has not released; the nearby words name that owner so the Java
/// monitor contention chain (system_server PMS/AMS lock) can be traced to the
/// thread that holds the lock while blocked elsewhere.
fn dump_futex_owners() {
    use kprocess::AsThread;
    let mut seen: alloc::vec::Vec<usize> = alloc::vec::Vec::new();
    for (tid, uaddr, _expected) in kfutex::global_table().queued_waiter_diag() {
        if tid == 0 || seen.contains(&uaddr) {
            continue;
        }
        seen.push(uaddr);
        let Ok(task) = kprocess::task_by_tid(tid as u32) else {
            continue;
        };
        let Some(thread) = task.try_as_thread() else {
            continue;
        };
        let process = thread.process();
        let Ok(aspace) = process.address_space() else {
            continue;
        };
        let mm = aspace.lock();
        // Read [uaddr-32, uaddr+64) as 32-bit little-endian words.
        let start = uaddr.saturating_sub(32);
        let mut buf = [0u8; 96];
        if mm.read(memaddr::VirtAddr::from(start), &mut buf).is_err() {
            continue;
        }
        let mut line = alloc::format!("[futexowner] uaddr={uaddr:#x} tid={tid} words:");
        for (i, chunk) in buf.chunks_exact(4).enumerate() {
            let w = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            let off = (i as isize) * 4 - 32;
            line.push_str(&alloc::format!(" {off:+}={w:#x}"));
        }
        kprintln!("{line}");
    }
    dump_art_thread_map();
}

/// G56 ART thin-lock owner map: each user thread's saved FS_BASE (ptrace regs
/// slot 21, published per trap under `xkernel.ptrace_regs=1`) points at the
/// bionic TLS; `*(fs_base+0x38)` is the ART `Thread*`. `Thread+8` is
/// `thin_lock_thread_id` and `Thread+12` is the OS tid (art/runtime/thread.h
/// tls32_ layout). Dumping these lets a contended thin lock's owner id (lock
/// word & 0xFFFF) be mapped to the OS tid that holds it while blocked elsewhere.
fn dump_art_thread_map() {
    use kprocess::AsThread;
    // Wide range: system_server main can be tid ~700+ and workers span 300..900.
    for tid in 1u32..1500 {
        let Ok(task) = kprocess::task_by_tid(tid) else {
            continue;
        };
        let Some(thread) = task.try_as_thread() else {
            continue;
        };
        let Some(fs_base) = posix_process::g43inv::fs_base_for_tid(tid) else {
            continue;
        };
        let fs_base = fs_base as usize;
        if fs_base == 0 {
            continue;
        }
        let process = thread.process();
        let Ok(aspace) = process.address_space() else {
            continue;
        };
        let mm = aspace.lock();
        let rd32 = |addr: usize| -> Option<u32> {
            let mut b = [0u8; 4];
            mm.read(memaddr::VirtAddr::from(addr), &mut b).ok()?;
            Some(u32::from_le_bytes(b))
        };
        let rd64 = |addr: usize| -> Option<u64> {
            Some((rd32(addr)? as u64) | ((rd32(addr.wrapping_add(4))? as u64) << 32))
        };
        let Some(art_thread) = rd64(fs_base.wrapping_add(0x38)) else {
            continue;
        };
        let thin_id = rd32(art_thread.wrapping_add(8) as usize).unwrap_or(0);
        let art_tid = rd32(art_thread.wrapping_add(12) as usize).unwrap_or(0);
        // Sanity: a real ART Thread* is a canonical heap pointer (not a stack
        // address 0x7fffffffe0xx) and thin_lock_thread_id is a small monotonic id.
        // Garbage here means the recorded fs_base was not this thread's TLS base.
        let plausible = (0x1000_0000..0x7fff_0000_0000).contains(&art_thread)
            && thin_id < 100_000
            && art_tid == tid;
        kprintln!(
            "[artthread] tid={tid} thin_lock_id={thin_id} art_tid={art_tid} fs_base={fs_base:#x} \
             art_thread={art_thread:#x} ok={plausible}"
        );
    }
    dump_user_stacks();
}

/// G43 boot-task locator: dump each parked futex waiter's userspace stack
/// return addresses (words in the executable high-canonical range). The main
/// thread's stack holds the SystemServer boot-task call chain that created the
/// CompletableFuture it is parked on; resolving these oat code addresses offline
/// (addr2line / oat methods_offsets reverse lookup) names the deadlocking boot
/// task method to patch out.
fn dump_user_stacks() {
    use kprocess::AsThread;
    let mut done = 0;
    for (tid, _uaddr, _expected) in kfutex::global_table().queued_waiter_diag() {
        if tid == 0 || done >= 12 {
            continue;
        }
        let Ok(task) = kprocess::task_by_tid(tid as u32) else {
            continue;
        };
        let Some(thread) = task.try_as_thread() else {
            continue;
        };
        if dump_one_userstack(tid as u32, thread, "userstack") {
            done += 1;
        }
    }
    dump_owner_stacks();
}

/// Dumps one thread's userspace stack return addresses (executable high-canonical
/// words). Returns true if a non-empty stack was printed. Used for both futex
/// waiters and resolved ART monitor owners (which may be epoll/binder-blocked, not
/// futex waiters, so the futex-only pass above would miss them).
///
/// The RSP comes from the thread's retained ptrace register snapshot, published
/// per trap under `xkernel.ptrace_regs=1` or `xkernel.snaponly=1`. For a blocked
/// thread the last trap is its blocking syscall entry, so the snapshot RSP is
/// the live user stack at block time (not a stale sample).
fn dump_one_userstack(tid: u32, thread: &kprocess::Thread, tag: &str) -> bool {
    let Some(regs) = thread.ptrace_regs() else {
        return false;
    };
    let rsp = regs[kprocess::REG_RSP] as usize;
    if rsp < 0x7000_0000_0000 {
        return false;
    }
    let process = thread.process();
    let Ok(aspace) = process.address_space() else {
        return false;
    };
    // Scan [rsp, rsp+32KiB) page-granular with fault resolution. The no-fault
    // `MmSpace::read` fails on any non-present page, and a blocked/idle thread's
    // stack pages may be reclaimed or never demand-populated; a single read also
    // straddles pages when RSP is unaligned, so one missing page used to abort the
    // whole scan. The snapshot ktask is sleepable: resolve each missing page
    // (READ) and keep scanning the pages that do read.
    //
    // 32KiB (not 4KiB) reaches the Java boot-task caller frames: the deepest
    // libart native frames (binder/futex/Looper.loop) sit just above RSP, while
    // the services.odex `startOtherServices -> systemReady -> binder call` chain
    // is 8-16KiB higher. The scan is clamped to the user canonical boundary so a
    // main-thread RSP near the stack top never reads into kernel addresses.
    const SCAN_BYTES: usize = 32 * 1024;
    const USER_LIMIT: usize = 0x8000_0000_0000;
    let scan_end = rsp.saturating_add(SCAN_BYTES).min(USER_LIMIT);
    let mut buf = alloc::vec![0u8; scan_end - rsp];
    let mut got_any = false;
    let mut off = 0;
    while off < buf.len() {
        let addr = rsp + off;
        let len = (buf.len() - off).min(0x1000 - (addr & 0xfff));
        if read_user_slice(&aspace, addr, &mut buf[off..off + len]) {
            got_any = true;
        }
        off += len;
    }
    if !got_any {
        return false;
    }
    let mut line = alloc::format!("[{tag}] tid={tid} rsp={rsp:#x} ret:");
    let mut n = 0;
    for chunk in buf.chunks_exact(8) {
        let w = u64::from_le_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
        ]);
        // Executable high-canonical userspace code addresses (oat/libart).
        if (0x7000_0000_0000..0x8000_0000_0000).contains(&w) {
            line.push_str(&alloc::format!(" {w:#x}"));
            n += 1;
            if n >= 200 {
                break;
            }
        }
    }
    if n > 0 {
        kprintln!("{line}");
        true
    } else {
        false
    }
}

/// Reads one page-bounded slice of a blocked thread's user memory (stack or
/// heap), fault-resolving the backing page when the no-fault read fails. Returns
/// true on a successful read. `dst.len()` must not cross a page boundary.
///
/// Runs in the sleepable snapshot ktask: `resolve_page_fault` requires IRQs and
/// preemption enabled and no MM mutex held, so the no-fault attempt's guard is
/// dropped before resolving. Resolving a READ fault on the shared process mm
/// populates the page exactly as the blocked thread's own demand fault would;
/// the MM mutex serializes it against any concurrent fault. Used for both the
/// user-stack scan and the ART monitor/object heap reads (a live heap object is
/// normally present, but a reclaimed or never-populated page must still resolve).
fn read_user_slice(aspace: &kprocess::LiveAddressSpace, addr: usize, dst: &mut [u8]) -> bool {
    let va = memaddr::VirtAddr::from(addr);
    {
        let mm = aspace.lock();
        if mm.read(va, dst).is_ok() {
            return true;
        }
    }
    let page = memaddr::VirtAddr::from(addr & !0xfff);
    if !aspace
        .resolve_page_fault(page, khal::paging::MappingFlags::READ)
        .is_resolved()
    {
        return false;
    }
    let mm = aspace.lock();
    mm.read(va, dst).is_ok()
}

/// Dumps the userspace stack of every resolved ART monitor owner (reliable
/// fs_base, plausible ART Thread). The PMS lock owner holds the lock while blocked
/// in epoll/binder (not a futex waiter), so its Java call chain — the boot task
/// that acquired the lock and then blocked — is only visible here. Restricted to
/// threads with a plausible ART Thread* so early boot/kernel threads (no ART
/// runtime) do not exhaust the budget before system_server owners are reached.
fn dump_owner_stacks() {
    use kprocess::AsThread;
    let mut done = 0;
    for tid in 1u32..1500 {
        if done >= 80 {
            break;
        }
        let Some(fs_base) = posix_process::g43inv::fs_base_for_tid(tid) else {
            continue;
        };
        let fs_base = fs_base as usize;
        if fs_base == 0 {
            continue;
        }
        let Ok(task) = kprocess::task_by_tid(tid) else {
            continue;
        };
        let Some(thread) = task.try_as_thread() else {
            continue;
        };
        let process = thread.process();
        let Ok(aspace) = process.address_space() else {
            continue;
        };
        // Only dump threads whose TLS resolves to a plausible ART Thread* (heap
        // pointer, small thin_lock_id, matching OS tid) — i.e. real ART owners.
        let plausible = {
            let mm = aspace.lock();
            let rd32 = |addr: usize| -> Option<u32> {
                let mut b = [0u8; 4];
                mm.read(memaddr::VirtAddr::from(addr), &mut b).ok()?;
                Some(u32::from_le_bytes(b))
            };
            let rd64 = |addr: usize| -> Option<u64> {
                Some((rd32(addr)? as u64) | ((rd32(addr.wrapping_add(4))? as u64) << 32))
            };
            match rd64(fs_base.wrapping_add(0x38)) {
                Some(at) => {
                    let thin = rd32(at.wrapping_add(8) as usize).unwrap_or(0);
                    let atid = rd32(at.wrapping_add(12) as usize).unwrap_or(0);
                    (0x1000_0000..0x7fff_0000_0000).contains(&at) && thin < 100_000 && atid == tid
                }
                None => false,
            }
        };
        if !plausible {
            continue;
        }
        if dump_one_userstack(tid, thread, "ownerstack") {
            done += 1;
        }
    }
    dump_epoll_interests();
}

/// G56 epoll event-source locator: the PMS-lock owner (PowerManagerService handler)
/// is parked in `epoll_wait` holding the Java monitor, so its event source never
/// becoming ready wedges the whole boot. Dump every epoll interest of the
/// system_server process — fd, file description, interested vs. current events,
/// ready-queue state — to identify the stuck source (eventfd/pipe/binder/socket).
fn dump_epoll_interests() {
    use kprocess::AsThread;
    // Find a system_server thread to anchor the shared fd table. Prefer the
    // PowerManagerService handler (the chain root); fall back to the main thread.
    let mut anchor_tid: Option<u32> = None;
    let mut fallback_tid: Option<u32> = None;
    for tid in 1u32..1500 {
        let Ok(task) = kprocess::task_by_tid(tid) else {
            continue;
        };
        if task.try_as_thread().is_none() {
            continue;
        }
        let name = task.name();
        if name.contains("PowerManager") {
            anchor_tid = Some(tid);
            break;
        }
        if fallback_tid.is_none() && (name == "system_server" || name.contains("system_server")) {
            fallback_tid = Some(tid);
        }
    }
    let Some(tid) = anchor_tid.or(fallback_tid) else {
        kprintln!("[epoll-interest] no system_server anchor thread found");
        return;
    };
    let Ok(task) = kprocess::task_by_tid(tid) else {
        return;
    };
    let Some(thread) = task.try_as_thread() else {
        return;
    };
    // The anchor thread's last trap is its epoll_wait syscall entry: rdi (slot 14)
    // is the epfd it is parked on, r10 (slot 7) the timeout. Tag that epoll fd so
    // we can tell whether the stuck waiter's own epoll has ready-but-undelivered
    // interests (kernel wake gap) vs. an empty MessageQueue eventfd (idle hold).
    let anchor_epfd = thread
        .ptrace_regs()
        .map(|regs| regs[14] as i32)
        .unwrap_or(-1);
    let anchor_timeout = thread.ptrace_regs().map(|regs| regs[7]).unwrap_or(0);
    let epolls = thread.files().with_fd_table(|table| {
        let table = table.read();
        let mut found: Vec<(i32, alloc::sync::Arc<kfd_objects::epoll::Epoll>)> = Vec::new();
        for fd in table.ids() {
            let Ok(file) = table.get_file(fd as core::ffi::c_int) else {
                continue;
            };
            if let Ok(epoll) = kfd_objects::epoll::Epoll::from_file(&file) {
                found.push((fd as i32, epoll));
            }
        }
        Ok(found)
    });
    let Ok(epolls) = epolls else {
        kprintln!("[epoll-interest] tid={tid} fd table unavailable");
        return;
    };
    kprintln!(
        "[epoll-interest] anchor tid={tid} name={} epoll_count={} anchor_epfd={anchor_epfd} \
         timeout={anchor_timeout}",
        task.name(),
        epolls.len()
    );
    for (fd, epoll) in epolls {
        let is_anchor = fd == anchor_epfd;
        for diag in epoll.interest_diag() {
            kprintln!(
                "[epoll-interest] tid={tid} epoll_fd={fd} anchor={is_anchor} fd={} file={} \
                 interested={:#x} current={:#x} ready={} enabled={}",
                diag.fd,
                diag.file,
                diag.interested,
                diag.current,
                diag.in_ready_queue,
                diag.enabled
            );
        }
    }
    dump_exe_mappings(thread);
}

/// Dump the anchor process's executable file-backed VMAs (services.odex/libart.so/
/// base.odex/boot.art) with start/end/file-offset so userspace stack return
/// addresses can be reverse-looked-up to dex methods offline (oat base = mapping
/// start + oat_begin 0x1000 for the ELF-wrapped odex).
///
/// Only executable mappings are dumped: stack return addresses are code, so the
/// data/.vdex/relro VMAs that previously filled the budget before the
/// high-address `services.odex` code mapping are skipped. Java code modules
/// (`*.odex`/`*.oat`/`*.art`, `libart.so`) are emitted first so the
/// `services.odex` runtime base (the revlookup anchor) is never capped out by
/// the many lower-address native libraries.
fn dump_exe_mappings(thread: &kprocess::Thread) {
    let process = thread.process();
    let Ok(aspace) = process.address_space() else {
        return;
    };
    let mm = aspace.lock();
    // (java_code_first, start, end, file_offset, path); java_code_first sorts the
    // revlookup-relevant modules ahead of native libraries within the budget.
    let mut maps: Vec<(u8, usize, usize, u64, &str)> = Vec::new();
    for vma in mm.vmas() {
        if !vma.flags().contains(khal::paging::MappingFlags::EXECUTE) {
            continue;
        }
        let Some(fm) = vma.file_mapping() else {
            continue;
        };
        let Some(path) = fm.path.as_deref() else {
            continue;
        };
        let is_java_code = path.ends_with(".odex")
            || path.ends_with(".oat")
            || path.ends_with(".art")
            || path.ends_with("libart.so");
        maps.push((
            u8::from(!is_java_code),
            vma.start().as_usize(),
            vma.end().as_usize(),
            fm.offset,
            path,
        ));
    }
    maps.sort_unstable_by_key(|&(prio, start, ..)| (prio, start));
    for &(_, start, end, off, path) in maps.iter().take(200) {
        kprintln!("[exemap] start={start:#x} end={end:#x} off={off:#x} path={path}");
    }
}

// ---------------------------------------------------------------------------
// G57 futex-uaddr → Java-monitor identity probe.
//
// Resolves the *identity* of the lock a parked system_server thread waits on,
// distinguishing the three fundamentally different futex kinds that all surface
// as `wait_futex → sys_futex` in the kernel stack:
//
//   1. ART fat-monitor contention (`synchronized(obj)`): the futex word is
//      `Monitor::monitor_lock_.state_and_contenders_`. From that address the
//      guarded Java object, its class descriptor, and the owner OS tid are all
//      recoverable (offsets below are relative to the futex uaddr, so they are
//      independent of the art::Mutex/BaseMutex prefix size).
//   2. `LockSupport.park` (java.util.concurrent AQS: CompletableFuture.get,
//      CountDownLatch.await, …): the futex word is the *waiter's own*
//      `art::Thread::tls32_.park_state_` (Thread+56), NOT a monitor. The expected
//      value is `kNoPermitWaiterWaiting = 2`.
//   3. bionic libc mutex/condvar (`pthread_*`): a native futex unrelated to ART.
//
// Layouts verified against the image's ART (Android 12 / API 32, sc-release):
//   art/runtime/thread.h            tls32_.park_state_ @ Thread+56
//   art/runtime/monitor.h           Monitor field order (obj_ GcRoot, owner_, …)
//   art/runtime/base/mutex.h        state_and_contenders_ then exclusive_owner_
//   art/runtime/mirror/object.h     klass_ @ +0, monitor_ (lock word) @ +4
//   art/runtime/mirror/class.h      name_ (HeapReference<String>) @ +28
//   art/runtime/mirror/string.h     count_ @ +8 (len<<1|flag), value_ @ +16
//   art/runtime/lock_word.h         state = (word>>30)&3; fat=1; id = word&0x0FFFFFFF
//   art/runtime/mirror/object_reference.h  PtrCompression: release build is
//                                   unpoisoned, unshifted (heap below 4 GiB).
// ---------------------------------------------------------------------------

/// `art::Thread::tls32_.park_state_` byte offset (Thread::Park futex word).
const ART_THREAD_PARK_STATE_OFF: usize = 56;
/// bionic TLS slot holding the `art::Thread*` (`*(fs_base + 0x38)`).
const ART_TLS_THREAD_PTR_OFF: usize = 0x38;
/// `Monitor::obj_` (GcRoot compressed ref) relative to the contention futex uaddr.
const MON_OBJ_FROM_UADDR: usize = 44;
/// `Monitor::monitor_lock_.exclusive_owner_` (pid_t) relative to the futex uaddr.
const MON_OWNER_TID_FROM_UADDR: usize = 4;
/// `Monitor::monitor_id_` relative to the futex uaddr.
const MON_ID_FROM_UADDR: usize = 112;
/// `mirror::Object::klass_` compressed reference offset.
const OBJ_CLASS_OFF: usize = 0;
/// `mirror::Object::monitor_` (lock word) offset.
const OBJ_LOCKWORD_OFF: usize = 4;
/// `mirror::Class::name_` compressed String reference offset.
const CLASS_NAME_OFF: usize = 28;
/// `mirror::String::count_` offset (length<<1 | compression flag).
const STRING_COUNT_OFF: usize = 8;
/// `mirror::String::value_` (character data) offset.
const STRING_DATA_OFF: usize = 16;
/// Upper bound on a class descriptor length we are willing to read.
const MAX_DESCRIPTOR_LEN: usize = 256;

/// Formats an optional user word for the diagnostic lines.
fn fmt_word(word: Option<u32>) -> String {
    match word {
        Some(w) => alloc::format!("{w:#x}"),
        None => String::from("unreadable"),
    }
}

/// Candidate decompressions of a 32-bit ART heap reference. The release image
/// uses unpoisoned, unshifted references (heap below 4 GiB), so the zero-extended
/// value is tried first; the shifted (`<<3`, legacy) and poisoned (negated)
/// forms are defensive fallbacks. Callers validate each candidate against a
/// strong structural check (fat lock word + monitor id, or a sane descriptor),
/// so a wrong candidate is rejected rather than reported.
fn decompress_candidates(reference: u32) -> [usize; 3] {
    let zero_extend = reference as usize;
    let shifted = (reference as usize) << 3;
    let poisoned = (-(reference as i32)) as u32 as usize;
    [zero_extend, shifted, poisoned]
}

/// Reads a 32-bit user word with fault resolution; `None` if unmapped/unreadable.
fn read_user_u32(aspace: &kprocess::LiveAddressSpace, addr: usize) -> Option<u32> {
    let mut buf = [0u8; 4];
    if read_user_slice(aspace, addr, &mut buf) {
        Some(u32::from_le_bytes(buf))
    } else {
        None
    }
}

/// Reads a 64-bit user word as two 32-bit halves (avoids a page-straddling read).
fn read_user_u64(aspace: &kprocess::LiveAddressSpace, addr: usize) -> Option<u64> {
    let lo = read_user_u32(aspace, addr)? as u64;
    let hi = read_user_u32(aspace, addr.wrapping_add(4))? as u64;
    Some(lo | (hi << 32))
}

/// Reads an arbitrary-length user buffer page-bounded with fault resolution.
/// Returns false if any page is unreadable or the range leaves user canonical
/// space. Used for heap object / string reads that may straddle pages.
fn read_user_buf(aspace: &kprocess::LiveAddressSpace, addr: usize, dst: &mut [u8]) -> bool {
    if addr >= 0x8000_0000_0000 || dst.is_empty() {
        return false;
    }
    let mut off = 0;
    while off < dst.len() {
        let cur = addr + off;
        if cur >= 0x8000_0000_0000 {
            return false;
        }
        let len = (dst.len() - off).min(0x1000 - (cur & 0xfff));
        if !read_user_slice(aspace, cur, &mut dst[off..off + len]) {
            return false;
        }
        off += len;
    }
    true
}

/// Reads a `mirror::String`'s character data as a descriptor candidate. Returns
/// `None` unless the length is sane and every character is printable ASCII (class
/// descriptors are ASCII), which rejects garbage decompressions.
fn read_string_data(aspace: &kprocess::LiveAddressSpace, string: usize) -> Option<String> {
    if !(0x1000..0x8000_0000_0000).contains(&string) {
        return None;
    }
    let count = read_user_u32(aspace, string + STRING_COUNT_OFF)?;
    let len = (count >> 1) as usize;
    if len == 0 || len > MAX_DESCRIPTOR_LEN {
        return None;
    }
    let data = string + STRING_DATA_OFF;
    // count_ bit0: 0 = compressed Latin-1, 1 = uncompressed UTF-16.
    if count & 1 == 0 {
        let mut buf = alloc::vec![0u8; len];
        if !read_user_buf(aspace, data, &mut buf) {
            return None;
        }
        if buf.iter().any(|&c| !(0x20..0x7f).contains(&c)) {
            return None;
        }
        String::from_utf8(buf).ok()
    } else {
        let mut buf = alloc::vec![0u8; len * 2];
        if !read_user_buf(aspace, data, &mut buf) {
            return None;
        }
        let mut out = String::with_capacity(len);
        for pair in buf.chunks_exact(2) {
            let c = u16::from_le_bytes([pair[0], pair[1]]);
            if !(0x20..0x7f).contains(&c) {
                return None;
            }
            out.push(c as u8 as char);
        }
        Some(out)
    }
}

/// True if `s` looks like a JVM class descriptor (`Lpkg/Class;` or an array
/// `[...`). Strong enough to reject random heap strings.
fn is_plausible_descriptor(s: &str) -> bool {
    let b = s.as_bytes();
    if b.is_empty() || b.len() > MAX_DESCRIPTOR_LEN {
        return false;
    }
    (b[0] == b'L' && b[b.len() - 1] == b';') || b[0] == b'['
}

/// Resolves a `mirror::Class` object's descriptor via its `name_` String.
fn read_class_name(aspace: &kprocess::LiveAddressSpace, class: usize) -> Option<String> {
    if !(0x1000..0x8000_0000_0000).contains(&class) {
        return None;
    }
    let name_ref = read_user_u32(aspace, class + CLASS_NAME_OFF)?;
    for string in decompress_candidates(name_ref) {
        if let Some(s) = read_string_data(aspace, string) {
            if is_plausible_descriptor(&s) {
                return Some(s);
            }
        }
    }
    None
}

/// Resolves a managed heap object's class descriptor (`object → klass_ → name_`).
fn read_object_class(aspace: &kprocess::LiveAddressSpace, obj: usize) -> Option<String> {
    if !(0x1000..0x8000_0000_0000).contains(&obj) {
        return None;
    }
    let klass_ref = read_user_u32(aspace, obj + OBJ_CLASS_OFF)?;
    for class in decompress_candidates(klass_ref) {
        if let Some(name) = read_class_name(aspace, class) {
            return Some(name);
        }
    }
    None
}

/// A confirmed contended ART fat monitor and its guarded Java object.
struct FatMonitorInfo {
    obj: usize,
    class: String,
    owner_tid: u32,
    monitor_id: u32,
}

/// Decodes a contention futex uaddr as `&Monitor::monitor_lock_.state_and_contenders_`.
/// Confirms the hypothesis structurally: the guarded object's lock word must be
/// fat (state 1) and encode the same monitor id stored in the Monitor. Returns
/// `None` for park/bionic/object-lockword futexes (which fail the check).
fn decode_fat_monitor(aspace: &kprocess::LiveAddressSpace, uaddr: usize) -> Option<FatMonitorInfo> {
    let obj_ref = read_user_u32(aspace, uaddr + MON_OBJ_FROM_UADDR)?;
    let monitor_id = read_user_u32(aspace, uaddr + MON_ID_FROM_UADDR)?;
    let owner_tid = read_user_u32(aspace, uaddr + MON_OWNER_TID_FROM_UADDR).unwrap_or(0);
    for obj in decompress_candidates(obj_ref) {
        if !(0x1000..0x8000_0000_0000).contains(&obj) {
            continue;
        }
        let Some(lock_word) = read_user_u32(aspace, obj + OBJ_LOCKWORD_OFF) else {
            continue;
        };
        // Fat state = (word>>30)&3 == 1; monitor id = low 28 bits.
        if (lock_word >> 30) & 3 != 1 || (lock_word & 0x0FFF_FFFF) != monitor_id {
            continue;
        }
        let class = read_object_class(aspace, obj).unwrap_or_else(|| String::from("?"));
        return Some(FatMonitorInfo {
            obj,
            class,
            owner_tid,
            monitor_id,
        });
    }
    None
}

/// Scans a parked thread's user stack for managed-heap object pointers (below
/// 4 GiB) and prints their class descriptors. For the system_server main thread
/// parked in `CompletableFuture.get`, this names the AQS synchronizer / boot-task
/// object it is blocked on (the park futex itself is thread-local and carries no
/// object pointer, so the object is only reachable from the Java stack).
fn dump_park_blocker_objects(
    tid: u32,
    thread: &kprocess::Thread,
    aspace: &kprocess::LiveAddressSpace,
) {
    let Some(regs) = thread.ptrace_regs() else {
        return;
    };
    let rsp = regs[kprocess::REG_RSP] as usize;
    if rsp < 0x7000_0000_0000 {
        return;
    }
    const SCAN_BYTES: usize = 32 * 1024;
    let scan_end = rsp.saturating_add(SCAN_BYTES).min(0x8000_0000_0000);
    if scan_end <= rsp {
        return;
    }
    let mut buf = alloc::vec![0u8; scan_end - rsp];
    let mut off = 0;
    let mut got_any = false;
    while off < buf.len() {
        let addr = rsp + off;
        let len = (buf.len() - off).min(0x1000 - (addr & 0xfff));
        if read_user_slice(aspace, addr, &mut buf[off..off + len]) {
            got_any = true;
        }
        off += len;
    }
    if !got_any {
        return;
    }
    let mut seen: Vec<String> = Vec::new();
    let mut printed = 0;
    // Java managed frames store object references as 32-bit compressed refs
    // (StackReference), not full 64-bit pointers, so scan 4-byte words and
    // decompress each (unshifted heap-below-4GiB first, legacy <<3 fallback).
    // read_object_class validates via the class descriptor, rejecting garbage.
    for chunk in buf.chunks_exact(4) {
        let w = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        if w < 0x10000 {
            continue;
        }
        for obj in [w as usize, (w as usize) << 3] {
            // Objects are 8-byte aligned and live below 4 GiB (unshifted refs).
            if !(0x10000..0x1_0000_0000).contains(&obj) || obj & 7 != 0 {
                continue;
            }
            if let Some(class) = read_object_class(aspace, obj) {
                if seen.contains(&class) {
                    break;
                }
                seen.push(class.clone());
                kprintln!("[parkobj] tid={tid} obj={obj:#x} class={class}");
                printed += 1;
                break;
            }
        }
        if printed >= 40 {
            break;
        }
    }
}

/// G57 monitor-identity probe: classify every contended futex waiter's uaddr
/// (park / fat-monitor / object-lockword / native) and, for real monitors, print
/// the guarded object's class descriptor and owner OS tid. Cross-checks whether
/// the PowerManagerService handler owns any contended monitor (it idles in
/// nativePollOnce, so it should own none). Called from the one-shot snapshot.
fn dump_monitor_identity() {
    use kprocess::AsThread;
    // Locate the PowerManagerService handler for the held-monitor cross-check.
    let mut handler_tid: Option<u32> = None;
    for tid in 1u32..1500 {
        if let Ok(task) = kprocess::task_by_tid(tid) {
            if task.name().contains("PowerManager") {
                handler_tid = Some(tid);
                break;
            }
        }
    }
    let mut seen: Vec<usize> = Vec::new();
    let mut monitors: Vec<FatMonitorInfo> = Vec::new();
    for (tid, uaddr, expected) in kfutex::global_table().queued_waiter_diag() {
        if tid == 0 || seen.contains(&uaddr) {
            continue;
        }
        seen.push(uaddr);
        let Ok(task) = kprocess::task_by_tid(tid as u32) else {
            continue;
        };
        let Some(thread) = task.try_as_thread() else {
            continue;
        };
        let process = thread.process();
        let Ok(aspace) = process.address_space() else {
            continue;
        };
        let art_thread = posix_process::g43inv::fs_base_for_tid(tid as u32).and_then(|fs| {
            read_user_u64(&aspace, (fs as usize).wrapping_add(ART_TLS_THREAD_PTR_OFF))
        });
        let word = read_user_u32(&aspace, uaddr);
        // (2) LockSupport.park: the futex word is the waiter's own park_state_.
        if let Some(at) = art_thread {
            let at = at as usize;
            if uaddr == at.wrapping_add(ART_THREAD_PARK_STATE_OFF) {
                kprintln!(
                    "[monid] tid={tid} uaddr={uaddr:#x} kind=park park_state={} \
                     expected={expected:#x} art_thread={at:#x} (LockSupport.park/AQS; NOT a Java \
                     monitor)",
                    fmt_word(word)
                );
                if task.name() == "system_server" {
                    dump_park_blocker_objects(tid as u32, thread, &aspace);
                }
                continue;
            }
        }
        // (1) ART fat-monitor contention.
        if let Some(info) = decode_fat_monitor(&aspace, uaddr) {
            kprintln!(
                "[monid] tid={tid} uaddr={uaddr:#x} kind=fat-monitor obj={:#x} class={} \
                 owner_tid={} monitor_id={} word={}",
                info.obj,
                info.class,
                info.owner_tid,
                info.monitor_id,
                fmt_word(word)
            );
            monitors.push(info);
            continue;
        }
        // Object lock word directly (obj = uaddr-4); defensive, rare.
        let obj = uaddr.wrapping_sub(OBJ_LOCKWORD_OFF);
        if let Some(class) = read_object_class(&aspace, obj) {
            kprintln!(
                "[monid] tid={tid} uaddr={uaddr:#x} kind=object-lockword obj={obj:#x} \
                 class={class} word={} expected={expected:#x}",
                fmt_word(word)
            );
            continue;
        }
        // (3) bionic / condvar / other native futex.
        kprintln!(
            "[monid] tid={tid} uaddr={uaddr:#x} kind=other word={} expected={expected:#x} \
             (bionic/condvar/native; not an ART monitor)",
            fmt_word(word)
        );
    }
    // Handler held-monitor cross-check: an idle nativePollOnce handler is not a
    // futex waiter and holds no contended monitor. Report any fat monitor it owns.
    if let Some(ht) = handler_tid {
        let mut owned = 0;
        for m in &monitors {
            if m.owner_tid == ht {
                kprintln!(
                    "[monid] handler tid={ht} HOLDS fat-monitor obj={:#x} class={} monitor_id={}",
                    m.obj,
                    m.class,
                    m.monitor_id
                );
                owned += 1;
            }
        }
        if owned == 0 {
            kprintln!(
                "[monid] handler tid={ht} (PowerManagerSer) holds NO contended fat monitor; idle \
                 in nativePollOnce (epoll), not a futex waiter"
            );
        }
    }
}
