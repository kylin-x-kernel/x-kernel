// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! `VirtioDeviceOps`: the transport-agnostic device-operations seam.
//!
//! Semantics align with Linux v6.12 `virtio_config_ops`: config-space access,
//! feature negotiation, device status, and queue establishment including
//! interrupt wiring (M3 cut 1, D2). Implementations are platform shells: the
//! MMIO shell (`kdevmanager`) wraps a transport lease plus the OS IRQ/DMA
//! services; a third implementation proves the abstraction without touching
//! any feature driver.
//!
//! # Type-purity gate (architect ruling, design §9 amendment 4)
//!
//! Signatures in this file use virtio-domain types only (queue indexes,
//! handler callbacks, status words, config buffers, feature bits, the
//! monomorphized queue handle). OS-service types (`DmaInfo`, `IrqResource`,
//! `DevIrq`, `ResourceProvider`, `MmioClaim`) must never appear here or in
//! any fake implementation: implementations fetch IRQ numbers and DMA views
//! from their own capability, internally. The c6 seal asserts this file and
//! the fake fixture grep clean of those names.
//!
//! # Monomorphization (Q2)
//!
//! No `dyn` at this seam: feature drivers stay generic over
//! `D: VirtioDeviceOps`, matching the existing `T: Transport` pattern.

use alloc::{sync::Arc, vec::Vec};
use core::fmt::Debug;

use driver_base::DriverResult;
use zerocopy::{FromBytes, Immutable, IntoBytes};

use crate::{BufferDirection, DeviceStatus, DeviceType, PhysAddr, VirtioResult};

/// One requested virtqueue and how it receives completion.
///
/// Q4 ruling: exactly one mode per queue, and a `no-op` handler is not an
/// option — silent masking of a missed registration is worse than an
/// explicit polling contract.
pub enum IrqMode {
    /// The implementation installs a device-level ISR shim (Linux
    /// `vring_interrupt` shape): the shim acknowledges the transport's
    /// shared interrupt status and invokes the callback for used buffers.
    /// The MMIO implementation registers the underlying device interrupt
    /// only when at least one `Irq` spec is present.
    Irq(Arc<dyn Fn() + Send + Sync>),
    /// Completion is harvested by polling; no interrupt registration.
    Polled,
}

impl Debug for IrqMode {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Irq(_) => f.write_str("Irq(<callback>)"),
            Self::Polled => f.write_str("Polled"),
        }
    }
}

/// One queue requested through [`VirtioDeviceOps::find_vqs`].
pub struct QueueSpec {
    /// Queue index in the device.
    pub index: u16,
    /// Number of descriptors requested (rounded up by the implementation to
    /// the device limit, exactly like Linux's per-vq `num`).
    pub depth: u16,
    /// Completion contract for this queue.
    pub mode: IrqMode,
}

