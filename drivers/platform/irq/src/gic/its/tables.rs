// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! ITS contiguous table sizing, allocation and BASER programming.
//!
//! Six boot-lifetime allocations are owned by [`ItsTables`]: command queue,
//! device table, collection table, LPI property table, per-CPU pending tables
//! and the ITT arena. Every allocation is exact contiguous `PageRef` memory;
//! no table is assembled from a `Vec` or writable heap buffer.

use arm_gic_driver::v3::{Its, ItsTableType};
use kalloc::{PageRef, UsageKind, alloc_zeroed_pages_exact_ref};
use memaddr::PAGE_SIZE_4K;

use super::super::lpi::{self, LpiTableError};

/// The vendored BASER field is 36 bits at bit 12, architected 40 bits at bit
/// 12; the byte-address ceiling is therefore 2^48 for this driver.
const BASER_PHYS_LIMIT: u64 = 1 << 48;
const BASER_ADDR_MASK: u64 = ((1u64 << 36) - 1) << 12;
const BASER_VALID: u64 = 1 << 63;
const BASER_SIZE_MASK: u64 = 0xff;
const BASER_PAGE_SIZE_MASK: u64 = 0b11 << 8;
const BASER_TYPE_MASK: u64 = 0b111 << 56;
const COMMAND_ALIGN: usize = 64 * 1024;
const TABLE_ALIGN: usize = 64 * 1024;
const ITT_ALIGN: usize = 256;
const PROPERTY_ALIGN: usize = 64 * 1024;
const PENDING_ALIGN: usize = 64 * 1024;
const LPI_BASE: usize = 8192;

/// Platform policy caps applied to the probed hardware widths.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ItsTablePolicy {
    pub(super) max_devices: usize,
    pub(super) max_vectors: usize,
    pub(super) cpus: usize,
}

/// Deterministic table sizing inputs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ItsTableSizing {
    lpi_count: usize,
    cpus: usize,
    max_devices: usize,
    max_vectors: usize,
    itt_entry_size: usize,
    device_entry_size: usize,
    collection_entry_size: usize,
    collections: u8,
}

impl ItsTableSizing {
    /// Derives the table plan from probed widths and platform policy.
    pub(super) fn from_caps(
        device_id_bits: u8,
        event_id_bits: u8,
        itt_entry_size: usize,
        device_entry_size: usize,
        collection_entry_size: usize,
        collections: u8,
        policy: ItsTablePolicy,
    ) -> Result<Self, TableError> {
        let lpi_end = 1usize
            .checked_shl(event_id_bits as u32)
            .ok_or(TableError::UnsupportedShape)?;
        let lpi_count = lpi_end.saturating_sub(LPI_BASE);
        if lpi_count == 0
            || policy.cpus == 0
            || policy.max_devices == 0
            || policy.max_vectors == 0
            || itt_entry_size == 0
            || device_entry_size == 0
            || collection_entry_size == 0
        {
            return Err(TableError::UnsupportedShape);
        }
        let hardware_devices = 1usize
            .checked_shl(device_id_bits as u32)
            .ok_or(TableError::UnsupportedShape)?;
        let hardware_vectors = 1usize
            .checked_shl(event_id_bits as u32)
            .ok_or(TableError::UnsupportedShape)?;
        let max_devices = policy.max_devices.min(hardware_devices);
        let max_vectors = policy.max_vectors.min(hardware_vectors);
        if max_devices == 0 || max_vectors == 0 {
            return Err(TableError::UnsupportedShape);
        }
        Ok(Self {
            lpi_count,
            cpus: policy.cpus,
            max_devices,
            max_vectors,
            itt_entry_size,
            device_entry_size,
            collection_entry_size,
            collections,
        })
    }

    fn command_bytes(self) -> usize {
        64 * 1024
    }

    fn property_bytes(self) -> Result<usize, TableError> {
        Ok(self.align(self.lpi_count, 64)?.max(64 * 1024))
    }

    fn pending_bytes(self) -> Result<usize, TableError> {
        self.pending_stride()?
            .checked_mul(self.cpus)
            .ok_or(TableError::Overflow)
    }

