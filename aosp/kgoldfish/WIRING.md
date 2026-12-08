# kgoldfish — WIRING (parent integration steps)

This crate is created and the devfs node is wired, but the workspace / Kconfig /
kfeat edges are parent-owned. Apply the following to build and enable it.

## 1. Placement rationale (boundary decision)

The task suggested `drivers/devices/goldfish`. Per
`docs/ai/driver-subsystem-boundaries.md`, crates under `drivers/` must stay
**OS-neutral** and must not depend on host crates (`kvfs`, `kprocess`, `dmabuf`,
…). These goldfish stubs are host-side Android bring-up shims that consume
`kvfs`/`dmabuf`/`kprocess`, exactly like `aosp/kashmem` and `aosp/kbinder` (the
`io/dmabuf` lib.rs doc states the same rule: host-side shims live outside
`drivers/`). They are therefore placed in **`aosp/kgoldfish`**. No reusable
hardware-driver logic is introduced, so no `drivers/contracts/goldfish` contract
is needed. If a portable goldfish transport is ever written, it goes under
`drivers/` against contracts and this crate becomes the host adapter.

## 2. root Cargo.toml

```toml
[workspace]
members = [
    # ...
    "aosp/kgoldfish",
]

[workspace.dependencies]
# Internal: Android (AOSP)
kgoldfish = { path = "aosp/kgoldfish" }
```

## 3. aosp/Kconfig

```kconfig
source "aosp/kgoldfish/Kconfig"
```

(`KFEAT_AOSP_GOLDFISH`, depends on `KFEAT_FS`, default n → cargo feature
`aosp_goldfish` via xconfig.)

## 4. api/kfeat/Cargo.toml

```toml
[features]
aosp_goldfish = ["dep:kgoldfish", "devfs/goldfish"]

[dependencies]
kgoldfish = { workspace = true, optional = true }
```

Add `"kgoldfish"` to `[package.metadata.cargo-shear] ignored` (feature-edge
selection, no direct code reference in kfeat).

## 5. devfs (already done in this change)

- `Cargo.toml`: `goldfish = ["dep:kgoldfish"]` feature + `kgoldfish` optional dep.
- `src/nodes/goldfish.rs`: registers `/dev/goldfish_pipe` (+ `android_pipe` /
  `qemu_pipe` symlinks), `/dev/goldfish_sync`, `/dev/ion`, `/dev/qemu_trace`.
- `src/nodes/mod.rs` + `src/root.rs`: `#[cfg(feature = "goldfish")]` wiring.
- `tty_nodes.rs` was NOT touched.

## 6. Enable for bring-up

Add `KFEAT_AOSP_GOLDFISH=y` to the x86_64 defconfig used by
`scripts/android/emulator-run.sh` (alongside the other AOSP KFEATs).

## 7. Verification (parent)

```bash
make build && make clippy && make dylint
make unittest UNITTEST_CRATE=kgoldfish,devfs
```

## 8. Follow-ups (not this change)

- Real `goldfish_pipe` host transport (qemud) — needs a host backend contract.
- Real `goldfish_sync` swsync — expose a public `io/drmdevice` sync_file
  constructor (currently `pub(crate)`), then back fence create/merge with it.
- ION heap selection / custom ioctls if a HAL requires them.
- cpuctl (cgroup v1 EAS/uclamp compat) and zram are disabled script-side for
  bring-up; graphics deferred to Cuttlefish `guest_swiftshader`.

## 9. Goldfish pipe v2 host transport (G25, parent wiring)

`src/pipe_v2.rs` lands the **protocol logic** of the emulator's goldfish pipe v2
device (`PIPE_CURRENT_DEVICE_VERSION = 2`): command framing (`encode_header`,
`encode_rw_params`), the status→errno map (`status_to_result`), poll/wake flag
decoding, and the `HostChannel` transport trait. It is pure and unit-tested
(`ut-tests/pipe_v2.rs`, mock channel). The constants mirror Linux
`drivers/platform/goldfish/goldfish_pipe_qemu.h`.