/// Queue-level operations on an established virtqueue.
///
/// The concrete handle is supplied by the implementation (associated type),
/// wrapping the vring façade so feature drivers never name a transport type.
pub trait VirtqueueOps: Send + 'static {
    /// Device queue index this handle refers to.
    fn index(&self) -> u16;
    /// Maximum descriptor elements usable per buffer chain.
    fn queue_depth(&self) -> u16;
    /// Notifies the device that descriptors were added (should_notify gate
    /// is transport-side; consumer: every submission path, rng.rs notify×2).
    fn notify(&mut self);
    /// Re-enables interrupt notifications for this queue's used ring
    /// (consumer evidence: rng.rs `enable_interrupts` after registration,
    /// blk power-loss resume after `restore_empty`; net NAPI re-arm).
    ///
    /// Two-mechanism division (c4 ruling, read before "fixing" this):
    /// this method operates the per-queue vring flag
    /// (VRING_AVAIL_F_NO_INTERRUPT, spec §2.6) — it silences *callback
    /// scheduling* for this queue only. The device-level interrupt status
    /// acknowledge is the ISR shim's single duty (Q3). **Neither mechanism
    /// alone is complete per-queue interrupt control; mask here does NOT
    /// turn off a hardware interrupt line.**
    fn arm_interrupt(&mut self);
    /// Suppresses interrupt notifications for this queue's used ring via
    /// the vring flag (same two-mechanism division as
    /// [`Self::arm_interrupt`]; consumer evidence: blk `disable_interrupts`
    /// before admitted-I/O drain, net NAPI polling entry).
    /// A device that respects the flag stops raising THIS queue's
    /// completions' interrupts; a spurious arrival is an idempotent peek
    /// miss in the shim dispatch (design §c4 answer 1).
    fn mask_interrupt(&mut self);
    /// Returns whether the device currently reports used buffers (cheap
    /// device hint, not an authorisation to skip [`Self::get_used`]).
    fn has_used(&mut self) -> bool;
    /// Adds one chained submission: `readable` device-readable segments
    /// first, then `writable` device-writable segments (design §2 v3
    /// interface ruling, option 1: the chain primitive serves the blk/net
    /// SG shapes and amortizes over the remaining knives).
    ///
    /// Chain-order invariant (architect-mandated, replicated by the fake):
    /// readable segments occupy the chain head, writable segments the
    /// tail; a blk request places its one-byte status as the FINAL
    /// writable segment (header + data + status). Both lists empty is
    /// rejected — an empty chain has no vring meaning. The chain reuses
    /// this queue's established DMA channel: the seam opens no new
    /// allocation path.
    ///
    /// # Safety
    ///
    /// The caller keeps every buffer in both lists live and unaliased
    /// until [`Self::get_used`] returns this token with the SAME segment
    /// layout, or the queue is removed through [`VirtioDeviceOps::del_vqs`].
    unsafe fn add_chain<'r: 'w, 'w>(
        &mut self,
        readable: &[&'r [u8]],
        writable: &mut [&'w mut [u8]],
        token: usize,
    ) -> VirtioResult<bool>;
    /// Adds one device-readable then one device-writable buffer segment
    /// (the 1+1 shape rng uses; a two-segment [`Self::add_chain`], same
    /// contract).
    ///
    /// # Safety
    ///
    /// The caller guarantees both buffers remain live and unaliased until
    /// the token is returned by [`Self::get_used`] or the queue is removed
    /// through [`VirtioDeviceOps::del_vqs`].
    unsafe fn add_write(
        &mut self,
        readable: &[u8],
        writable: &mut [u8],
        token: usize,
    ) -> VirtioResult<bool>;
    /// Adds one device-readable chain (driver -> device only; a
    /// single-segment [`Self::add_chain`], same contract).
    ///
    /// # Safety
    ///
    /// Same ownership contract as [`Self::add_write`].
    unsafe fn add_read(&mut self, buffer: &[u8], token: usize) -> VirtioResult<bool>;
    /// Peeks the next completion without consuming it: returns the
    /// caller token of the chain at the used-ring head, or `None` when
    /// nothing completed. The ring is NOT advanced and nothing is
    /// unmapped; the written byte count arrives with `complete_used`
    /// (matching the vendor surface exactly: queue.rs:624 `peek_used`
    /// yields only the head id).
    ///
    /// This is the seam counterpart of the vendor two-step reclaim
    /// (device/blk.rs:626 `peek_used` -> caller reclaims with that exact
    /// token). It is what keeps out-of-order device completions workable:
    /// the used ring is in COMPLETION order with chains referenced by id,
    /// so the caller always processes used heads in order and the token
    /// mapping resolves which submission each head belongs to. A caller
    /// that wants to skip a head cannot: `complete_used` only accepts the
    /// most recently peeked, still-unconsumed token.
    ///
    /// `Err` means the used head references a chain this queue never
    /// submitted (an unattributable descriptor id) — a used-ring contract
    /// violation the consumer must treat as a terminal fault, exactly the
    /// `WrongToken` signal the vendor `pop_used` gives at the same point
    /// (criterion: every observable distinction of the retired black box
    /// has a trait counterpart).
    fn peek_used(&mut self) -> VirtioResult<Option<usize>>;
    /// Completes the chain just returned by [`Self::peek_used`], unmapping
    /// exactly the buffers the caller re-presents.
    ///
    /// Hard requirements (c3b ruling, both enforced by the implementation):
    /// - **complete what you peeked**: `caller_token` must equal the most
    ///   recent unconsumed `peek_used` result; peek-less or stale-token
    ///   completion is `Err(NotReady)` and changes nothing;
    /// - **head first**: the entry must still sit at the used-ring head
    ///   (if the device advanced the ring in the meantime the peek is
    ///   stale and must be repeated; skipping ahead is `Err(WrongToken)`,
    ///   matching the vendor `pop_used` head-only contract,
    ///   kvirtiodrivers queue.rs:797-817).
    ///
    /// Chain-reuse invariant (carried from c3a unchanged): the segment
    /// lists must be the very buffers of this token's chain — equal
    /// counts AND equal (ptr, len) per segment; a mismatch is
    /// `Err(InvalidParam)` and the submission stays outstanding. The
    /// vring depth/descriptor bounds stay enforced where the chain was
    /// built (`add_chain` answers `Err(QueueFull)`; the vendor
    /// `alloc_outstanding <= SIZE` check is never bypassed).
    ///
    /// # Safety
    ///
    /// Same buffer-lifetime contract as [`Self::add_chain`]: every slice
    /// re-presented here must be exactly what was submitted and still
    /// live.
    unsafe fn complete_used<'r: 'w, 'w>(
        &mut self,
        caller_token: usize,
        readable: &[&'r [u8]],
        writable: &mut [&'w mut [u8]],
    ) -> VirtioResult<u32>;
    /// Detaches and frees the DMA backing of one outstanding token whose
    /// buffers the caller already reclaimed by other means (abandon
    /// channel family, member 1; see [`Self::discard_chain`] for the
    /// precondition rationale shared by the family).
    fn discard_used(&mut self, buffer_direction: BufferDirection, addr: PhysAddr, len: u32);
    /// Abandon channel family, member 2: detach ONE outstanding chain
    /// WITHOUT consuming its used entry, given its original segments
    /// (the direct counterpart of the vendor `detach_unused_buffer
    /// (token, inputs, outputs)`, queue.rs:771).
    ///
    /// Contract (design §c4 ruling B, revised at implementation to the
    /// per-chain shape: the detach needs the chain's original buffers,
    /// and only the device layer that owns them — virtio-net's buffer
    /// pool — can present them; a "sweep everything" method would be a
    /// back-door pointer store, which the c3b snapshot design removed):
    /// - PRECONDITION: the device-level reset finished with
    ///   acknowledgement (transport observed status==empty). Spec
    ///   rationale: after reset the device abandons all rings, so
    ///   detaching driver-side descriptors can no longer race any DMA
    ///   claim. Without the completed reset this call is unsound — the
    ///   lost-owner fallback (retain everything) is the correct
    ///   behavior there, and `del_vqs` keeps using it.
    /// - ACTION: detach + unmap this chain (driver-side in_use/desc bookkeeping),
    ///   NOT the used ring — a later complete_used/peek of this token
    ///   finds nothing (the queue object stays alive and reusable).
    /// - FAILURE MODE: unknown/not-outstanding token returns `Ok(false)`
    ///   (idempotent sweep semantics — the device-layer loop counts
    ///   them); the caller must present the exact submitted segments
    ///   (same chain-reuse invariant as `complete_used`, snapshot-verified).
    ///
    /// The device-layer sweep pattern (net close iterating its pool) is
    /// pinned by the net retirement tests; `del_vqs` warns when chains
    /// remain outstanding at explicit teardown (hardening 1: silent
    /// leaks leave a trace on first run).
    ///
    /// # Safety
    ///
    /// The caller must have completed an acknowledged device-level reset
    /// (transport status observed empty) before this call — the
    /// precondition that makes driver-side detach race-free — and must
    /// present the exact segments submitted under `caller_token` (the
    /// chain-reuse invariant), keeping them live for the unmap the
    /// caller performs after a `true` return.
    unsafe fn discard_chain<'r: 'w, 'w>(
        &mut self,
        caller_token: usize,
        readable: &'w [&'r [u8]],
        writable: &'w mut [&'w mut [u8]],
    ) -> VirtioResult<bool>;
    /// Republishes this queue's ring after the caller completed a
    /// device-level reset (power-loss resume; c3a ruling point 3, mirrors
    /// kvirtiodrivers queue.rs:225 `restore_empty`).
    ///
    /// Contract (three-part, review-mandated):
    /// - PRECONDITIONS: no submission is outstanding (an unreclaimed chain
    ///   makes this `Err(NotReady)`, matching the vendor `num_used` check);
    ///   the transport has finished its reset (a still-registered queue
    ///   index also yields `Err(NotReady)`); the caller keeps producers
    ///   excluded until this call returns.
    /// - ACTION: the existing rings are re-published through the transport
    ///   unchanged — **no allocation and no deallocation** happen here;
    ///   the ring keeps its identity across the reset (the resume path
    ///   "reuses the original memory ring, zero allocation").
    /// - FAILURE MODE: errors surface unchanged and the ring is left
    ///   unpublished; the device layer must keep admission closed and
    ///   retry/recover per its own policy.
    ///
    /// The queue's ISR dispatch slot is NOT touched: it lives from its
    /// `find_vqs` registration until `del_vqs` or the instance drop, so
    /// resume reuses the published dispatch unchanged (invariant pinned
    /// by the resume tests).
    fn restore_empty(&mut self) -> VirtioResult<()>;
}