    fn pending_stride(self) -> Result<usize, TableError> {
        let bitmap = self.lpi_count.div_ceil(8);
        self.align(bitmap, PENDING_ALIGN)
            .map(|bytes| bytes.max(PENDING_ALIGN))
    }

    fn device_bytes(self) -> Result<usize, TableError> {
        let entries = self
            .max_devices
            .checked_next_power_of_two()
            .ok_or(TableError::Overflow)?;
        self.align(
            entries
                .checked_mul(self.device_entry_size)
                .ok_or(TableError::Overflow)?,
            TABLE_ALIGN,
        )
    }

    fn collection_bytes(self) -> Result<usize, TableError> {
        // GITS_TYPER.HCC is an encoded count-minus-one: QEMU reports raw 0
        // while a real MAPC(icid=0) completes, so at least one collection
        // exists. B2c therefore budgets HCC + 1, not a plain count. This
        // supersedes the earlier Linux-transcription reading.
        let collections = usize::from(self.collections).saturating_add(1);
        self.align(
            collections
                .checked_mul(self.collection_entry_size)
                .ok_or(TableError::Overflow)?,
            TABLE_ALIGN,
        )
    }

    pub(super) fn itt_entries(self) -> Result<usize, TableError> {
        self.max_vectors
            .checked_next_power_of_two()
            .map(|entries| entries.max(2))
            .ok_or(TableError::Overflow)
    }

    pub(super) fn itt_bytes_per_device(self) -> Result<usize, TableError> {
        self.align(
            self.itt_entries()?
                .checked_mul(self.itt_entry_size)
                .ok_or(TableError::Overflow)?,
            ITT_ALIGN,
        )
    }

    fn itt_bytes(self) -> Result<usize, TableError> {
        self.itt_bytes_per_device()?
            .checked_mul(self.max_devices)
            .ok_or(TableError::Overflow)
    }

    pub(super) fn total_bytes(self) -> Result<usize, TableError> {
        [
            self.command_bytes(),
            self.property_bytes()?,
            self.pending_bytes()?,
            self.device_bytes()?,
            self.collection_bytes()?,
            self.itt_bytes()?,
        ]
        .into_iter()
        .try_fold(0usize, |total, bytes| total.checked_add(bytes))
        .ok_or(TableError::Overflow)
    }

    fn align(self, value: usize, align: usize) -> Result<usize, TableError> {
        value
            .checked_add(align - 1)
            .map(|value| value & !(align - 1))
            .ok_or(TableError::Overflow)
    }

    #[cfg(unittest)]
    #[expect(clippy::unwrap_used, reason = "fixed QEMU sizing fixture cannot fail")]
    pub(super) fn qemu() -> Self {
        Self::from_caps(
            16,
            16,
            12,
            8,
            8,
            0,
            ItsTablePolicy {
                max_devices: 256,
                max_vectors: 2,
                cpus: 4,
            },
        )
        .unwrap()
    }

    #[cfg(unittest)]
    #[expect(
        clippy::unwrap_used,
        reason = "fixed RK3588 sizing fixture cannot fail"
    )]
    pub(super) fn rk3588() -> Self {
        Self::from_caps(
            16,
            16,
            12,
            8,
            8,
            8,
            ItsTablePolicy {
                max_devices: 64,
                max_vectors: 16,
                cpus: 8,
            },
        )
        .unwrap()
    }

    #[cfg(unittest)]
    #[expect(
        clippy::unwrap_used,
        reason = "fixed sizing fixture arithmetic cannot fail"
    )]
    pub(super) fn bytes(&self) -> (usize, usize, usize, usize, usize, usize, usize) {
        (
            self.command_bytes(),
            self.property_bytes().unwrap(),
            self.pending_bytes().unwrap(),
            self.device_bytes().unwrap(),
            self.collection_bytes().unwrap(),
            self.itt_bytes().unwrap(),
            self.total_bytes().unwrap(),
        )
    }
}

