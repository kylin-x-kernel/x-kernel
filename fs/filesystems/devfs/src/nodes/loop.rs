// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

use alloc::{format, string::ToString, sync::Arc, vec::Vec};
use core::{
    mem::{align_of, offset_of, size_of},
    sync::atomic::{AtomicU64, Ordering},
};

use kerrno::{KError, KResult, LinuxError};
use ksync::{Mutex, static_lock};
use kvfs::{FMode, NodeType, VfsError, VfsFile, VfsResult};
use linux_raw_sys::{
    ctypes::{c_char, c_int, c_uchar, c_ulong},
    loop_device::{
        __kernel_old_dev_t, LO_FLAGS_READ_ONLY, LOOP_CLR_FD, LOOP_GET_STATUS, LOOP_SET_FD,
        LOOP_SET_STATUS, loop_info,
    },
};
use posix_types::{UserPtr, UserRead, UserWrite};

static_lock! {
    static LOOP_VALIDATE_MUTEX: Mutex<()> = Mutex::new(());
}

/// State owned by one loop disk.
pub(crate) struct LoopDevice {
    number: u32,
    /// Underlying file for the loop device, if any.
    pub file: Mutex<Option<Arc<VfsFile>>>,
    /// Byte offset of the loop data within the backing file (`lo_offset`).
    /// Android apexd points this at the `apex_payload.img` inside the APEX
    /// zip; without it the loop reads the zip header and ext4 sees no magic.
    offset: AtomicU64,
    /// Byte size limit of the loop data (`lo_sizelimit`); 0 means the whole
    /// backing file beyond `offset`.
    size_limit: AtomicU64,
}

/// A `struct loop_info` carrier for `LOOP_GET_STATUS` and `LOOP_SET_STATUS`.
///
/// `linux_raw_sys::loop_device::loop_info` has four bytes of implicit padding
/// after `lo_number` on x86_64, and before `lo_init` elsewhere, plus four
/// trailing bytes on every target. Copying that type to user memory would expose
/// uninitialized kernel bytes, so this carrier models the gaps as explicit
/// fields that [`LoopInfo::zeroed`] sets to zero.
#[repr(C)]
#[derive(Clone, Copy, UserRead, UserWrite)]
pub(crate) struct LoopInfo {
    /// Loop device number.
    pub lo_number: c_int,
    #[cfg(target_arch = "x86_64")]
    abi_pad: u32,
    /// Device number of the backing file's filesystem.
    pub lo_device: __kernel_old_dev_t,
    /// Inode number of the backing file.
    pub lo_inode: c_ulong,
    /// Device number of the backing device.
    pub lo_rdevice: __kernel_old_dev_t,
    /// Byte offset of the data within the backing file.
    pub lo_offset: c_int,
    /// Encryption type; always zero here.
    pub lo_encrypt_type: c_int,
    /// Encryption key size; always zero here.
    pub lo_encrypt_key_size: c_int,
    /// `LO_FLAGS_*` bits.
    pub lo_flags: c_int,
    /// Backing file name.
    pub lo_name: [c_char; 64],
    /// Encryption key.
    pub lo_encrypt_key: [c_uchar; 32],
    #[cfg(not(target_arch = "x86_64"))]
    abi_pad: u32,
    /// Opaque initialization values.
    pub lo_init: [c_ulong; 2],
    /// Reserved bytes.
    pub reserved: [c_char; 4],
    abi_pad_tail: u32,
}

const _: () = {
    assert!(size_of::<LoopInfo>() == size_of::<loop_info>());
    assert!(align_of::<LoopInfo>() == align_of::<loop_info>());
    assert!(offset_of!(LoopInfo, lo_device) == offset_of!(loop_info, lo_device));
    assert!(offset_of!(LoopInfo, lo_flags) == offset_of!(loop_info, lo_flags));
    assert!(offset_of!(LoopInfo, lo_encrypt_key) == offset_of!(loop_info, lo_encrypt_key));
    assert!(offset_of!(LoopInfo, lo_init) == offset_of!(loop_info, lo_init));
    assert!(offset_of!(LoopInfo, reserved) == offset_of!(loop_info, reserved));
};

impl LoopInfo {
    /// Returns a value with every field, including padding, set to zero.
    pub(crate) const fn zeroed() -> Self {
        Self {
            lo_number: 0,
            #[cfg(target_arch = "x86_64")]
            abi_pad: 0,
            lo_device: 0,
            lo_inode: 0,
            lo_rdevice: 0,
            lo_offset: 0,
            lo_encrypt_type: 0,
            lo_encrypt_key_size: 0,
            lo_flags: 0,
            lo_name: [0; 64],
            lo_encrypt_key: [0; 32],
            #[cfg(not(target_arch = "x86_64"))]
            abi_pad: 0,
            lo_init: [0; 2],
            reserved: [0; 4],
            abi_pad_tail: 0,
        }
    }
}

