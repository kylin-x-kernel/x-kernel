// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Goldfish `goldfish_address_space` PCI device (`/dev/goldfish_address_space`).
//!
//! The ranchu graphics HALs (gralloc `GoldfishMapper`, `composer@2.4`, camera)
//! allocate host-visible buffers through `GoldfishAddressSpaceHostMemoryAllocator`,
//! which opens `/dev/goldfish_address_space` and claims regions of a shared
//! memory BAR the host gfxstream renderer also maps. Without this device the
//! mapper aborts on `!host_memory_allocator.is_opened()` (G25b).
//!
//! # Hardware protocol (QEMU `hw/pci/goldfish_address_space.c`)
//!
//! PCI vendor `0x607D` device `0xF153`, slot 11. BAR0 is a 4 KiB control register
//! window; BAR1 is a 64-bit memory BAR backing the shared area (host RAM the
//! guest maps through `mmap`). The control registers ([`reg`]) drive an allocator
//! over the area and a ping channel the host renderer services:
//!
//! * `COMMAND` ([`cmd`]) runs `ALLOCATE_BLOCK`/`DEALLOCATE_BLOCK`/`GEN_HANDLE`/
//!   `DESTROY_HANDLE`/`TELL_PING_INFO_ADDR`; `STATUS` returns the result.
//! * `PING` rings the host with the per-fd handle; the host reads/writes the
//!   [`AddressSpacePing`] at the physical address published via
//!   `PING_INFO_ADDR_{LOW,HIGH}` + `TELL_PING_INFO_ADDR`. The MMIO write traps to
//!   the host, which services the ping synchronously, so the response is in the
//!   shared page when the store retires.
//!
//! # UAPI (guest `goldfish_address_space_android.impl`)
//!
//! `ioctl` magic `'G'`: `ALLOCATE_BLOCK`(10), `DEALLOCATE_BLOCK`(11), `PING`(12),
//! `CLAIM_SHARED`(13), `UNCLAIM_SHARED`(14). `mmap(offset)` maps the area BAR at
//! the claimed region offset.
//!
//! # Execution context
//!
//! `open`/`ioctl`/`mmap`/`release` run in sleepable syscall context. The control
//! window is device MMIO accessed only through [`AsRegs`]; the ping page is guest
//! RAM the host also maps by physical address.

use alloc::{collections::BTreeMap, sync::Arc};
use core::sync::atomic::{AtomicU32, Ordering};

use bytemuck::AnyBitPattern;
use kalloc::{PageRef, UsageKind, alloc_zeroed_pages_exact_ref};
use ksync::{Mutex, static_lock};
use kvfs::{DeviceFileOps, MmapMapper, VfsError, VfsFile, VfsFileBuilder, VfsInode, VfsResult};
use memaddr::{AddrOps, PAGE_SIZE_4K, PhysAddr, PhysAddrRange};
use posix_types::{UserPtr, UserRead, UserWrite};

/// Control register byte offsets (QEMU `enum address_space_register_id`).
pub mod reg {
    /// Write-only command register; the result lands in [`STATUS`].
    pub const COMMAND: u32 = 0;
    /// Read-only result of the last command (0 = success, else errno).
    pub const STATUS: u32 = 4;
    /// Guest page size used to align allocations.
    pub const GUEST_PAGE_SIZE: u32 = 8;
    /// Block size low/high 32 bits (request, then aligned result).
    pub const BLOCK_SIZE_LOW: u32 = 12;
    /// Block size high 32 bits.
    pub const BLOCK_SIZE_HIGH: u32 = 16;
    /// Block offset low/high 32 bits (allocate result / deallocate request).
    pub const BLOCK_OFFSET_LOW: u32 = 20;
    /// Block offset high 32 bits.
    pub const BLOCK_OFFSET_HIGH: u32 = 24;
    /// Write the per-fd handle to ring a host ping.
    pub const PING: u32 = 28;
    /// Physical address low/high of the shared [`super::AddressSpacePing`] page.
    pub const PING_INFO_ADDR_LOW: u32 = 32;
    /// Ping info address high 32 bits.
    pub const PING_INFO_ADDR_HIGH: u32 = 36;
    /// Per-fd child handle (from `GEN_HANDLE`).
    pub const HANDLE: u32 = 40;
    /// Area BAR physical start low/high, told to the host.
    pub const PHYS_START_LOW: u32 = 44;
    /// Area BAR physical start high 32 bits.
    pub const PHYS_START_HIGH: u32 = 48;
}