/// The transport-agnostic device-operations seam.
///
/// Method set is the D1 minimum for the first cut (rng) plus the shared
/// config/status surface every feature driver already consumes through the
/// register layer. Each method has a live consumer in the tree (design §2);
/// methods without one must not be added.
pub trait VirtioDeviceOps: Send + 'static {
    /// Implementation-supplied queue handle (Q2 monomorphization).
    type Queue: VirtqueueOps;

    /// Reported device type.
    fn device_type(&self) -> DeviceType;
    /// Whether this implementation has a registered device-level interrupt
    /// (single source of truth for feature-driver mode decisions: net's
    /// NAPI-vs-polling split and the inline-ack branch — consumer
    /// evidence c4).
    fn interrupt_present(&self) -> bool;
    /// The OS-visible interrupt line behind the registration, when present
    /// (consumer evidence: the net adapter's Device::irq reporting; the
    /// driver-side resource identity, not a handle — registration and
    /// release remain the shell's duty). None in polling-only use.
    fn interrupt_line(&self) -> Option<usize>;
    /// Runs the full init handshake (Linux `virtio_dev_features` shape):
    /// reset-then-acknowledge/driver as separate writes (spec requirement;
    /// devices such as Firecracker reject a combined write), reads device
    /// features, intersects with `supported`, publishes the result, confirms
    /// FEATURES_OK, and pins the guest page size. Returns the negotiated
    /// bits. The order is transport-owned on purpose: feature drivers must
    /// never replicate it (design §9 c2 note — one misplaced status write
    /// is silent device misconfiguration).
    fn begin_init(&mut self, supported: u64) -> u64;
    /// Signals the negotiated-configured device that driver setup is
    /// complete (sets DRIVER_OK; Linux `virtio_finalize_features`+READY).
    fn finish_init(&mut self);
    /// Current device status.
    fn status(&self) -> DeviceStatus;
    /// Writes device status (raw; consumers: device layers checking
    /// FEATURES_OK readback after `begin_init`).
    fn set_status(&mut self, status: DeviceStatus);
    /// Resets the device (blk close drain path, socket reset).
    fn reset(&mut self);
    /// Acknowledges the device-level interrupt status (reads and clears
    /// the transport's ISR register — device-wide, mirroring the transport
    /// contract exactly; blk suspend building block, vendor calls
    /// `transport.ack_interrupt()` right after masking, device/blk.rs:112).
    /// The returned bits tell the caller what was pending (suspend drain
    /// and the resume pin use them). Consumer evidence: c3a suspend wiring
    /// through the shell instead of the vendor device object.
    fn ack_interrupt(&self) -> crate::InterruptStatus;
    /// Config-space generation counter for sequenced reads.
    fn config_generation(&self) -> u32;
    /// Reads one plain config value at a byte offset.
    ///
    /// # Safety
    ///
    /// `offset` must address an in-bounds, unaliased field of type `T`
    /// within the device config space, like the register-layer primitive.
    unsafe fn read_config<T>(&self, offset: usize) -> VirtioResult<T>
    where
        T: Copy + Default + IntoBytes + Immutable + FromBytes;
    /// Writes one plain config value at a byte offset.
    ///
    /// # Safety
    ///
    /// `offset` must address an in-bounds, writable field of type `T`
    /// within the device config space, and the value must satisfy the
    /// device's field contract.
    unsafe fn write_config<T>(&mut self, offset: usize, value: &T) -> VirtioResult<()>
    where
        T: IntoBytes + FromBytes + Copy + Debug + Immutable;
    /// Device-reported queue capacity ceiling for `index` — the seam
    /// counterpart of the transport-side check the vring façade performs
    /// when establishing a queue (kvirtiodrivers queue.rs:154:
    /// `transport.max_queue_size(idx) < SIZE -> InvalidParam`).
    ///
    /// Intended consumer once drivers move here: the net knife (c4). In-tree
    /// net.rs fixes its depth by const generic `QS` (net.rs:30) and consults
    /// no device ceiling today — clamping `QS` to this value before
    /// `find_vqs` is the sizing gap c4 closes. Pre-accepted as the c4
    /// pre-placement in the route-A ruling; delete this method from the seam
    /// if c4 lands without needing it.
    fn max_queue_size(&mut self, index: u16) -> u32;
    /// Establishes the requested queues.
    ///
    /// For every [`IrqMode::Irq`] spec the implementation wires its
    /// device-level ISR shim to the queue; the MMIO implementation
    /// registers the underlying device interrupt exactly once per device,
    /// on the first Irq spec (Q3). `specs` must contain distinct indexes.
    fn find_vqs(&mut self, specs: &[QueueSpec]) -> DriverResult<Vec<Self::Queue>>;
    /// Tears the given queues down: the implementation stops delivering
    /// completions, reclaims all DMA backing it allocated for them, and
    /// releases any interrupt it registered for them. Must be called before
    /// the feature driver's runtime threads are expected to quiesce
    /// (remove-ordering duty, design §4).
    fn del_vqs(&mut self, queues: Vec<Self::Queue>);
}

unittest::path_mod_test!(ops_unittest, "../ut-tests/ops_unittest.rs");
