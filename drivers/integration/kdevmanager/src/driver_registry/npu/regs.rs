// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! RK3588 NPU register map.
//!
//! Every offset here is **relative to a core's own window** — the three cores
//! at `0xfdab0000` / `0xfdac0000` / `0xfdad0000` share one layout, each 64 KiB.
//! That is why [`NpuCore`](super::engine::NpuCore) pairs a [`Regs`] window
//! with its index rather than keeping a global base array: the core number is
//! part of the *identity* of an access, not an argument to it.
//!
//! Ported from the vendor driver (rknpu-0.9.8) via the avatar-next bring-up,
//! which validated these against RK3588 silicon.

use core::{marker::PhantomData, ptr::NonNull};

use tock_registers::{
    interfaces::{Readable, Writeable},
    register_structs,
    registers::{ReadOnly, ReadWrite, WriteOnly},
};

register_structs! {
    /// One core's MMIO layout.
    ///
    /// The sizes and offsets are the device's, so the generated struct carries
    /// `repr(C)` and compile-time offset checks; sparse gaps are declared by
    /// omitting offsets, not by hand-written padding.
    pub(super) CoreRegisters {
        /// Version register. Reads back [`VERSION_MAGIC`] on live silicon.
        (0x0000 => version: ReadOnly<u32>),
        /// Sub-version register, informational.
        (0x0004 => version_num: ReadOnly<u32>),
        /// Write 1 to commit the descriptor chain, 0 to clear.
        (0x0008 => op_en: ReadWrite<u32>),
        (0x000c => _reserved0),
        /// Physical address of the task descriptor array.
        (0x0010 => data_addr: ReadWrite<u32>),
        /// Number of descriptors at [`data_addr`](Self::data_addr).
        (0x0014 => data_amount: ReadWrite<u32>),
        (0x0018 => _reserved1),
        /// Interrupt enable mask; bits set here enable the source.
        (0x0020 => int_mask: ReadWrite<u32>),
        /// Write 1 to clear the corresponding status bit.
        (0x0024 => int_clear: WriteOnly<u32>),
        /// Interrupt status.
        (0x0028 => int_status: ReadOnly<u32>),
        /// Interrupt status before masking.
        (0x002c => int_raw_status: ReadOnly<u32>),
        /// Task control register.
        (0x0030 => task_control: ReadWrite<u32>),
        /// DMA base address for descriptor fetches.
        (0x0034 => dma_base_addr: ReadWrite<u32>),
        (0x0038 => _reserved2),
        /// Task execution status; the completion count lives here.
        (0x003c => task_status: ReadOnly<u32>),
        (0x0040 => _reserved3),
        /// CNA single-register group pointer.
        (0x1004 => cna_s_pointer: ReadWrite<u32>),
        (0x1008 => _reserved4),
        /// CORE single-register group pointer.
        (0x3004 => core_s_pointer: ReadWrite<u32>),
        (0x3008 => @END),
    }
}

register_structs! {
    /// PMU1's power-domain window, also relative to the mapped base.
    pub(super) PmuRegisters {
        (0x0000 => _reserved0),
        /// Power control, with the write-mask protocol.
        (0x014c => pwr: ReadWrite<u32>),
        (0x0150 => _reserved1),
        /// Power-domain status.
        (0x0180 => status: ReadOnly<u32>),
        (0x0184 => _reserved2),
        /// Domain repair-done status.
        (0x0290 => repair_status: ReadOnly<u32>),
        (0x0294 => @END),
    }
}

/// One mapped register window, parameterized by its generated layout.
///
/// The virtual address is stored as a `usize` rather than a pointer so the
/// owning engine stays `Send + Sync` and can be reached from a hardirq
/// handler. `new` checks once that the mapping is large and aligned enough for
/// `L`; individual accesses then use [`tock_registers`]' typed, volatile
/// register tokens, so a mistyped offset is a compile error rather than an
/// out-of-window MMIO access.
pub(super) struct Regs<L> {
    vaddr: usize,
    _layout: PhantomData<fn() -> L>,
}

