// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

use boot_info::BootInfo;

use super::{
    super::firmware_reserved_region_named, MAX_MEMORY_RAM_REGIONS, MAX_MEMORY_RESERVED_REGIONS,
    RamRegions, ReservedRegions, append_boot_runtime_reserved, append_dtb_reserved,
    append_ramdisk_reserved, push_reserved_non_overlapping, sort_and_merge_ranges,
};

pub(super) fn collect_from_global(
    boot_info: &BootInfo,
    ram_regions: &mut RamRegions,
    reserved_regions: &mut ReservedRegions,
) {
    collect_initialized_regions(ram_regions, reserved_regions);
    append_dtb_reserved(boot_info, reserved_regions);
    append_ramdisk_reserved(boot_info, reserved_regions);
    append_boot_runtime_reserved(boot_info, reserved_regions);
}

pub(super) fn collect_initialized_regions(
    ram_regions: &mut RamRegions,
    reserved_regions: &mut ReservedRegions,
) {
    let Some(tree) = rs_fdtree::boot::fdt() else {
        return;
    };
    let mut ram_count = 0;
    for region in tree.memory_regions() {
        if region.size == 0 {
            continue;
        }
        if ram_count == MAX_MEMORY_RAM_REGIONS {
            break;
        }
        if ram_regions
            .push((region.starting_address as usize, region.size))
            .is_err()
        {
            break;
        }
        ram_count += 1;
    }
    sort_and_merge_ranges(ram_regions);

    let mut reserved_count = 0;
    for region in tree.mem_reservations() {
        if region.size == 0 {
            continue;
        }
        if reserved_count == MAX_MEMORY_RESERVED_REGIONS {
            return;
        }
        push_reserved_non_overlapping(
            reserved_regions,
            firmware_reserved_region_named(
                region.starting_address as usize,
                region.size,
                "dtb memreserve",
            ),
        );
        reserved_count += 1;
    }
    for node in tree.reserved_memory_nodes() {
        let name = node.compatible().unwrap_or(node.name);
        for region in node.reg().into_iter().flatten() {
            if region.size == 0 {
                continue;
            }
            if reserved_count == MAX_MEMORY_RESERVED_REGIONS {
                return;
            }
            push_reserved_non_overlapping(
                reserved_regions,
                firmware_reserved_region_named(region.starting_address as usize, region.size, name),
            );
            reserved_count += 1;
        }
    }
}
