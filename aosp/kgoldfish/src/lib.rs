// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Android emulator goldfish / ranchu device stubs for X-Kernel bring-up.
//!
//! # Status
//!
//! Minimal stubs so an Android emulator userspace can reach adb-shell:
//!
//! * [`GoldfishPipe`] (`/dev/goldfish_pipe`, `android_pipe`, `qemu_pipe`): opens
//!   succeed; transport ioctls answer `ENODEV` (no host qemud backend yet).
//! * [`pipe_v2`]: the goldfish pipe **v2** host-transport protocol (command
//!   framing, status→errno map, [`pipe_v2::HostChannel`] transport trait),
//!   unit-tested against a mock channel.
//! * [`pipe_transport`]: the MMIO/shared-page transport (`MmioHostChannel` +
//!   `GoldfishPipeDevice`) and the global device registry.
//! * [`wiring`]: the ranchu enumeration glue — maps the fixed goldfish-pipe
//!   MMIO window (`0xff001000`) and registers the live transport when
//!   `android.qemud=1` (emulator host). After registration the devfs node
//!   reaches the host gfxstream renderer; see `WIRING.md` §9.
//! * [`address_space`]: the `goldfish_address_space` PCI device
//!   (`/dev/goldfish_address_space`, vendor `0x607D` device `0xF153`) the ranchu
//!   graphics HALs' host memory allocator opens to claim host-visible buffers
//!   (G25b). Control-BAR allocator + synchronous host ping + area-BAR `mmap`.
//! * [`GoldfishSync`] (`/dev/goldfish_sync`): opens succeed; fence ioctls answer
//!   `ENODEV` (real swsync needs a public `io/drmdevice` sync_file constructor).
//! * [`IonDevice`] (`/dev/ion`): a real shim onto the dma-heap allocator
//!   (ALLOC/FREE/MAP/SHARE/IMPORT).
//! * [`QemuTrace`] (`/dev/qemu_trace`): optional no-op trace sink.
//!
//! Graphics (goldfish gralloc/HWC) is deferred to the Cuttlefish
//! `guest_swiftshader` path; these stubs only unblock init/HAL opens.
//!
//! # Ownership boundary
//!
//! These are X-Kernel Android bring-up shims, not portable hardware drivers:
//! they consume `kvfs` (device nodes / private data), `dmabuf` (heap + dma-buf
//! descriptors) and `kprocess`/`kcred` (calling credential / descriptor table).
//! Per `docs/ai/driver-subsystem-boundaries.md`, crates under `drivers/` must stay
//! OS-neutral, so host-side shims live here in `aosp/` alongside `kashmem` and
//! `kbinder`. devfs owns the node projection; this crate owns the device-op
//! state. See `WIRING.md` for the placement rationale and integration steps.
//!
//! # Configuration
//!
//! Selected by the devfs `goldfish` feature (wired to a `KFEAT_AOSP_GOLDFISH`
//! kfeat edge by the parent; see `WIRING.md`). Default off.

#![no_std]

extern crate alloc;

pub mod address_space;
pub mod handle;
pub mod ion;
pub mod pipe;
pub mod pipe_transport;
pub mod pipe_v2;
pub mod sync;
pub mod trace;
pub mod uapi;
pub mod wiring;

pub use ion::IonDevice;
pub use pipe::GoldfishPipe;
pub use pipe_transport::{
    GoldfishPipeDevice, MmioHostChannel, MmioRegs, PipeRegsAccess, pipe_device,
    register_pipe_device,
};
pub use sync::GoldfishSync;
pub use trace::QemuTrace;