impl<L> Clone for Regs<L> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<L> Copy for Regs<L> {}

impl<L> Regs<L> {
    pub(super) fn new(base: NonNull<u8>, size: usize) -> Self {
        assert!(
            size >= core::mem::size_of::<L>(),
            "NPU register window too small: {} < {}",
            size,
            core::mem::size_of::<L>()
        );
        assert!(
            (base.as_ptr() as usize).is_multiple_of(core::mem::align_of::<L>()),
            "NPU register window misaligned: {:#x} not {}-byte aligned",
            base.as_ptr() as usize,
            core::mem::align_of::<L>()
        );
        Self {
            vaddr: base.as_ptr() as usize,
            _layout: PhantomData,
        }
    }

    fn regs(&self) -> &L {
        // SAFETY: `new` proved the mapping covers one `L` and is aligned for
        // it; the mapping is owned for the window's lifetime, and every field
        // is a `tock_registers` token that performs volatile access.
        unsafe { &*(self.vaddr as *const L) }
    }
}

impl Regs<CoreRegisters> {
    pub(super) fn version(&self) -> u32 {
        self.regs().version.get()
    }

    pub(super) fn version_num(&self) -> u32 {
        self.regs().version_num.get()
    }

    pub(super) fn op_en(&self) -> u32 {
        self.regs().op_en.get()
    }

    pub(super) fn set_op_en(&self, value: u32) {
        self.regs().op_en.set(value);
    }

    pub(super) fn data_addr(&self) -> u32 {
        self.regs().data_addr.get()
    }

    pub(super) fn set_data_addr(&self, value: u32) {
        self.regs().data_addr.set(value);
    }

    pub(super) fn data_amount(&self) -> u32 {
        self.regs().data_amount.get()
    }

    pub(super) fn set_data_amount(&self, value: u32) {
        self.regs().data_amount.set(value);
    }

    pub(super) fn set_int_mask(&self, value: u32) {
        self.regs().int_mask.set(value);
    }

    pub(super) fn set_int_clear(&self, value: u32) {
        self.regs().int_clear.set(value);
    }

    pub(super) fn int_status(&self) -> u32 {
        self.regs().int_status.get()
    }

    pub(super) fn int_raw_status(&self) -> u32 {
        self.regs().int_raw_status.get()
    }

    pub(super) fn task_control(&self) -> u32 {
        self.regs().task_control.get()
    }

    pub(super) fn set_task_control(&self, value: u32) {
        self.regs().task_control.set(value);
    }

    pub(super) fn set_dma_base(&self, value: u32) {
        self.regs().dma_base_addr.set(value);
    }

    pub(super) fn task_status(&self) -> u32 {
        self.regs().task_status.get()
    }

    pub(super) fn set_cna_pointer(&self, value: u32) {
        self.regs().cna_s_pointer.set(value);
    }

    pub(super) fn set_core_pointer(&self, value: u32) {
        self.regs().core_s_pointer.set(value);
    }

    /// Wipes every interrupt bit left set by firmware or a previous owner.
    pub(super) fn clear_interrupts(&self) {
        self.set_int_clear(INT_CLEAR_ALL);
    }

    /// Blocks every interrupt source. Teardown and wedge only.
    ///
    /// `INT_MASK` is an enable mask: the vendor driver writes the expected
    /// completion bits to arm a core. Zero therefore blocks every source;
    /// writing all ones would enable all seventeen.
    pub(super) fn mask_all(&self) {
        self.set_int_mask(0);
    }
}

impl Regs<PmuRegisters> {
    pub(super) fn set_power(&self, value: u32) {
        self.regs().pwr.set(value);
    }

    pub(super) fn status(&self) -> u32 {
        self.regs().status.get()
    }

    pub(super) fn repair_status(&self) -> u32 {
        self.regs().repair_status.get()
    }
}

/// The core-window type used by [`NpuCore`](super::engine::NpuCore).
pub(super) type CoreRegs = Regs<CoreRegisters>;
/// The PMU1-window type used by [`PowerDomains`](super::rkpm::PowerDomains).
pub(super) type PmuRegs = Regs<PmuRegisters>;