/// Command ids (QEMU `enum address_space_command_id`).
pub mod cmd {
    /// Allocate an aligned block in the area; result offset in `BLOCK_OFFSET`.
    pub const ALLOCATE_BLOCK: u32 = 1;
    /// Deallocate the block at `BLOCK_OFFSET`.
    pub const DEALLOCATE_BLOCK: u32 = 2;
    /// Generate a per-fd child handle (read back from `HANDLE`).
    pub const GEN_HANDLE: u32 = 3;
    /// Destroy the handle in `HANDLE`.
    pub const DESTROY_HANDLE: u32 = 4;
    /// Publish the ping page physical address to the host.
    pub const TELL_PING_INFO_ADDR: u32 = 5;
}

/// `ioctl` request numbers (`_IOWR('G', nr, T)`).
pub mod ioctl {
    /// Allocate a host-visible block (`AddressSpaceAllocateBlock`).
    pub const ALLOCATE_BLOCK: u32 = 0xC018_470A;
    /// Deallocate a block (`u64` offset).
    pub const DEALLOCATE_BLOCK: u32 = 0xC008_470B;
    /// Ping the host (`AddressSpacePing`).
    pub const PING: u32 = 0xC028_470C;
    /// Claim a shared region (`AddressSpaceClaimShared`).
    pub const CLAIM_SHARED: u32 = 0xC010_470D;
    /// Unclaim a shared region (`u64` offset).
    pub const UNCLAIM_SHARED: u32 = 0xC008_470E;
}

/// `struct goldfish_address_space_allocate_block` (24 bytes).
#[repr(C)]
#[derive(Clone, Copy, Default, AnyBitPattern, UserRead, UserWrite)]
pub struct AddressSpaceAllocateBlock {
    /// Requested size in bytes.
    pub size: u64,
    /// Returned aligned offset into the area BAR.
    pub offset: u64,
    /// Returned guest physical address of the block.
    pub phys_addr: u64,
}

/// `struct goldfish_address_space_claim_shared` (16 bytes).
#[repr(C)]
#[derive(Clone, Copy, Default, AnyBitPattern, UserRead, UserWrite)]
pub struct AddressSpaceClaimShared {
    /// Offset into the area BAR (host-allocated via ping).
    pub offset: u64,
    /// Region size in bytes.
    pub size: u64,
}

/// `struct address_space_ping` (40 bytes), shared with the host renderer.
#[repr(C)]
#[derive(Clone, Copy, Default, AnyBitPattern, UserRead, UserWrite)]
pub struct AddressSpacePing {
    /// Region offset (allocate response / request).
    pub offset: u64,
    /// Region size.
    pub size: u64,
    /// Subdevice type or host-memory-allocator command id / response code.
    pub metadata: u64,
    /// `sizeof(AddressSpacePing)` set by the guest.
    pub version: u32,
    /// Optional wait fd (unused in bring-up).
    pub wait_fd: u32,
    /// Optional wait flags.
    pub wait_flags: u32,
    /// Ping direction.
    pub direction: u32,
}

const _: () = assert!(core::mem::size_of::<AddressSpaceAllocateBlock>() == 24);
const _: () = assert!(core::mem::size_of::<AddressSpaceClaimShared>() == 16);
const _: () = assert!(core::mem::size_of::<AddressSpacePing>() == 40);