impl LoopDevice {
    /// Creates an unbound loop device.
    pub(crate) fn new(number: u32) -> Self {
        Self {
            number,
            file: Mutex::new(None),
            offset: AtomicU64::new(0),
            size_limit: AtomicU64::new(0),
        }
    }

    /// Effective byte length of the loop data given the current offset and
    /// size limit against the backing file size.
    fn effective_len(&self, file_len: u64) -> u64 {
        let offset = self.offset.load(Ordering::Relaxed);
        let available = file_len.saturating_sub(offset);
        let limit = self.size_limit.load(Ordering::Relaxed);
        if limit == 0 {
            available
        } else {
            available.min(limit)
        }
    }

    /// Returns the current loop configuration.
    pub(crate) fn get_info(&self, block_device: &block::BlockDevice) -> KResult<LoopInfo> {
        if self.file.lock().is_none() {
            return Err(KError::from(LinuxError::ENXIO));
        }
        let mut info = LoopInfo::zeroed();
        info.lo_number = self.number as _;
        if block_device.is_read_only() {
            info.lo_flags = LO_FLAGS_READ_ONLY as c_int;
        }
        Ok(info)
    }

    /// Applies loop configuration fields supported by this driver.
    pub(crate) fn set_info(&self, src: LoopInfo) -> KResult<()> {
        if src.lo_offset < 0 || !(src.lo_offset as u64).is_multiple_of(512) {
            return Err(KError::InvalidInput);
        }
        self.offset.store(src.lo_offset as u64, Ordering::Relaxed);
        self.size_limit.store(0, Ordering::Relaxed);
        Ok(())
    }

    /// Returns the currently bound backing file.
    pub(crate) fn clone_file(&self) -> VfsResult<Arc<VfsFile>> {
        self.file
            .lock()
            .clone()
            .ok_or(KError::from(LinuxError::ENXIO))
    }

    fn validate_backing_file(
        &self,
        file: &Arc<VfsFile>,
        block_device: &block::BlockDevice,
    ) -> VfsResult<()> {
        let mut current = file.clone();
        loop {
            if !matches!(
                current.node_type(),
                NodeType::RegularFile | NodeType::BlockDevice
            ) {
                return Err(KError::InvalidInput);
            }
            if current.node_type() != NodeType::BlockDevice || current.inode().rdev().major() != 7 {
                return Ok(());
            }
            if current.inode().rdev() == block_device.device_number() {
                return Err(KError::BadFileDescriptor);
            }
            let number = usize::try_from(current.inode().rdev().minor())
                .map_err(|_| KError::InvalidInput)?;
            current = LOOP_DEVICES
                .lock()
                .get(number)
                .cloned()
                .ok_or(KError::InvalidInput)?
                .clone_file()
                .map_err(|_| KError::InvalidInput)?;
        }
    }