/// Number of NPU cores on RK3588.
///
/// Each core has its own MMIO window and its own interrupt line, but all three
/// share the register offsets above.
pub(crate) const MAX_CORES: usize = 3;

// ── Identification ──────────────────────────────────────────────────────────

/// `"FIRE"` little-endian — an RK3588 NPU that answers this has its APB clock.
pub(crate) const VERSION_MAGIC: u32 = 0x4649_5245;

// ── Job submission ──────────────────────────────────────────────────────────

/// Fixed addend in the `PC_DATA_AMOUNT` encoding.
///
/// `amount = (regcfg_amount + EXTRA + scale - 1) / scale - 1`, with
/// `scale = pc_data_amount_scale = 2`.
pub(crate) const PC_DATA_EXTRA_AMOUNT: u32 = 4;

/// `pc_data_amount_scale` — the alignment the amount is rounded up to.
pub(crate) const PC_DATA_AMOUNT_SCALE: u32 = 2;

/// Where the command field sits in the task-control register, and the width of
/// the task count below it.
pub(crate) const PC_TASK_NUMBER_BITS: u32 = 12;
/// The task-count field of the task-control register, and the status mask in
/// the interrupt-status register.
pub(crate) const PC_TASK_NUMBER_MASK: u32 = 0xFFF;

/// Command written into the high field of the task-control register.
pub(crate) const PC_TASK_COMMAND: u32 = 0x6;

// ── Interrupts ──────────────────────────────────────────────────────────────

/// All 17 interrupt bits — the reset-time wipe before enabling handlers.
pub(crate) const INT_CLEAR_ALL: u32 = 0x1_FFFF;

// ── Single-register group pointers ──────────────────────────────────────────

/// Group selector written to both pointers before a submission.
///
/// The value written is **not** this constant — it carries the core number:
/// `S_POINTER_GROUP + 0x1000_0000 * core`, which is what the vendor driver
/// writes. On core 0 the two are the same number, so a single-core bring-up
/// cannot tell them apart; getting it wrong on a multi-core submit points
/// core 1's and core 2's CNA/CORE selectors somewhere else, and the symptom is
/// a job that is accepted and then never completes a single task.
pub(crate) const S_POINTER_GROUP: u32 = 0xE;

/// The per-core term in the single-register group selector.
pub(crate) const S_POINTER_CORE_STRIDE: u32 = 0x1000_0000;

/// The selector to write for `core`.
pub(crate) const fn s_pointer_for(core: usize) -> u32 {
    S_POINTER_GROUP + S_POINTER_CORE_STRIDE * core as u32
}

// ── Task descriptors ────────────────────────────────────────────────────────

/// One task descriptor, as the device reads it out of the submission buffer.
///
/// **Packed, and it has to stay packed.** The NPU DMAs this array straight out
/// of a dma-buf, so the layout is the device's rather than Rust's: there is no
/// padding anywhere and [`RknpuTask::regcmd_addr`] sits at offset 32, not at
/// the 40 an aligned `u64` would want. A field reordered here does not fail
/// loudly — the core reads a descriptor that still looks plausible and
/// misprograms the job.
///
/// The vendor header this is ported from asserts every *userspace* struct size
/// but leaves this one unchecked, so the two assertions below are new ground
/// rather than a port.
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub(crate) struct RknpuTask {
    pub(crate) flags: u32,
    pub(crate) op_idx: u32,
    pub(crate) enable_mask: u32,
    /// Interrupt bits this task expects the next job to raise.
    pub(crate) int_mask: u32,
    pub(crate) int_clear: u32,
    pub(crate) int_status: u32,
    /// How many bytes of register commands follow.
    pub(crate) regcfg_amount: u32,
    pub(crate) regcfg_offset: u32,
    /// Device address of this task's register-command stream.
    pub(crate) regcmd_addr: u64,
}

const _: () = assert!(core::mem::size_of::<RknpuTask>() == 40);
const _: () = assert!(core::mem::offset_of!(RknpuTask, regcmd_addr) == 32);
