// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Real host wait/softirq integration with a queue-aware fake virtio device.

use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicUsize, Ordering};

use block::{Gendisk, completion::BlockCompletionOperations};
use kirq::context::test_support::ScopedHardIrqContext;
use unittest::{assert_eq, def_test};

use crate::{block_completion::prepare_block_wait, block_completion_dispatch::BlockIoReclaimer};

#[def_test(serial)]
#[expect(
    clippy::allow_attributes,
    reason = "CG-024-lint-exceptions: Dylint lint is unknown to ordinary Clippy"
)]
#[allow(
    unknown_lints,
    std_box_in_kernel_tests,
    reason = "CG-049-no-std-box-in-kernel-tests: prepare_block_wait returns the production \
              Box<dyn BlockWaiter> contract; this test retains that owner through terminal \
              signaling or reclaimer shutdown"
)]
fn virtio_requests_sleep_across_cpus_and_reclaim_through_block_softirq() {
    if kcpu_id_map::nr_cpus() < 2 {
        return unittest::TestResult::Ignored;
    }
    let (disk, hardware) = virtio::mock_virtio::block_test_disk(0, false);
    let operations: Arc<dyn BlockCompletionOperations> = disk.clone();
    let reclaimer = BlockIoReclaimer::new(Arc::downgrade(&operations));
    let block_device = Gendisk::alloc_mq("request-test".into(), 250, 0, 1, disk.clone())
        .unwrap()
        .part0();
    let returned = Arc::new(AtomicUsize::new(0));
    let mut tasks = Vec::new();
    for index in 0..24 {
        let disk = block_device.clone();
        let returned = returned.clone();
        let task = ktask::TaskInner::new_kthread(
            move || {
                let mut buffer = [0u8; 512];
                disk.read_block(index, &mut buffer).unwrap();
                core::assert!(buffer.iter().all(|byte| *byte == 0xa5));
                returned.fetch_add(1, Ordering::Release);
            },
            "blk-request-test".into(),
            0x8000,
        )
        .unwrap();
        let mut mask = ktask::KCpuMask::new();
        mask.set(index as usize % 2, true);
        task.set_cpumask(mask);
        tasks.push(ktask::spawn_task(task));
    }
    // Every caller waits for terminal completion. Five requests are on the
    // device, and nineteen remain driver-owned until descriptors are reclaimed.
    while !tasks
        .iter()
        .all(|task| task.state() == ktask::TaskState::Blocked)
    {
        ktask::yield_now();
    }
    assert_eq!(hardware.lock().submitted_count(), 5);
    assert_eq!(returned.load(Ordering::Acquire), 0);
    let mut completed = 0;
    while completed < 24 {
        let batch = hardware.lock().complete_pending();
        completed += batch;
        if batch != 0 {
            {
                let _irq = ScopedHardIrqContext::enter();
                // c3b: the device interrupt is now acknowledged inside the
                // shell's ISR shim (registered at find_vqs), not by a
                // VirtIoBlkDev IrqHandler. Fire the shim through the test
                // transport's captured handler, then drive the reclaimer.
                core::assert!(virtio::mock_virtio::fire_block_test_irq());
                reclaimer.mark_pending();
            }
            kirq::softirq::run_pending_softirqs();
        }
        ktask::yield_now();
    }
    for task in tasks {
        assert_eq!(task.join(), 0);
    }
    assert_eq!(returned.load(Ordering::Acquire), 24);
    disk.disable_interrupts();
    let mut waiter = prepare_block_wait().unwrap();
    reclaimer.stop_and_wait(waiter.as_mut());
}