    fn ioctl_impl(
        &self,
        block_device: &block::BlockDevice,
        mode: block::BlockOpenMode,
        cmd: u32,
        arg: usize,
        has_sys_admin: bool,
    ) -> VfsResult<usize> {
        match cmd {
            LOOP_SET_FD => {
                let fd = arg as i32;
                if fd < 0 {
                    return Err(KError::BadFileDescriptor);
                }
                let _validation = LOOP_VALIDATE_MUTEX.lock();
                let file = kprocess::current_files().get_file(fd)?;
                self.validate_backing_file(&file, block_device)?;
                let capacity = file.size() / 512;
                let read_only = !file.mode().contains(FMode::WRITE)
                    || !mode.contains(block::BlockOpenMode::WRITE);
                let mut backing = self.file.lock();
                if backing.is_some() {
                    return Err(KError::ResourceBusy);
                }
                // A new backing file starts at offset 0 with no size limit;
                // LOOP_SET_STATUS64 may narrow both afterwards.
                self.offset.store(0, Ordering::Relaxed);
                self.size_limit.store(0, Ordering::Relaxed);
                let old_read_only = block_device.is_read_only();
                block_device.set_disk_read_only(read_only)?;
                let backing_path = file.path().absolute_path().ok().map(|p| p.to_string());
                *backing = Some(file);
                if block_device.set_capacity(capacity).is_err() {
                    *backing = None;
                    block_device.set_disk_read_only(old_read_only)?;
                    return Err(KError::InvalidInput);
                }
                fs_block::loopdev::set_loop_backing_file(block_device.disk().name(), backing_path);
                block_device.disk().inc_diskseq();
            }
            LOOP_CLR_FD => {
                let _validation = LOOP_VALIDATE_MUTEX.lock();
                let mut backing = self.file.lock();
                if backing.is_none() {
                    return Err(KError::from(LinuxError::ENXIO));
                }
                block_device
                    .set_capacity(0)
                    .map_err(|_| KError::InvalidInput)?;
                *backing = None;
                fs_block::loopdev::set_loop_backing_file(block_device.disk().name(), None);
                self.offset.store(0, Ordering::Relaxed);
                self.size_limit.store(0, Ordering::Relaxed);
                block_device.set_disk_read_only(false)?;
                block_device.disk().inc_diskseq();
            }
            LOOP_GET_STATUS => {
                UserPtr::<LoopInfo>::from(arg).write_vm(self.get_info(block_device)?)?;
            }
            LOOP_SET_STATUS => {
                if !mode.contains(block::BlockOpenMode::WRITE) && !has_sys_admin {
                    return Err(KError::from(LinuxError::EPERM));
                }
                self.set_info(UserPtr::<LoopInfo>::from(arg).read_vm()?)?;
                let file_len = self.file.lock().as_ref().map_or(0, |file| file.size());
                let capacity = self.effective_len(file_len) / 512;
                block_device
                    .set_capacity(capacity)
                    .map_err(|_| KError::InvalidInput)?;
                block_device.disk().inc_diskseq();
            }
            linux_raw_sys::loop_device::LOOP_SET_STATUS64 => {
                let info = UserPtr::<LoopInfo64>::from(arg).read_vm()?;
                // Linux requires lo_offset aligned to the logical block size.
                if !info.lo_offset.is_multiple_of(512) {
                    return Err(KError::InvalidInput);
                }
                let file_len = self.file.lock().as_ref().map_or(0, |file| file.size());
                self.offset.store(info.lo_offset, Ordering::Relaxed);
                self.size_limit.store(info.lo_sizelimit, Ordering::Relaxed);
                if info.lo_flags & LO_FLAGS_READ_ONLY as u32 != 0 {
                    block_device.set_disk_read_only(true)?;
                }
                let capacity = self.effective_len(file_len) / 512;
                block_device
                    .set_capacity(capacity)
                    .map_err(|_| KError::InvalidInput)?;
                block_device.disk().inc_diskseq();
            }
            linux_raw_sys::loop_device::LOOP_GET_STATUS64 => {
                UserPtr::<LoopInfo64>::from(arg).write_vm(LoopInfo64::zeroed(self.number))?;
            }
            linux_raw_sys::ioctl::BLKFLSBUF => {
                // apexd flushes the loop device after LOOP_SET_STATUS64.
                if let Some(file) = self.file.lock().clone() {
                    file.fsync(false).map_err(|_| KError::Io)?;
                }
            }
            linux_raw_sys::ioctl::BLKRRPART => {}
            linux_raw_sys::loop_device::LOOP_SET_BLOCK_SIZE => {
                // Bring-up: accept the requested logical block size; the loop
                // transfer path uses 512-byte sectors regardless.
                let _bs = arg;
            }
            _ => return Err(KError::NotATty),
        }
        Ok(0)
    }
}

impl block::BlockDeviceOperations for LoopDevice {
    fn num_blocks(&self) -> u64 {
        self.file
            .lock()
            .as_ref()
            .map_or(0, |file| self.effective_len(file.size()) / 512)
    }

    fn block_size(&self) -> usize {
        512
    }

    fn ioctl(
        &self,
        device: &block::BlockDevice,
        mode: block::BlockOpenMode,
        cmd: u32,
        arg: usize,
        has_sys_admin: bool,
    ) -> KResult<usize> {
        self.ioctl_impl(device, mode, cmd, arg, has_sys_admin)
    }
}

// Linux keeps loop instances independently of devtmpfs dentries. The block
// objects are therefore created once and each devfs mount only projects them.
/// `struct loop_info64` carrier (Linux `loop_device.h`). Used by
/// `LOOP_SET_STATUS64` / `LOOP_GET_STATUS64` (Android apexd).
#[repr(C)]
#[derive(Clone, Copy, UserRead, UserWrite)]
struct LoopInfo64 {
    lo_device: u64,
    lo_inode: u64,
    lo_rdevice: u64,
    lo_offset: u64,
    lo_sizelimit: u64,
    lo_number: u32,
    lo_encrypt_type: u32,
    lo_encrypt_key_size: u32,
    lo_flags: u32,
    lo_file_name: [u8; 64],
    lo_crypt_name: [u8; 64],
    lo_encrypt_key: [u8; 32],
    lo_init: [u64; 2],
}

