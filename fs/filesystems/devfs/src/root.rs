// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

use alloc::sync::Arc;

use kvfs::{DirMaker, DirMapping, SimpleDir, SimpleFs};

use crate::{dynamic, nodes};

pub(crate) fn builder(fs: Arc<SimpleFs>, console: Arc<ktty::tty::NTtyDriver>) -> DirMaker {
    dynamic::initialize(fs.clone());
    let mut root = DirMapping::new();

    nodes::null_zero_full::add_root_entries(&mut root, fs.clone());
    nodes::kmsg::add_root_entries(&mut root, fs.clone());
    nodes::random::add_root_entries(&mut root, fs.clone());
    nodes::cpu_dma_latency::add_root_entries(&mut root, fs.clone());
    nodes::rtc::add_root_entries(&mut root, fs.clone());
    nodes::fb::add_root_entries(&mut root, fs.clone());
    nodes::dri::add_root_entries(&mut root, fs.clone());
    #[cfg(feature = "dma-heap")]
    nodes::dma_heap::add_root_entries(&mut root, fs.clone());
    nodes::tty_nodes::add_root_entries(&mut root, fs.clone(), console);
    nodes::r#loop::init_devices();
    nodes::r#loop::add_control(&mut root, fs.clone());
    nodes::shm::add_root_entries(&mut root, fs.clone());
    nodes::dtb::add_root_entries(&mut root, fs.clone());
    nodes::virtdev::add_root_entries(&mut root, fs.clone());
    nodes::block::add_root_entries(&mut root, fs.clone());
    nodes::dm::add_root_entries(&mut root, fs.clone());

    #[cfg(feature = "memtrack")]
    nodes::memtrack::add_root_entries(&mut root, fs.clone());
    #[cfg(feature = "input")]
    nodes::event::add_root_entries(&mut root, fs.clone());
    #[cfg(feature = "serial")]
    nodes::serial::add_root_entries(&mut root, fs.clone());
    #[cfg(all(feature = "dice", target_os = "none"))]
    nodes::dice::add_root_entries(&mut root, fs.clone());
    #[cfg(feature = "vmm")]
    nodes::kvmm_vm::add_root_entries(&mut root, fs.clone());
    #[cfg(feature = "aosp-binder")]
    nodes::binder::add_root_entries(&mut root, fs.clone());
    #[cfg(feature = "aosp-ashmem")]
    nodes::ashmem::add_root_entries(&mut root, fs.clone());
    #[cfg(feature = "goldfish")]
    nodes::goldfish::add_root_entries(&mut root, fs.clone());

    SimpleDir::new_maker(fs.clone(), Arc::new(dynamic::WritableDir::new(fs, root)))
}
