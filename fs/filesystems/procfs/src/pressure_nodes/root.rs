// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! `/proc/pressure` directory registration.

use alloc::sync::Arc;

use kpsi::Resource;
use kvfs::{DirMapping, SimpleDir, SimpleFs};

use super::file::PressureFile;

pub(crate) fn add_root_entries(root: &mut DirMapping, fs: Arc<SimpleFs>) {
    // The pressure files are the PSI consumer's init point: registering them
    // connects the scheduler stall sampler, page-cache reclaim and the periodic
    // worker. Idempotent, so a second procfs instance does not respawn them.
    kpsi::hooks::install();
    let mut pressure = DirMapping::new();
    for resource in Resource::ALL {
        let file = PressureFile::new(fs.clone(), resource);
        pressure.add(resource.name(), file.inode());
    }
    root.add("pressure", SimpleDir::new_maker(fs, Arc::new(pressure)));
}