impl LoopInfo64 {
    fn zeroed(number: u32) -> Self {
        Self {
            lo_device: 0,
            lo_inode: 0,
            lo_rdevice: 0,
            lo_offset: 0,
            lo_sizelimit: 0,
            lo_number: number,
            lo_encrypt_type: 0,
            lo_encrypt_key_size: 0,
            lo_flags: 0,
            lo_file_name: [0; 64],
            lo_crypt_name: [0; 64],
            lo_encrypt_key: [0; 32],
            lo_init: [0; 2],
        }
    }
}

static_lock! {
    static LOOP_DEVICES: Mutex<Vec<Arc<LoopDevice>>> = Mutex::new(Vec::new());
}

/// Allocates and publishes one loop disk at `number` (major 7). Fallible so
/// `LOOP_CTL_GET_FREE` can grow the pool dynamically like Linux `loop_add`.
fn alloc_loop_device(number: u32) -> VfsResult<Arc<LoopDevice>> {
    let device = Arc::new(LoopDevice::new(number));
    let disk = block::Gendisk::alloc_mq(format!("loop{number}"), 7, number, 1, device.clone())
        .map_err(|_| VfsError::NoMemory)?;
    block::add_disk(disk).map_err(|_| VfsError::NoMemory)?;
    Ok(device)
}

pub(crate) fn init_devices() {
    let mut devices = LOOP_DEVICES.lock();
    if devices.is_empty() {
        for number in 0..16 {
            #[expect(
                clippy::expect_used,
                reason = "CG-021-no-panic-on-reachable-failure: Fatal boot: the preallocated loop \
                          pool uses fixed valid block size and unique major 7 minors 0..15"
            )]
            let device = alloc_loop_device(number).expect("preallocated loop device");
            devices.push(device);
        }
    }
}

impl block::BlkMqOperations for LoopDevice {
    fn queue_rq(&self, mut request: block::Request) {
        let file = self.file.lock().clone();
        let offset = self.offset.load(Ordering::Relaxed);
        let result = match file {
            None if request.operation() == block::BioOperation::Flush => Ok(()),
            None => Err(block::DriverError::BadState),
            Some(file) => loop_transfer(&mut request, &file, offset),
        };
        request.complete(result);
    }
}

fn loop_transfer(request: &mut block::Request, file: &VfsFile, offset: u64) -> block::DriverResult {
    let operation = request.operation();
    if operation == block::BioOperation::Flush {
        return file.fsync(false).map_err(|_| block::DriverError::Io);
    }
    let mut position = request
        .sector()
        .checked_mul(512)
        .and_then(|byte| byte.checked_add(offset))
        .ok_or(block::DriverError::InvalidInput)?;
    let mut buffers = RequestIter::new(request);
    let expected = buffers.remaining;
    let count = match operation {
        block::BioOperation::Read => {
            file.read_iter_from(&mut iov_iter::iov_iter_dest(&mut buffers), &mut position)
        }
        block::BioOperation::Write => {
            file.write_iter_from(&mut iov_iter::iov_iter_source(&mut buffers), &mut position)
        }
        block::BioOperation::Flush => unreachable!(),
    }
    .map_err(|_| block::DriverError::Io)?;
    if count == expected {
        Ok(())
    } else {
        Err(block::DriverError::Io)
    }
}

// Borrowed bvec cursor for a single backing-file operation. The request retains
// every owner; only slice descriptors are collected, never a payload-sized copy.
struct RequestIter<'a> {
    vectors: Vec<block::BioVecRef<'a>>,
    index: usize,
    offset: usize,
    remaining: usize,
}

impl<'a> RequestIter<'a> {
    fn new(request: &'a mut block::Request) -> Self {
        let vectors: Vec<_> = request.vectors_mut().collect();
        let remaining = vectors.iter().map(|vector| vector.bytes().len()).sum();
        Self {
            vectors,
            index: 0,
            offset: 0,
            remaining,
        }
    }

    fn advance(&mut self, count: usize) {
        self.offset += count;
        self.remaining -= count;
        if self.offset == self.vectors[self.index].bytes().len() {
            self.index += 1;
            self.offset = 0;
        }
    }