#[def_test(serial)]
#[expect(
    clippy::allow_attributes,
    reason = "CG-024-lint-exceptions: Dylint lint is unknown to ordinary Clippy"
)]
#[allow(
    unknown_lints,
    std_box_in_kernel_tests,
    reason = "CG-049-no-std-box-in-kernel-tests: BioVec uses the production Box<[u8]> constructor \
              and retains that owner until DMA retirement and terminal completion"
)]
fn hardware_bio_reads_complete_with_all_ordinary_worker_pools_occupied() {
    let disks: Vec<_> = block::block_devices()
        .into_iter()
        .filter(|disk| disk.name().starts_with("vd"))
        .collect();
    if disks.is_empty() {
        return unittest::TestResult::Ignored;
    }

    // Direct BlockDevice reads traverse BioWait, the driver's request queue,
    // the actual virtio IRQ and terminal BIO publication, without a page cache.
    let mut expected = Vec::new();
    for disk in &disks {
        let mut bytes = alloc::vec![0x5a; 512];
        disk.read_sectors(0, &mut bytes).unwrap();
        expected.push(bytes);
    }
    let release = Arc::new(kcompletion::Completion::new());
    let entered = Arc::new(AtomicUsize::new(0));
    let slots =
        kbuild_config::WORKQUEUE_WORKERS_PER_POOL.min(kbuild_config::KWORKNG_NORMAL_MAX_ACTIVE);
    let mut ordinary = Vec::new();
    kcpu_id_map::for_each_present_logical_cpu(|_, cpu, _| {
        for _ in 0..slots {
            let entered = entered.clone();
            let release = release.clone();
            let work = kworkng::WorkHandle::new(move || {
                let waiter = ktask::completion::CompletionWait::prepare().unwrap();
                entered.fetch_add(1, Ordering::Release);
                waiter.wait(&release);
            })
            .unwrap();
            work.queue_default(Some(cpu)).unwrap();
            ordinary.push(work);
        }
    });
    while entered.load(Ordering::Acquire) != ordinary.len() {
        ktask::yield_now();
    }

    for (disk, expected) in disks.iter().zip(&expected) {
        let mut waits = Vec::new();
        for _ in 0..32 {
            let (bio, wait) = block::completion::BioWait::prepare(
                disk.clone(),
                0,
                block::BioOperation::Read,
                alloc::vec![block::BioVec::new(
                    alloc::vec![0xa7; 512].into_boxed_slice()
                )],
            )
            .unwrap_or_else(|(error, _)| panic!("BIO preparation failed: {error:?}"));
            disk.submit_bio(bio);
            waits.push(wait);
        }
        // Submit a real backlog before waiting, so both retained completion
        // passes and terminal BIO wakeups must advance with ordinary pools full.
        for wait in waits {
            let (status, vectors) = wait.wait();
            status.unwrap();
            assert_eq!(vectors.len(), 1);
            assert_eq!(vectors[0].bytes(), expected.as_slice());
        }
    }
    release.complete_all();
    for work in ordinary {
        work.shutdown().unwrap();
    }
}

#[def_test(serial)]
#[expect(
    clippy::allow_attributes,
    reason = "CG-024-lint-exceptions: Dylint lint is unknown to ordinary Clippy"
)]
#[allow(
    unknown_lints,
    std_box_in_kernel_tests,
    reason = "CG-049-no-std-box-in-kernel-tests: BioVec uses the production Box<[u8]> constructor \
              and retains that owner until DMA retirement and terminal completion"
)]
fn hardware_large_bio_reads_return_device_written_bytes() {
    let disks: Vec<_> = block::block_devices()
        .into_iter()
        .filter(|disk| disk.name().starts_with("vd") && disk.num_sectors() >= 4096)
        .collect();
    if disks.is_empty() {
        return unittest::TestResult::Ignored;
    }
    for disk in disks {
        for bytes in [4096, 64 * 1024, 1024 * 1024] {
            for _ in 0..32 {
                // One owned extent reaches the driver directly, avoiding the
                // device-file frontend's page-sized splitting.
                let (status, vectors) = disk.submit_bio_wait(
                    0,
                    block::BioOperation::Read,
                    alloc::vec![block::BioVec::new(
                        alloc::vec![0xa7; bytes].into_boxed_slice()
                    )],
                );
                status.unwrap();
                assert_eq!(vectors.len(), 1);
                assert_eq!(vectors[0].bytes().len(), bytes);
                // The root disk is mutable while ext4 checkpoints metadata, so
                // do not compare it with an earlier read. This smoke test only
                // checks that the real device replaced the DMA poison before
                // synchronous completion returned.
                assert!(
                    vectors[0].bytes().iter().any(|byte| *byte != 0xa7),
                    "the device must write into the returned BIO extent"
                );
            }
        }
    }
}