/// MMIO control register access seam (mockable for unit tests).
pub trait AsRegs: Send + Sync {
    /// Reads the 32-bit register at byte offset `off`.
    fn read32(&self, off: u32) -> u32;
    /// Writes `val` to the 32-bit register at byte offset `off`.
    fn write32(&self, off: u32, val: u32);
}

impl<T: AsRegs> AsRegs for Arc<T> {
    fn read32(&self, off: u32) -> u32 {
        (**self).read32(off)
    }

    fn write32(&self, off: u32, val: u32) {
        (**self).write32(off, val)
    }
}

/// Volatile control register window over a mapped BAR0 base.
pub struct MmioAsRegs {
    base: usize,
}

impl MmioAsRegs {
    /// Wraps a mapped control window at kernel virtual address `base`.
    ///
    /// # Safety
    /// `base` must point to a mapped, exclusive goldfish_address_space control
    /// window of at least 52 bytes that stays valid for this value's lifetime.
    pub unsafe fn new(base: usize) -> Self {
        Self { base }
    }
}

impl AsRegs for MmioAsRegs {
    fn read32(&self, off: u32) -> u32 {
        // SAFETY: the constructor guarantees a mapped control window; `off` is a
        // register offset (< 52) and the access is 4-byte aligned.
        unsafe { core::ptr::read_volatile((self.base + off as usize) as *const u32) }
    }

    fn write32(&self, off: u32, val: u32) {
        // SAFETY: same mapped-window guarantee as `read32`; a volatile store
        // runs a command or rings the host.
        unsafe { core::ptr::write_volatile((self.base + off as usize) as *mut u32, val) }
    }
}

/// Kernel virtual address of a shared page's backing RAM.
fn page_va(page: &PageRef) -> usize {
    kaddr_layout::p2v(page.phys_addr().as_usize())
}

/// Runs a command and returns its `STATUS` result.
fn run_command<R: AsRegs>(regs: &R, command: u32) -> VfsResult<u32> {
    regs.write32(reg::COMMAND, command);
    Ok(regs.read32(reg::STATUS))
}

/// Per-open file state for `/dev/goldfish_address_space`.
struct AsFile {
    /// Host child handle from `GEN_HANDLE`.
    handle: u32,
    /// Shared ping page the host reads/writes by physical address.
    ping_page: PageRef,
    /// Claimed shared regions (offset → size), permitting `mmap`.
    claimed: Mutex<BTreeMap<u64, u64>>,
}

/// `/dev/goldfish_address_space` device over a control window + area BAR.
pub struct AddressSpaceDevice<R: AsRegs> {
    regs: R,
    /// Area BAR guest physical base (BAR1/BAR2).
    area_base: PhysAddr,
    /// Area BAR size in bytes.
    area_size: u64,
    next_handle: AtomicU32,
}

impl<R: AsRegs> AddressSpaceDevice<R> {
    /// Creates the device over a control window and area BAR physical range.
    pub fn new(regs: R, area_base: PhysAddr, area_size: u64) -> Self {
        Self {
            regs,
            area_base,
            area_size,
            next_handle: AtomicU32::new(1),
        }
    }

    /// Publishes the area physical start and guest page size to the host.
    pub fn publish_area(&self) {
        let base = self.area_base.as_usize() as u64;
        self.regs.write32(reg::PHYS_START_LOW, base as u32);
        self.regs.write32(reg::PHYS_START_HIGH, (base >> 32) as u32);
        self.regs.write32(reg::GUEST_PAGE_SIZE, PAGE_SIZE_4K as u32);
    }

    /// Generates a host child handle for a freshly opened fd.
    fn gen_handle(&self) -> VfsResult<u32> {
        // Prefer the host-generated handle; fall back to a kernel-unique id if
        // the host control ops are unavailable (bring-up).
        let status = run_command(&self.regs, cmd::GEN_HANDLE)?;
        if status == 0 {
            Ok(self.regs.read32(reg::HANDLE))
        } else {
            Ok(self.next_handle.fetch_add(1, Ordering::Relaxed))
        }
    }