What remains is the **enumeration + register mapping + IRQ**, which is
parent-owned because it touches `arch/khal`/`boot`/`drivers`/`devfs` (outside
this crate's boundary). The **transport itself is now landed** in
`src/pipe_transport.rs` (`MmioHostChannel` implementing `HostChannel` over a
mapped register window + device-level shared pages, `GoldfishPipeDevice`
`DeviceFileOps` with the per-open lifecycle, and a global registry). It is
unit-tested with a mock register window that simulates host completion
(`ut-tests/pipe_transport.rs`, 5 tests). The parent glue still must:

1. Enumerate the goldfish pipe device on the ranchu machine (MMIO base + IRQ).
   The emulator presents it via the ranchu device model; X-Kernel currently
   enumerates via ACPI. The base address/IRQ must reach a `HostChannel` impl.
2. Map the ranchu goldfish-pipe MMIO window (`ioremap`) and register the
   completion IRQ (the IRQ handler drains `GET_SIGNALLED` / the signalled buffer
   and wakes pipe waiters). The bring-up transport polls the shared status word
   instead of relying on the IRQ, so the IRQ is an optimization, not a
   prerequisite for command completion.
3. Call `unsafe { kgoldfish::pipe_transport::register_mmio_pipe_device(base) }`
   with the mapped register-window kernel VA. This builds the `MmioHostChannel`
   (allocates + publishes the shared pages, handshakes `VERSION`), wraps it in a
   `GoldfishPipeDevice` and registers it. The `GoldfishPipe` devfs node then
   delegates every operation to it; until registration it keeps answering
   `ENODEV`. Registration also spawns the always-on `pipepoll` thread (G47,
   G49): `GoldfishPipeDevice` implements `register_poll` against a device
   `PollSet`, and the thread every 2 ms drains the device signalled-pipe buffer
   (`drain_signalled` -> `GET_SIGNALLED`) into per-pipe cached wake flags, waking
   the `PollSet` **only on a real host signal** with a registered waiter. `poll`
   reports readiness from that cache (READ->IN, WRITE->OUT, CLOSED->HUP), not a
   synchronous host `Poll` round-trip. Without `register_poll` the default no-op
   left surfaceflinger epoll asleep forever (§67); the G47 unconditional wake
   plus always-ready synchronous `Poll` then spun the render thread (G49,
   §63.5), fixed by the edge-driven cached readiness. The IRQ-driven
   signalled-buffer drain remains the Linux-faithful optimization that would
   replace the periodic drain.

Items 2–5 of the original plan (submit/shared-pages/per-open lifecycle/stub
delegation) are implemented in `src/pipe_transport.rs`. The read/write
scatter-gather uses the **kernel buffer's** direct-map physical addresses
(`kaddr_layout::v2p` per page): the VFS `read`/`write` path already copies
user↔kernel, so no user-page pinning is needed for bring-up.

### 9.1 Enumeration glue — LANDED (G25)

The enumeration + mapping + registration glue is now landed in
`src/wiring.rs` (an `init_array` hook, runs after `memspace` is up, before
PID 1). Key bring-up facts, verified against the emulator host:

* **Fixed platform MMIO, not setup_data/PCI.** The ranchu **x86** machine
  (`hw/i386/pc_piix.c` + `include/hw/acpi/goldfish_defs.h`) creates the goldfish
  devices at fixed addresses: `goldfish_pipe` = `0xff001000` (size `0x2000`,
  IRQ 18). The earlier assumption that the base arrives via a `setup_data`
  `SETUP_DTB` was **disproved empirically** (`boot_params.setup_data == 0` under
  the emulator host); the setup_data DTB only carries the fstab, not goldfish.
  `src/wiring.rs` therefore maps the fixed `RANCHU_PIPE_BASE` directly.
* **Version handshake writes 4.** The ranchu device selects the v2 protocol
  only when the written driver version is `>= MAX_SUPPORTED_DRIVER_VERSION`
  (4); writing 2 (or the v1 sentinel 0) makes it fall back to the v1 device.
  `pipe_v2::PIPE_DRIVER_VERSION` is therefore **4** (the Linux xv2 driver
  value), not 2. `wiring.rs` probes write-then-read before publishing pages so a
  missing backend fails gracefully.
* **Named misc node for ueventd visibility.** `devfs/nodes/goldfish.rs`
  registers `goldfish_pipe` via `cdev_add_named(10:58, "goldfish_pipe", "misc")`
  so sysfs projects `/sys/devices/virtual/misc/goldfish_pipe/{dev,uevent}` and
  ueventd recreates `/dev/goldfish_pipe` after init overmounts `/dev` with
  tmpfs. Without the named identity the node is hidden and the graphics HALs
  fail to open it (`ENOENT`).
* **Gating.** The hook only runs when `android.qemud=1` is on the cmdline (the
  emulator host); plain QEMU q35 has no device at this address and stays inert.
  It avoids `kruntime` (which would form a `devfs → kgoldfish → kruntime →
  fs_boot → devfs` cycle) by using `#[macros::register_init]` directly.

Runtime evidence (emulator-host): `kgoldfish: ranchu goldfish-pipe host
transport registered`; guest pipes open/connect/write/read successfully
(`pipe:qemud:boot-properties`, `pipe:QemuMiscPipe`, `pipe:qemud:sensors`,
`pipe:opengles`). The host gfxstream renderer accepts the `opengles` connection.

**Remaining downstream gap (not enumeration):** `vendor.hwcomposer-2-4` still
SIGABRTs after the `opengles` connect (the `opengles` pipe reads return
`EAGAIN` — the host renderer does not complete the gfxstream handshake). This
is a gfxstream protocol / `goldfish_address_space` DMA-device gap, separate
from the pipe enumeration/transport landed here.

## 10. Emulator-host boot path (G25, verified bring-up)

`scripts/android/emulator-host-run.sh` boots X-Kernel under the **Android
emulator host** (not plain QEMU), which supplies the ranchu machine + goldfish
devices + gfxstream host renderer the graphics HALs need. Verified facts
(emulator 37.4.2, build 16982698, anonymous `dl.google.com` zip):

- X-Kernel `kernel.bzimg` boots under ranchu: ACPI RSDP present, 16550 UART
  `console=ttyS0` works, SMP up.
- The emulator rejects a kernel without a `Linux version X.Y.Z` banner; the
  script appends one to a bzImage copy (loader ignores trailing bytes).
- `-feature -AndroidbootProps2` is required: with it on, the emulator appends a
  bootconfig trailer to the initrd and X-Kernel's unpack fails `InvalidData`;
  off switches to the legacy cmdline path and init first stage starts.
- `androidboot.selinux=permissive` / `veritymode=logging` via
  `-append-userspace-opt`.

**Current ceiling:** init first stage runs, then `InitDevices` times out waiting
for `super`/`metadata`/`vbmeta` uevents — the ranchu block-device / DT-fstab
layout differs from the plain-QEMU virtio bring-up (`emulator-run.sh`). That
device-topology work is in `fs/block`/`devfs`/`sysfs`/`kdevice-uevent`/`arch/khal`
(parent-owned). See `docs/android/xkernel-boot-gap.md` §43.
## §11 goldfish_address_space PCI device (G25b, LANDED)

`/dev/goldfish_address_space` is the ranchu graphics HALs' host-memory-allocator
device (gralloc `GoldfishMapper`, composer, camera). Without it the mapper aborts
on `!host_memory_allocator.is_opened()`.

* **Discovery**: PCI vendor `0x607D` device `0xF153` slot 11 func 0, via
  `pci::PciConfigAccess::new_portio` (ranchu i440fx port-I/O CAM). BAR0 = control
  MMIO (4 KiB), BAR1/BAR2 = 64-bit area BAR (host RAM, 16 GiB). Firmware/kdriver
  assigns the BARs; wiring reads them at `register_init` time.
* **Registration**: `wiring::register_goldfish_address_space` (gated
  `android.qemud=1`) `iomap_device`s BAR0, calls
  `address_space::register_mmio_address_space_device(base, area_base, area_size)`
  (publishes `PHYS_START` + `GUEST_PAGE_SIZE`), then `kvfs::cdev_add_named(10:57,
  "goldfish_address_space", "misc", dev)` so sysfs projects the node and ueventd
  recreates `/dev/goldfish_address_space` after init's tmpfs overmount of `/dev`.
  Minor **57**, not 61: misc 10:61 is `/dev/ashmem`; sharing it made the ashmem
  registration fail `ResourceBusy` and hid `/dev/ashmem`, breaking libfmq
  grantors (`ashmem_create_region` → fd=-1, "FMQ mmap failed: 9"; see
  `docs/android/xkernel-boot-gap.md` §57.1). Linux uses a dynamic misc minor here
  and the guest opens the node by name, so the value is flexible.
* **Protocol**: control-BAR allocator (`ALLOCATE_BLOCK`/`DEALLOCATE_BLOCK`),
  per-fd `GEN_HANDLE` child handle, synchronous host `PING` (response written into
  the shared ping page during the trapping MMIO store), `CLAIM_SHARED` +
  `mmap` → `MmapMapper::map_physical(area_base + offset)`.
* **Boundary**: discovery uses only the public `pci` config API; no `kdriver` /
  `drivers/base/pci` edits. The area BAR is host-backed RAM outliving every
  mapping, so `mmap` needs no owner keep-alive.

Remaining graphics gap (G25c): hwcomposer `createHostComposerDisplayInfo: failed
to create target buffer` — host-composer registration over the `opengles` pipe,
downstream of the (now working) address_space buffer allocation.