    fn rewind(&mut self, count: usize) -> KResult<()> {
        let (mut index, mut offset, mut left) = (self.index, self.offset, count);
        while left > offset {
            left -= offset;
            index = index.checked_sub(1).ok_or(KError::InvalidInput)?;
            offset = self.vectors[index].bytes().len();
        }
        self.index = index;
        self.offset = offset - left;
        self.remaining += count;
        Ok(())
    }
}

impl iov_iter::IovSource for RequestIter<'_> {
    fn count(&self) -> usize {
        self.remaining
    }

    fn copy_from_iter(&mut self, dst: &mut [u8]) -> KResult<usize> {
        let mut copied = 0;
        while copied < dst.len() && self.remaining != 0 {
            let bytes = &self.vectors[self.index].bytes()[self.offset..];
            let count = bytes.len().min(dst.len() - copied);
            dst[copied..copied + count].copy_from_slice(&bytes[..count]);
            copied += count;
            self.advance(count);
        }
        Ok(copied)
    }

    fn revert(&mut self, count: usize) -> KResult<()> {
        self.rewind(count)
    }
}

impl iov_iter::IovSink for RequestIter<'_> {
    fn count(&self) -> usize {
        self.remaining
    }

    fn copy_to_iter_nofault(&mut self, src: &[u8]) -> KResult<usize> {
        self.copy_to_iter(src)
    }

    fn copy_to_iter(&mut self, src: &[u8]) -> KResult<usize> {
        let mut copied = 0;
        while copied < src.len() && self.remaining != 0 {
            let bytes = &mut self.vectors[self.index]
                .bytes_mut()
                .map_err(|_| KError::InvalidInput)?[self.offset..];
            let count = bytes.len().min(src.len() - copied);
            bytes[..count].copy_from_slice(&src[copied..copied + count]);
            copied += count;
            self.advance(count);
        }
        Ok(copied)
    }

    fn revert(&mut self, count: usize) -> KResult<()> {
        self.rewind(count)
    }
}

unittest::path_mod_test!(tests, "../../ut-tests/loop.rs");

/// `/dev/loop-control` (misc 10:237): loop device allocation control.
///
/// Android apexd opens `/dev/loop-control` and issues `LOOP_CTL_GET_FREE` to
/// obtain a free loop device before `LOOP_SET_FD` on `/dev/loopN`. Without this
/// node apexd cannot activate APEX packages and init aborts second stage.
const LOOP_CONTROL: kvfs::DeviceId = kvfs::DeviceId::new(10, 237);

struct LoopControl;

/// Returns a free loop minor, growing the pool if every device is bound
/// (Linux `loop_ctl_get_free` → `loop_add`).
fn loop_ctl_get_free() -> VfsResult<usize> {
    let mut devices = LOOP_DEVICES.lock();
    for (index, device) in devices.iter().enumerate() {
        if device.file.lock().is_none() {
            return Ok(index);
        }
    }
    let number = u32::try_from(devices.len()).map_err(|_| VfsError::NoMemory)?;
    let device = alloc_loop_device(number)?;
    devices.push(device);
    Ok(number as usize)
}

/// Ensures a loop device exists at `number`, growing the pool as needed
/// (Linux `loop_ctl_add`).
fn loop_ctl_add(number: usize) -> VfsResult<usize> {
    let mut devices = LOOP_DEVICES.lock();
    while devices.len() <= number {
        let next = u32::try_from(devices.len()).map_err(|_| VfsError::NoMemory)?;
        let device = alloc_loop_device(next)?;
        devices.push(device);
    }
    Ok(number)
}

impl kvfs::DeviceFileOps for LoopControl {
    fn ioctl(
        &self,
        _file: &VfsFile,
        _cred: &kcred::Cred,
        cmd: u32,
        arg: usize,
    ) -> VfsResult<usize> {
        match cmd {
            linux_raw_sys::loop_device::LOOP_CTL_GET_FREE => loop_ctl_get_free(),
            linux_raw_sys::loop_device::LOOP_CTL_ADD => loop_ctl_add(arg),
            linux_raw_sys::loop_device::LOOP_CTL_REMOVE => Ok(arg),
            _ => Err(VfsError::NotATty),
        }
    }
}

/// Registers `/dev/loop-control`. Called from devfs root construction.
pub(crate) fn add_control(root: &mut kvfs::DirMapping, fs: alloc::sync::Arc<kvfs::SimpleFs>) {
    let ops = alloc::sync::Arc::new(LoopControl);
    let _ = kvfs::cdev_add_named(
        LOOP_CONTROL,
        "loop-control".into(),
        "misc".into(),
        ops.clone(),
    );
    crate::add_device_entry(
        root,
        "loop-control",
        crate::DeviceFile::new_character(fs, LOOP_CONTROL, ops),
    );
}