    /// Rings a host ping with the per-fd shared page and copies the response back.
    fn ping(&self, file: &AsFile, request: &mut AddressSpacePing) -> VfsResult<()> {
        let va = page_va(&file.ping_page);
        // SAFETY: the ping page is exclusive owned zeroed RAM of one page; the
        // host accesses it only by the physical address published below.
        unsafe { core::ptr::write_unaligned(va as *mut AddressSpacePing, *request) };
        let phys = file.ping_page.phys_addr().as_usize() as u64;
        self.regs.write32(reg::HANDLE, file.handle);
        self.regs.write32(reg::PING_INFO_ADDR_LOW, phys as u32);
        self.regs
            .write32(reg::PING_INFO_ADDR_HIGH, (phys >> 32) as u32);
        run_command(&self.regs, cmd::TELL_PING_INFO_ADDR)?;
        // The PING MMIO store traps to the host, which services the ping
        // synchronously and writes the response into the shared page.
        self.regs.write32(reg::PING, file.handle);
        // SAFETY: the host wrote the response into this exclusive owned page
        // during the synchronous PING store; read it back as the ping struct.
        let response = unsafe { core::ptr::read_unaligned(va as *const AddressSpacePing) };
        *request = response;
        Ok(())
    }

    /// Allocates an aligned host-visible block, filling offset/phys_addr.
    fn allocate_block(&self, req: &mut AddressSpaceAllocateBlock) -> VfsResult<()> {
        self.regs.write32(reg::BLOCK_SIZE_LOW, req.size as u32);
        self.regs
            .write32(reg::BLOCK_SIZE_HIGH, (req.size >> 32) as u32);
        let status = run_command(&self.regs, cmd::ALLOCATE_BLOCK)?;
        if status != 0 {
            return Err(VfsError::NoMemory);
        }
        let offset = self.regs.read32(reg::BLOCK_OFFSET_LOW) as u64
            | ((self.regs.read32(reg::BLOCK_OFFSET_HIGH) as u64) << 32);
        req.offset = offset;
        req.phys_addr = self.area_base.as_usize() as u64 + offset;
        Ok(())
    }

    /// Validates and records a claimed shared region.
    fn claim(&self, file: &AsFile, req: AddressSpaceClaimShared) -> VfsResult<()> {
        if req.size == 0
            || req.offset.checked_add(req.size).is_none()
            || req.offset + req.size > self.area_size
        {
            return Err(VfsError::InvalidInput);
        }
        file.claimed.lock().insert(req.offset, req.size);
        Ok(())
    }
}

