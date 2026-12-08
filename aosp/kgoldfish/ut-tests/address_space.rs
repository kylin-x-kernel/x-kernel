// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! goldfish_address_space device tests with a mock control window that
//! simulates the host: commands set STATUS, GEN_HANDLE returns a handle,
//! ALLOCATE_BLOCK returns an offset, and a PING store writes the response into
//! the published ping page (the synchronous host contract).

use alloc::{collections::BTreeMap, sync::Arc};

use kalloc::{UsageKind, alloc_zeroed_pages_exact_ref};
use ksync::Mutex;
use memaddr::{PAGE_SIZE_4K, PhysAddr};
use unittest::{assert, assert_eq, def_test};

use super::*;

/// Mock control window + host side effects.
struct MockAs {
    inner: Mutex<MockState>,
}

struct MockState {
    regs: BTreeMap<u32, u32>,
    ping_phys: u64,
}

impl MockAs {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(MockState {
                regs: BTreeMap::new(),
                ping_phys: 0,
            }),
        })
    }

    fn get(&self, off: u32) -> u32 {
        self.inner.lock().regs.get(&off).copied().unwrap_or(0)
    }
}

impl AsRegs for MockAs {
    fn read32(&self, off: u32) -> u32 {
        self.inner.lock().regs.get(&off).copied().unwrap_or(0)
    }

    fn write32(&self, off: u32, val: u32) {
        let mut st = self.inner.lock();
        st.regs.insert(off, val);
        match off {
            reg::COMMAND => {
                let status = match val {
                    cmd::GEN_HANDLE => {
                        st.regs.insert(reg::HANDLE, 42);
                        0
                    }
                    cmd::ALLOCATE_BLOCK => {
                        st.regs.insert(reg::BLOCK_OFFSET_LOW, 0x1000);
                        st.regs.insert(reg::BLOCK_OFFSET_HIGH, 0);
                        0
                    }
                    _ => 0,
                };
                st.regs.insert(reg::STATUS, status);
            }
            reg::PING_INFO_ADDR_LOW => {
                let high = st.regs.get(&reg::PING_INFO_ADDR_HIGH).copied().unwrap_or(0);
                st.ping_phys = (val as u64) | ((high as u64) << 32);
            }
            reg::PING_INFO_ADDR_HIGH => {
                let low = st.regs.get(&reg::PING_INFO_ADDR_LOW).copied().unwrap_or(0);
                st.ping_phys = (low as u64) | ((val as u64) << 32);
            }
            reg::PING => {
                // Host services the ping synchronously: write a response into
                // the published ping page (allocate command → offset/size, code 0).
                let phys = st.ping_phys;
                if phys != 0 {
                    let va = kaddr_layout::p2v(phys as usize);
                    // SAFETY: the ping page is live owned RAM published by the
                    // device; the host writes the response struct as its contract.
                    let ping = unsafe { &mut *(va as *mut AddressSpacePing) };
                    ping.offset = 0x2000;
                    ping.size = 0x1000;
                    ping.metadata = 0;
                }
            }
            _ => {}
        }
    }
}

fn test_file() -> AsFile {
    let ping_page = alloc_zeroed_pages_exact_ref(1, PAGE_SIZE_4K, UsageKind::Dma).unwrap();
    AsFile {
        handle: 1,
        ping_page,
        claimed: Mutex::new(BTreeMap::new()),
    }
}

#[def_test]
fn publish_area_writes_phys_start_and_page_size() {
    let mock = MockAs::new();
    let dev = AddressSpaceDevice::new(Arc::clone(&mock), PhysAddr::from(0x4_0000_0000usize), 16u64 << 30);
    dev.publish_area();
    assert_eq!(mock.get(reg::PHYS_START_LOW), 0);
    assert_eq!(mock.get(reg::PHYS_START_HIGH), 4);
    assert_eq!(mock.get(reg::GUEST_PAGE_SIZE), PAGE_SIZE_4K as u32);
}

#[def_test]
fn gen_handle_returns_host_handle() {
    let mock = MockAs::new();
    let dev = AddressSpaceDevice::new(Arc::clone(&mock), PhysAddr::from(0x4_0000_0000usize), 16u64 << 30);
    assert_eq!(dev.gen_handle().unwrap(), 42);
}

#[def_test]
fn allocate_block_fills_offset_and_phys_addr() {
    let mock = MockAs::new();
    let area = 0x4_0000_0000usize;
    let dev = AddressSpaceDevice::new(Arc::clone(&mock), PhysAddr::from(area), 16u64 << 30);
    let mut req = AddressSpaceAllocateBlock { size: 0x1000, offset: 0, phys_addr: 0 };
    dev.allocate_block(&mut req).unwrap();
    assert_eq!(req.offset, 0x1000);
    assert_eq!(req.phys_addr, area as u64 + 0x1000);
}

#[def_test]
fn claim_validates_region_bounds() {
    let mock = MockAs::new();
    let dev = AddressSpaceDevice::new(Arc::clone(&mock), PhysAddr::from(0x4_0000_0000usize), 0x10000);
    let file = test_file();
    assert!(dev.claim(&file, AddressSpaceClaimShared { offset: 0, size: 0x1000 }).is_ok());
    assert!(dev.claim(&file, AddressSpaceClaimShared { offset: 0, size: 0 }).is_err());
    assert!(dev.claim(&file, AddressSpaceClaimShared { offset: 0xF000, size: 0x2000 }).is_err());
    assert_eq!(file.claimed.lock().len(), 1);
}

#[def_test]
fn ping_round_trips_host_response() {
    let mock = MockAs::new();
    let dev = AddressSpaceDevice::new(Arc::clone(&mock), PhysAddr::from(0x4_0000_0000usize), 16u64 << 30);
    let file = test_file();
    let mut req = AddressSpacePing {
        offset: 0,
        size: 0x1000,
        metadata: 1,
        version: 40,
        wait_fd: 0,
        wait_flags: 0,
        direction: 0,
    };
    dev.ping(&file, &mut req).unwrap();
    assert_eq!(req.offset, 0x2000);
    assert_eq!(req.size, 0x1000);
    assert_eq!(req.metadata, 0);
}

#[def_test]
fn uapi_ioctl_numbers_match_iowr() {
    // _IOWR('G', nr, size): dir=3<<30 | size<<16 | 'G'<<8 | nr.
    assert_eq!(ioctl::ALLOCATE_BLOCK, (3u32 << 30) | (24 << 16) | (0x47 << 8) | 10);
    assert_eq!(ioctl::PING, (3u32 << 30) | (40 << 16) | (0x47 << 8) | 12);
    assert_eq!(ioctl::CLAIM_SHARED, (3u32 << 30) | (16 << 16) | (0x47 << 8) | 13);
}