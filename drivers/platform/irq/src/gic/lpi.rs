// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! GIC redistributor LPI table programming and per-LPI property access.
//!
//! B2c establishes the property/pending table windows and verifies their
//! BASER readbacks. B2d owns the property byte enable bit used by the LPI
//! flow; it deliberately does not use DirectLPI (`GICR_INVLPIR/SYNCR`).

use aarch64_cpu::asm::barrier;
use memaddr::VirtAddr;

const LPI_BASE: usize = 8192;
const LPI_PROP_ENABLED: u8 = 1 << 0;
const LPI_PROP_GROUP1: u8 = 1 << 1;
/// Non-NMI LPI priority. The property table is zeroed, so an enabled byte
/// must not leave a zero priority that could be mistaken for NMI priority.
const LPI_DEFAULT_PRIO: u8 = 0xa0;

/// Failure while programming the redistributor LPI tables.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum LpiTableError {
    /// The GICv3 backend has not been initialized.
    GicNotReady,
    /// A redistributor rejected the table write/readback or bounded RWP wait.
    Rejected(&'static str),
}

/// Programs every redistributor's physical LPI table windows.
///
/// The property table is shared, while each redistributor gets its own pending
/// table slot in the contiguous `pending_stride` allocation. No LPI property
/// entry is enabled here.
pub(super) fn configure(
    property_phys: u64,
    property_id_bits: u8,
    pending_phys: u64,
    pending_stride: usize,
) -> Result<(), LpiTableError> {
    super::gicv3::init_lpi_tables(
        property_phys,
        property_id_bits,
        pending_phys,
        pending_stride,
    )
}

/// One byte per physical LPI, starting at INTID 8192.
#[derive(Clone, Copy)]
pub(super) struct LpiPropertyTable {
    base: usize,
    bytes: usize,
}

impl LpiPropertyTable {
    /// Wraps the direct-map view of the shared property table.
    pub(super) const fn new(base: usize, bytes: usize) -> Self {
        Self { base, bytes }
    }

    fn byte_ptr(&self, hwirq: usize) -> Option<*mut u8> {
        let index = hwirq.checked_sub(LPI_BASE)?;
        if index >= self.bytes {
            return None;
        }
        self.base
            .checked_add(index)
            .map(|address| address as *mut u8)
    }

    fn update(&self, hwirq: usize, set: bool) -> bool {
        let Some(ptr) = self.byte_ptr(hwirq) else {
            return false;
        };
        // SAFETY: `byte_ptr` bounds the physical LPI index to the retained,
        // exclusively owned property `PageRef`; `p2v` is its direct map.
        // Volatile accesses keep the compiler from folding the byte.
        let old = unsafe { core::ptr::read_volatile(ptr) };
        let new = if set {
            let priority = if old & 0xfc == 0 {
                LPI_DEFAULT_PRIO
            } else {
                old & 0xfc
            };
            priority | LPI_PROP_ENABLED | LPI_PROP_GROUP1
        } else {
            old & !LPI_PROP_ENABLED
        };
        // SAFETY: `byte_ptr` established that `ptr` is one byte inside the
        // property `PageRef` retained for the kernel lifetime and exposed by
        // its single direct-map alias. The index bound makes the write valid
        // and aligned for `u8`; the runtime's single writer owns this table,
        // so no concurrent writer can form an aliasing `&mut`. Volatile keeps
        // the write from being folded or reordered by the compiler.
        unsafe { core::ptr::write_volatile(ptr, new) };
        // The redistributor reads this table through the interconnect; make
        // the byte visible before the INV command is enqueued.
        karch::clean_dcache_range_to_poc(VirtAddr::from_usize(ptr as usize), 1);
        barrier::dsb(barrier::SY);
        true
    }

    /// Clears `LPI_PROP_ENABLED` for one LPI.
    pub(super) fn disable(&self, hwirq: usize) -> bool {
        self.update(hwirq, false)
    }

    /// Sets `LPI_PROP_ENABLED | LPI_PROP_GROUP1` for one LPI.
    pub(super) fn enable(&self, hwirq: usize) -> bool {
        self.update(hwirq, true)
    }

    #[cfg(unittest)]
    pub(super) fn is_enabled(&self, hwirq: usize) -> bool {
        let Some(ptr) = self.byte_ptr(hwirq) else {
            return false;
        };
        // SAFETY: `byte_ptr` bounds this read to the retained property table.
        unsafe { core::ptr::read_volatile(ptr) & LPI_PROP_ENABLED != 0 }
    }
}
