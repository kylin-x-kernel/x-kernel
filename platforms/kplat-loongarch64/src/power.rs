// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

use fwnode::{FwNode, FwPropertyValue};
#[cfg(feature = "smp")]
use kcpu_id_map::{LogicalCpuId, raw_cpu_id};
use kerrno::{KError, KResult};
#[cfg(feature = "smp")]
use khal::mem::pa;
use khal::mem::{PhysAddr, VirtAddr};
#[cfg(feature = "smp")]
use kplat::sys::CpuStartIf;
use kplat::sys::PlatformPowerIf;

/// The GED sleep-control register (ACPI 5.0 §4.8.3.7 on HW-reduced
/// platforms), mapped through the kernel device mapper.
///
/// This is the machine's power-off interface: on this platform the register
/// lives in the GED MMIO block, and one byte write naming S5 with `SLP_EN`
/// set asks the platform to remove power. The device tree's
/// `syscon-poweroff` node declares both the address and the whole byte to
/// write — with QEMU's `SLP_TYP` of 5 that byte is `0x34`.
struct SleepControlRegister {
    vaddr: VirtAddr,
}

impl SleepControlRegister {
    /// Maps the one-byte register at `paddr`, or returns `None` after logging
    /// the mapping error.
    fn map(paddr: PhysAddr) -> Option<Self> {
        match memspace::iomap_device(paddr, 1, "acpi-sleep-ctl") {
            Ok(vaddr) => Some(Self { vaddr }),
            Err(err) => {
                warn!("failed to map ACPI sleep-control register: {err:?}");
                None
            }
        }
    }

    /// Writes the request byte: a single volatile byte store naming S5 with
    /// `SLP_EN` set.
    fn write(&self, value: u8) {
        // SAFETY: `vaddr` was produced by `iomap_device` for exactly this
        // one-byte register, and a single volatile byte store is the access
        // this register is specified to accept.
        unsafe { self.vaddr.as_mut_ptr().write_volatile(value) }
    }
}

/// The device-tree `syscon-poweroff` declaration, read at terminal time.
///
/// The lookup walks the published neutral fwnode root; it allocates nothing
/// and takes no platform lock, so the bare terminal can consult the firmware
/// declaration directly. QEMU's direct-kernel-boot handover
/// carries no ACPI tables, but its DTB names the GED sleep-control register
/// and the S5 byte, so the firmware (not this crate) owns both values.
fn fdt_poweroff() -> Option<(PhysAddr, u8)> {
    let root = khal::firmware::fwnode_root()?;
    let node = root
        .descendants()
        .find(|node| node.firmware_ids().any(|id| id == "syscon-poweroff"))?;
    let regmap_phandle = property_u32(node, "regmap")?;
    let regmap = root.descendants().find(|candidate| {
        property_u32(*candidate, "phandle").or_else(|| property_u32(*candidate, "linux,phandle"))
            == Some(regmap_phandle)
    })?;
    let base = regmap.mmio_resource(0).ok()??.base;
    let offset = u64::from(property_u32(node, "offset")?);
    let value = property_u32(node, "value")?;
    Some((
        PhysAddr::from_usize(base.checked_add(offset)? as usize),
        value as u8,
    ))
}

fn property_u32(node: FwNode<'_>, name: &str) -> Option<u32> {
    match node.property(name).ok()??.value {
        FwPropertyValue::Bytes(bytes) if bytes.len() == 4 => {
            Some(u32::from_be_bytes(bytes.try_into().ok()?))
        }
        _ => None,
    }
}

#[kiface::provide]
impl CpuStartIf {
    #[cfg(feature = "smp")]
    fn boot_ap(logical_cpu_id: LogicalCpuId, stack_top_paddr: usize) -> KResult {
        #[expect(
            clippy::panic,
            reason = "CG-021-no-panic-on-reachable-failure: start_secondary_cpus passes only \
                      logical ids enumerated from the present-CPU map, so each one has a raw id"
        )]
        let raw_cpu_id = raw_cpu_id(logical_cpu_id).unwrap_or_else(|| {
            panic!(
                "missing raw CPU id mapping for logical CPU {}",
                logical_cpu_id.as_usize()
            )
        });
        crate::mp::start_secondary_cpu(raw_cpu_id, pa!(stack_top_paddr));
        Ok(())
    }
}

#[kiface::provide]
impl PlatformPowerIf {
    fn power_off() -> ! {
        info!("Shutting down...");
        // Firmware declares the S5 request; this crate carries no
        // machine-defined values. A boot whose firmware declares nothing
        // degrades to a halt with power kept.
        let Some((paddr, value)) = fdt_poweroff() else {
            warn!("no firmware S5 declaration; halting instead of powering off");
            karch::stop_cpu()
        };
        let Some(register) = SleepControlRegister::map(paddr) else {
            warn!("cannot reach the firmware S5 register; halting instead of powering off");
            karch::stop_cpu()
        };
        register.write(value);
        warn!("S5 request returned; halting the current CPU");
        karch::stop_cpu()
    }

    fn halt() -> ! {
        info!("Halting system...");
        // Halt must not touch the GED shutdown register: mask local interrupts
        // and park the calling CPU in the idle instruction, leaving the system
        // powered.
        karch::stop_cpu()
    }

    fn reset() -> ! {
        info!("Restarting system...");
        // No firmware reset agent is wired on this platform yet; degrade to a
        // halt with power kept so the caller terminates instead of looping.
        // A GED/ACPI reset register is a follow-up.
        warn!("no platform reset agent; halting instead of restarting");
        karch::stop_cpu()
    }

    fn suspend_to_ram() -> KResult {
        // The GED sleep-control register could express S3 here, but no
        // wakeup path exists.
        Err(KError::OperationNotSupported)
    }
}