impl<R: AsRegs + 'static> DeviceFileOps for AddressSpaceDevice<R> {
    fn open(&self, _inode: &VfsInode, file: &mut VfsFileBuilder) -> VfsResult<()> {
        let handle = self.gen_handle()?;
        let ping_page = alloc_zeroed_pages_exact_ref(1, PAGE_SIZE_4K, UsageKind::Dma)
            .map_err(|_| VfsError::NoMemory)?;
        file.set_private_data(Arc::new(Mutex::new(AsFile {
            handle,
            ping_page,
            claimed: Mutex::new(BTreeMap::new()),
        })));
        Ok(())
    }

    fn ioctl(&self, file: &VfsFile, _cred: &kcred::Cred, cmd: u32, arg: usize) -> VfsResult<usize> {
        let state = file
            .private_data_get::<Mutex<AsFile>>()
            .ok_or(VfsError::NoSuchDevice)?;
        let file_state = state.lock();
        match cmd {
            ioctl::ALLOCATE_BLOCK => {
                let mut req = UserPtr::<AddressSpaceAllocateBlock>::from(arg)
                    .read_vm()
                    .map_err(|_| VfsError::BadAddress)?;
                self.allocate_block(&mut req)?;
                UserPtr::from(arg)
                    .write_vm(req)
                    .map_err(|_| VfsError::BadAddress)?;
                Ok(0)
            }
            ioctl::DEALLOCATE_BLOCK => {
                let offset = UserPtr::<u64>::from(arg)
                    .read_vm()
                    .map_err(|_| VfsError::BadAddress)?;
                self.regs.write32(reg::BLOCK_OFFSET_LOW, offset as u32);
                self.regs
                    .write32(reg::BLOCK_OFFSET_HIGH, (offset >> 32) as u32);
                run_command(&self.regs, cmd::DEALLOCATE_BLOCK)?;
                file_state.claimed.lock().remove(&offset);
                Ok(0)
            }
            ioctl::CLAIM_SHARED => {
                let req = UserPtr::<AddressSpaceClaimShared>::from(arg)
                    .read_vm()
                    .map_err(|_| VfsError::BadAddress)?;
                self.claim(&file_state, req)?;
                Ok(0)
            }
            ioctl::UNCLAIM_SHARED => {
                let offset = UserPtr::<u64>::from(arg)
                    .read_vm()
                    .map_err(|_| VfsError::BadAddress)?;
                file_state.claimed.lock().remove(&offset);
                Ok(0)
            }
            ioctl::PING => {
                let mut req = UserPtr::<AddressSpacePing>::from(arg)
                    .read_vm()
                    .map_err(|_| VfsError::BadAddress)?;
                self.ping(&file_state, &mut req)?;
                UserPtr::from(arg)
                    .write_vm(req)
                    .map_err(|_| VfsError::BadAddress)?;
                Ok(0)
            }
            _ => Err(VfsError::NotATty),
        }
    }

    fn mmap(&self, _file: &VfsFile, mapper: &mut dyn MmapMapper) -> VfsResult<()> {
        let offset = mapper.offset() as u64;
        let length = mapper.length() as u64;
        if length == 0 || offset.checked_add(length).is_none() || offset + length > self.area_size {
            return Err(VfsError::InvalidInput);
        }
        let start = self
            .area_base
            .add_checked(offset as usize)
            .ok_or(VfsError::InvalidInput)?;
        // The area BAR is host-backed RAM mapped into guest physical space at
        // boot and outlives every mapping; nothing extra to keep alive.
        mapper.map_physical(PhysAddrRange::from_start_size(start, length as usize))
    }

    fn release(&self, _inode: &VfsInode, file: &VfsFile) -> VfsResult<()> {
        if let Some(state) = file.private_data_get::<Mutex<AsFile>>() {
            let handle = state.lock().handle;
            self.regs.write32(reg::HANDLE, handle);
            let _ = run_command(&self.regs, cmd::DESTROY_HANDLE);
        }
        Ok(())
    }
}

static_lock! {
    static AS_DEVICE: Mutex<Option<Arc<dyn DeviceFileOps>>> = Mutex::new(None);
}

/// Registers the live goldfish_address_space device (integration glue).
pub fn register_address_space_device(dev: Arc<dyn DeviceFileOps>) {
    *AS_DEVICE.lock() = Some(dev);
}

/// The live goldfish_address_space device, if registered.
pub fn address_space_device() -> Option<Arc<dyn DeviceFileOps>> {
    AS_DEVICE.lock().clone()
}

/// Builds a production device over a mapped control window + area BAR and
/// registers it.
///
/// # Safety
/// `regs_base` must be a mapped, exclusive goldfish_address_space control window
/// that stays valid for the kernel lifetime.
pub unsafe fn register_mmio_address_space_device(
    regs_base: usize,
    area_base: PhysAddr,
    area_size: u64,
) -> VfsResult<()> {
    // SAFETY: the caller guarantees a mapped, exclusive, lifetime-stable
    // control window.
    let regs = unsafe { MmioAsRegs::new(regs_base) };
    let dev = Arc::new(AddressSpaceDevice::new(regs, area_base, area_size));
    dev.publish_area();
    register_address_space_device(dev);
    Ok(())
}

unittest::path_mod_test!(tests, "../ut-tests/address_space.rs");