/// Failure in table sizing, allocation or programming.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum TableError {
    /// A probed width or policy cannot form a non-empty table plan.
    UnsupportedShape,
    /// A size calculation overflowed.
    Overflow,
    /// A contiguous page allocation failed.
    NoMemory,
    /// A table physical range crosses the 40-bit BASER field.
    AddressOutOfRange { table: &'static str },
    /// A table start is not aligned to its hardware requirement.
    Misaligned {
        table: &'static str,
        alignment: usize,
    },
    /// The ITS has no matching BASER type.
    MissingBaser { table: &'static str },
    /// A BASER write did not read back the programmed value.
    BaserReadback {
        table: &'static str,
        expected: u64,
        actual: u64,
    },
    /// Redistributor property/pending table programming failed.
    LpiTables(LpiTableError),
}

/// Register side used by the table programmer; production wraps the mapped ITS.
pub(super) trait TableRegisters {
    fn write_baser(&mut self, index: usize, value: u64);
    fn read_baser(&self, index: usize) -> u64;
    fn baser_type(&self, index: usize) -> Option<ItsTableType>;
}

impl TableRegisters for Its {
    fn write_baser(&mut self, index: usize, value: u64) {
        self.program_baser(index, value);
    }

    fn read_baser(&self, index: usize) -> u64 {
        self.baser(index)
    }

    fn baser_type(&self, index: usize) -> Option<ItsTableType> {
        Its::baser_type(self, index)
    }
}

/// Persistent owner of all six contiguous ITS table allocations.
pub(super) struct ItsTables {
    command: PageRef,
    device: PageRef,
    collection: PageRef,
    property: PageRef,
    pending: PageRef,
    itt: PageRef,
    sizing: ItsTableSizing,
}

impl ItsTables {
    /// Allocates and validates the six table regions. Partial allocations are
    /// dropped before an error escapes.
    pub(super) fn allocate(sizing: ItsTableSizing) -> Result<Self, TableError> {
        let command = allocate("command", sizing.command_bytes(), COMMAND_ALIGN)?;
        let property = allocate("property", sizing.property_bytes()?, PROPERTY_ALIGN)?;
        let pending = allocate("pending", sizing.pending_bytes()?, PENDING_ALIGN)?;
        let device = allocate("device", sizing.device_bytes()?, TABLE_ALIGN)?;
        let collection = allocate("collection", sizing.collection_bytes()?, TABLE_ALIGN)?;
        let itt = allocate("itt", sizing.itt_bytes()?, ITT_ALIGN)?;
        Ok(Self {
            command,
            device,
            collection,
            property,
            pending,
            itt,
            sizing,
        })
    }

    /// Programs and verifies the ITS device/collection BASERs.
    pub(super) fn program_its(&mut self, regs: &mut impl TableRegisters) -> Result<(), TableError> {
        let device_baser = find_baser(regs, ItsTableType::Device)
            .ok_or(TableError::MissingBaser { table: "device" })?;
        let collection_baser =
            find_baser(regs, ItsTableType::Collection).ok_or(TableError::MissingBaser {
                table: "collection",
            })?;
        program_baser(
            regs,
            device_baser,
            Its::baser_value(
                ItsTableType::Device,
                self.device.phys_addr().as_usize() as u64,
                self.device.page_count() * PAGE_SIZE_4K,
                self.sizing.device_entry_size,
            ),
            "device",
        )?;
        program_baser(
            regs,
            collection_baser,
            Its::baser_value(
                ItsTableType::Collection,
                self.collection.phys_addr().as_usize() as u64,
                self.collection.page_count() * PAGE_SIZE_4K,
                self.sizing.collection_entry_size,
            ),
            "collection",
        )
    }

    /// Programs the redistributor property/pending basers after the ITS tables
    /// are valid. No property entry is enabled.
    pub(super) fn program_lpi(&self) -> Result<(), TableError> {
        lpi::configure(
            self.property.phys_addr().as_usize() as u64,
            self.sizing.lpi_count.ilog2() as u8 + 1,
            self.pending.phys_addr().as_usize() as u64,
            self.sizing.pending_stride()?,
        )
        .map_err(TableError::LpiTables)
    }

    /// Command ring backing. The caller may only construct a queue while this
    /// `ItsTables` owner remains alive.
    pub(super) fn command_phys(&self) -> usize {
        self.command.phys_addr().as_usize()
    }

    /// Device table physical base.
    pub(super) fn device_phys(&self) -> usize {
        self.device.phys_addr().as_usize()
    }

    /// Collection table physical base.
    pub(super) fn collection_phys(&self) -> usize {
        self.collection.phys_addr().as_usize()
    }

    /// ITT arena physical base.
    pub(super) fn itt_phys(&self) -> usize {
        self.itt.phys_addr().as_usize()
    }

    /// LPI property table physical base and retained byte length.
    pub(super) fn property_window(&self) -> (usize, usize) {
        (
            self.property.phys_addr().as_usize(),
            self.property.page_count() * PAGE_SIZE_4K,
        )
    }

    /// Number of architectural LPIs represented by the property table.
    pub(super) fn lpi_count(&self) -> usize {
        self.sizing.lpi_count
    }

    /// Device/vector capacity used by the hardware-key allocators.
    pub(super) fn key_capacity(&self) -> (usize, usize) {
        (self.sizing.max_devices, self.sizing.max_vectors)
    }

    /// ITT slot physical base for one devid.
    pub(super) fn itt_device_phys(&self, devid: usize) -> Option<usize> {
        if devid >= self.sizing.max_devices {
            return None;
        }
        self.itt_phys()
            .checked_add(devid.checked_mul(self.sizing.itt_bytes_per_device().ok()?)?)
    }

    /// Device-table entry physical address for one devid.
    #[cfg(unittest)]
    pub(super) fn device_entry_phys(&self, devid: usize) -> Option<usize> {
        if devid >= self.sizing.max_devices {
            return None;
        }
        self.device_phys()
            .checked_add(devid.checked_mul(self.sizing.device_entry_size)?)
    }

    /// Sizing snapshot used by diagnostics.
    pub(super) fn sizing(&self) -> ItsTableSizing {
        self.sizing
    }
}

fn allocate(name: &'static str, bytes: usize, align: usize) -> Result<PageRef, TableError> {
    let pages = bytes.div_ceil(PAGE_SIZE_4K);
    let page = alloc_zeroed_pages_exact_ref(pages, align, UsageKind::Global)
        .map_err(|_| TableError::NoMemory)?;
    validate_table(name, page.phys_addr().as_usize() as u64, bytes, align)?;
    Ok(page)
}

#[cfg(unittest)]
pub(super) fn validate_for_test(phys: u64, bytes: usize, align: usize) -> Result<(), TableError> {
    validate_table("fixture", phys, bytes, align)
}

fn validate_table(
    name: &'static str,
    phys: u64,
    bytes: usize,
    align: usize,
) -> Result<(), TableError> {
    if !phys.is_multiple_of(align as u64) {
        return Err(TableError::Misaligned {
            table: name,
            alignment: align,
        });
    }
    phys.checked_add(bytes as u64)
        .ok_or(TableError::AddressOutOfRange { table: name })?;
    if phys >= BASER_PHYS_LIMIT {
        return Err(TableError::AddressOutOfRange { table: name });
    }
    Ok(())
}

fn find_baser(regs: &impl TableRegisters, kind: ItsTableType) -> Option<usize> {
    (0..8).find(|&index| regs.baser_type(index) == Some(kind))
}

fn program_baser(
    regs: &mut impl TableRegisters,
    index: usize,
    value: u64,
    table: &'static str,
) -> Result<(), TableError> {
    regs.write_baser(index, value);
    let actual = regs.read_baser(index);
    // Shareability/cache attributes may be sanitized. Address, page size,
    // page count, type and Valid must match: KVM reinterprets Size in 64 KiB
    // units after forcing PageSize=64K, so accepting a 4 KiB encoding would
    // make its save/restore scan run past the allocation.
    let check =
        BASER_ADDR_MASK | BASER_VALID | BASER_SIZE_MASK | BASER_PAGE_SIZE_MASK | BASER_TYPE_MASK;
    if actual & check != value & check {
        return Err(TableError::BaserReadback {
            table,
            expected: value,
            actual,
        });
    }
    Ok(())
}
