// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! devfs device node definitions.

#[cfg(feature = "aosp-ashmem")]
pub(crate) mod ashmem;
#[cfg(feature = "aosp-binder")]
pub(crate) mod binder;
pub(crate) mod block;
pub(crate) mod cpu_dma_latency;
pub(crate) mod dm;
#[cfg(feature = "dma-heap")]
pub(crate) mod dma_heap;
pub(crate) mod dri;
pub(crate) mod dtb;
pub(crate) mod fb;
#[cfg(feature = "goldfish")]
pub(crate) mod goldfish;
pub(crate) mod kmsg;
pub(crate) mod r#loop;
pub(crate) mod null_zero_full;
pub(crate) mod pts;
pub(crate) mod random;
pub(crate) mod rtc;
pub(crate) mod shm;
pub(crate) mod tty_nodes;
pub(crate) mod virtdev;

#[cfg(all(feature = "dice", target_os = "none"))]
pub(crate) mod dice;
#[cfg(feature = "input")]
pub(crate) mod event;
#[cfg(feature = "vmm")]
pub(crate) mod kvmm_vm;
#[cfg(feature = "dev-log")]
pub(crate) mod log;
#[cfg(feature = "memtrack")]
pub(crate) mod memtrack;
#[cfg(feature = "serial")]
pub(crate) mod serial;
unittest::path_mod_test!(
    pub(crate) mod test_device,
    "../../ut-tests/test_device.rs"
);
