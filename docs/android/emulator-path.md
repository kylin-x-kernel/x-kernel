# Emulator-image parallel path (anonymous AOSP userspace source)

Status: image acquired + X-Kernel boot probe run. Cuttlefish artifacts on
ci.android.com need authenticated/signed GCS URLs; the Android **emulator SDK
system images on dl.google.com are anonymously downloadable** and provide a real
AOSP userspace (system/vendor/ramdisk) to boot under X-Kernel.

## 1. Image acquisition (works anonymously)

- Probe known URL pattern:
  `https://dl.google.com/android/repository/sys-img/<tag>/x86_64-<api>_<rev>.zip`
  (the `sys-img2-*.xml` manifests are 404; direct HEAD probing works).
- Verified good: `google_apis/x86_64-32_r02.zip`, `google_apis/x86_64-32_r03.zip`
  (Android 12, API 32). Downloaded `x86_64-32_r03.zip` (1.47 GB) to
  `target/android-images/emulator-32/`.
- Script: `scripts/android/emulator-fetch.sh --api 32 --tag google_apis --rev r03`.

### Extracted layout (`extracted/x86_64/`)

| File | Format | Notes |
|---|---|---|
| `ramdisk.img` | **LZ4 legacy frame** → SVR4 cpio (9.8 MB) | contains static x86-64 Android `/init` (first-stage), `debug_ramdisk`, `second_stage_resources`, `system/etc/ramdisk/build.prop` |
| `system.img` | GPT disk (4.3 GB) | partition 1 `vbmeta` (1 MB), partition 2 `super` (4 GB dynamic partitions) |
| `vendor.img` | GPT disk (164 MB) | partition 1 `vendor` (155 MB) |
| `kernel-ranchu` | Linux 5.10 android12 bzImage | replaced by X-Kernel `kernel.bzimg` |
| `userdata.img`, `encryptionkey.img`, `build.prop`, `VerifiedBootParams.textproto` | | bring-up props/AVB params |

`/init` strings confirm: AVB vbmeta verification, `dm-verity`, `/dev/block/mapper`,
`/dev/block/loop%d`, `first_stage.sh`. So Android 12 emulator userspace needs
device-mapper + AVB just like Cuttlefish.

## 2. X-Kernel boot probe (runtime gap confirmed)

`scripts/android/emulator-run.sh --timeout 60` (qemu-system-x86_64 -machine q35
-cpu host -accel kvm -m 2G -smp 4 -kernel kernel.bzimg -initrd ramdisk.img
-drive system.img/virtio-blk -drive vendor.img/virtio-blk -append
`console=ttyS0 androidboot.hardware=ranchu androidboot.selinux=permissive
androidboot.veritymode=disabled androidboot.verifiedbootstate=orange rdinit=/init`).

Serial: `target/android-logs/emulator-serial-20261201-053001.log`.

Result: X-Kernel passes LinuxBoot handoff, captures cmdline, enumerates
virtio-blk (`/dev/vda` = system.img GPT), then:

```
fs_boot:550 Failed to mount /dev/vda using any registered block filesystem type
panicked at fs/boot/src/lib.rs:551: VFS: Unable to mount root fs
```

**The initramfs is ignored** (G1/G2 below). Root selection is hardcoded to a
block filesystem; `/init` never runs. This is the same blocker as the Cuttlefish
path — it is a kernel boot-path gap, not an image-format gap.

## 3. Gap list (ordered by boot stage)

Shared with `docs/android/xkernel-boot-gap.md` (G1–G9). Emulator-specific additions:

- **G1 (BLOCKER, runtime-confirmed)**: LinuxBoot zeropage `ramdisk_image`@0x218 /
  `ramdisk_size`@0x21c not parsed; stub never `BootInfo::with_ramdisk`.
- **G2 (BLOCKER, runtime-confirmed)**: no cpio/initramfs unpack; PID1 hardcoded
  `/bin/sh init.sh`. Need **LZ4 legacy frame** decompress + SVR4 "newc" cpio unpack
  into tmpfs, then exec `/init` (honor `rdinit=`/`init=`), bypassing
  `select_root_block` when a ramdisk is present.
- **G3**: cmdline key/value parsing; expose `androidboot.*` via `/proc/cmdline`
  and `/proc/bootconfig`.
- **G4 (BLOCKER for init)**: device-mapper core + **dm-linear** (super LP extents)
  + **dm-verity** + **AVB vbmeta** footer/hash verification; mount `vendor`
  partition; `/data` fscrypt (or unencrypted bring-up). M1 extent-loop/EROFS is
  not enough: init wants `/dev/block/mapper/*` and vbmeta.
- **G5 (emulator-specific)**: goldfish/ranchu devices — `goldfish_pipe`, `qemud`,
  goldfish sync/audio/sensors/camera/gps. Upstream QEMU q35 has none. Core
  init/zygote may proceed with virtio + `androidboot.hardware=ranchu`, but HALs
  and `servicemanager` clients will fail on missing goldfish. Need stubs or a
  ranchu device model.
- **G6 (emulator-specific graphics)**: emulator gralloc/HWC use goldfish pipe to
  host renderer; X-Kernel virtio-gpu 2D/3D exists but **gfxstream/host-blob not
  supported**. Home screen via emulator path needs goldfish graphics stubs;
  Cuttlefish `guest_swiftshader` (virtio-gpu 2D) is a better match.
- **G7**: binderfs (`/dev/binderfs/binder-control`) verify; M1 misc nodes exist.
- **G8**: SELinux policy load from mounted system/vendor (needs G4); bring-up
  permissive.
- **G9**: ttyS0 `/dev/console` binding verify (early console works).

## 4. Cuttlefish vs emulator path

| | Cuttlefish x86_64 | Emulator SDK x86_64 |
|---|---|---|
| Image acquisition | **auth-blocked** (signed GCS) | **anonymous** (dl.google.com) ✅ |
| Device model | virtio-native (blk/net/vsock/gpu/input/console) — matches X-Kernel | goldfish/ranchu + some virtio — needs stubs |
| Graphics | `guest_swiftshader` virtio-gpu 2D (X-Kernel has) | goldfish gralloc/HWC (X-Kernel lacks) |
| Userspace | AOSP cf phone (newer, binderfs/bootconfig) | Android 12 sdk_gphone (super/vbmeta/dm) |
| Boot blockers | G1–G4 shared | G1–G4 shared + G5/G6 goldfish |

**Recommendation**: implement G1–G4 (shared, kernel-side) first — they unblock
both paths. Then prefer **Cuttlefish** for home screen (virtio-gpu swiftshader)
if images become obtainable; the **emulator path is viable for adb-shell
bring-up** now that images are anonymous, but needs goldfish stubs for HALs and
is harder for graphics.

## 5. Scripts landed

- `scripts/android/emulator-fetch.sh` — anonymous dl.google.com download + extract.
- `scripts/android/emulator-run.sh` — X-Kernel kernel.bzimg + QEMU q35/KVM +
  virtio-blk system/vendor + `-initrd ramdisk.img`, serial capture + gap grep.
  Does NOT run make build (uses existing bundle); does NOT modify kernel crates.

## 6. Next (parent)

1. Fix agent: **G1+G2+G3** (LinuxBoot ramdisk handoff + LZ4 cpio unpack + `/init`
   PID1 + cmdline/bootconfig). This is the hard blocker for any Android boot.
2. Fix agent: **G4** dm-linear/dm-verity/AVB vbmeta + vendor mount (or bring-up
   with veritymode=disabled + raw super extents).
3. Re-run `emulator-run.sh`; capture init→zygote gaps; then goldfish stubs (G5)
   or switch to Cuttlefish images for virtio-native graphics.

## 7. Official kernel-ranchu baseline (upstream QEMU q35 + KVM)

Ran `emulator-run.sh --kernel .../kernel-ranchu --timeout 90` (serial
`emulator-serial-20261201-053314.log`). **The emulator userspace DOES boot on
upstream QEMU virtio with the official kernel** — goldfish is not needed for
first-stage init:

- Linux 5.10 android12 unpacks initramfs (`Trying to unpack rootfs image as
  initramfs...`), `Run /init as init process`.
- virtio-blk enumerates `vda` (system.img GPT: vda1 vbmeta, vda2 super) and
  `vdb` (vendor.img GPT: vdb1 vendor).
- **Fails at first-stage mount**: `init: partition(s) not found after polling
  timeout: metadata` → `Failed to mount required partitions early` →
  `InitFatalReboot` → `reboot: Restarting system with command 'bootloader'`.

So the baseline blocker is **partition layout / device-mapper**, not goldfish:
`/vendor/etc/fstab.ranchu` requires:

```
system      /system      ext4  ro  wait,logical,avb=vbmeta,first_stage_mount
vendor      /vendor      ext4  ro  wait,logical,first_stage_mount
product     /product     ext4  ro  wait,logical,first_stage_mount
system_ext  /system_ext  ext4  ro  wait,logical,first_stage_mount
/dev/block/vdc            /data      ext4  fileencryption=aes-256-xts...,fsverity,keydirectory=/metadata/vold/metadata_encryption,latemount
.../by-name/metadata      /metadata  ext4  wait,formattable,first_stage_mount
dev/block/zram0           none       swap  zramsize=75%
```

`logical` = super dynamic partitions via **dm-linear**; `avb=vbmeta` = AVB;
`/metadata` is a GPT partition named `metadata` (we only attached system+vendor,
so it is missing). `/data` needs fscrypt + fsverity (or bring-up unencrypted).

Super LP metadata (parsed from system.img partition 2): group
`emulator_dynamic_partitions`, logical partitions **system, system_ext, product,
vendor** (ext4). X-Kernel M1 extent-loop/EROFS is not enough; G4 must provide
dm-linear over these extents + vbmeta AVB + a metadata partition + ext4 mounts.

**Baseline conclusion**: with G1–G4 landed, X-Kernel should reach the same
first-stage mount point as the official kernel; adding a `metadata` GPT disk and
dm-linear super mapping is the next concrete step. Goldfish only matters after
first-stage mount (HALs/graphics).

### 7.1 Baseline with metadata + userdata disks (this round)

`emulator-run.sh` now attaches (fixed PCI slots): vda=system(0x3), vdb=vendor(0x4),
vdc=userdata(0x5, fresh ext4), vdd=metadata(0x6, GPT partition named `metadata`,
fresh ext4). Images built with `sgdisk`/`mkfs.ext4` in
`target/android-images/bringup/`. Options `--metadata/--userdata/--no-zram`.

Re-run official kernel-ranchu (serial `emulator-serial-20261201-054044.log`,
`-054243.log` with `androidboot.first_stage_console=1 loglevel=8`):

- `init: init first stage started!` ✅, loads kernel modules (ac97/bt/cfg80211/
  **goldfish_address_space** out-of-tree) ✅.
- vda/vdb/vdc/vdd all enumerate; `vdd: vdd1` (metadata GPT) ✅.
- **The previous `partition(s) not found: metadata` is gone.** But init now
  reboots at ~1.08 s: `reboot: Restarting system with command 'bootloader'`,
  with no further init error on serial even at loglevel=8.

So metadata 补齐后 first-stage **进入更深阶段**（模块加载后），但 mount 未完全过；
下一个阻塞是 **super dm-linear / AVB vbmeta / first-stage mount**（G4），init
InitFatalReboot 静默重启。需要 G4 device-mapper + AVB 落地后再对照。goldfish 模块
能加载（out-of-tree ko 在 ramdisk），但 goldfish_pipe 设备节点仍缺（见 §8）。

## 8. Goldfish/ranchu device static analysis (vendor.img)

From `/vendor/etc/init/hw/init.ranchu.rc` + `/vendor/ueventd.rc`:

| Device / node | Used by | Upstream q35 | Stub feasibility |
|---|---|---|---|
| `/dev/goldfish_pipe` (symlink `/dev/android_pipe`, `/dev/qemu_pipe`) | qemu-props, qemu-adb-keys, qemu-device-state, ranchu-setup, HAL transport to host qemud | **missing** | Char dev; pipe connect ioctl to host. Stub open+ENODEV on pipe ops lets init proceed but host props/services missing. Medium effort; real transport needs host backend. |
| `/dev/goldfish_sync` | graphics/HWC fence sync | **missing** | Can back with swsync/dma-fence (X-Kernel has sync_file/dmabuf). Medium. |
| `/dev/goldfish_address_space` | goldfish gralloc/GPU host memory | **missing** | Hard; tied to host renderer. Needed for emulator graphics. |
| `/dev/ion` | legacy ION (Android 12 mostly dmabuf heaps) | missing | Shim to dma-heap (M1 has). Low. |
| `/dev/qemu_trace` | tracing | missing | Optional; stub/no-op. |
| `/dev/vport*` | virtio-console ports (gnss/timezone/adb) | virtio-console exists | Bind vport names; low. |
| `/dev/dri/card0`, `renderD128`, `controlD64` | virtio-gpu / gralloc | virtio-gpu-pci present | M1 drmdevice; emulator gralloc expects goldfish, not virtio — graphics gap. |
| `/dev/hvc1` | logcat virtconsole | virtio-console | Bind; low. |
| `/dev/cpuctl/*` | EAS uclamp cgroups | cgroup v1 cpuctl | X-Kernel cgroup v2; need cpuctl compat or uclamp. |
| `/dev/block/zram0` | swap | missing | zram driver needed (or disable swap). |

Services: `ranchu-setup` (`/vendor/bin/init.ranchu-core.sh`), `qemu-props`,
`qemu-adb-setup`, `qemu-device-state`; `ro.hardware.audio.primary=goldfish`.
`on property:vendor.qemu.vport.gnss=*` symlinks `/dev/gnss0`.

**Stub strategy for adb-shell bring-up**: provide goldfish_pipe as a char device
that accepts open but fails pipe connect (init tolerates missing qemu-props),
goldfish_sync via swsync, ion→dmabuf shim, vport/hvc via virtio-console. Defer
goldfish_address_space/graphics (home screen) — prefer Cuttlefish
guest_swiftshader for that. cpuctl/zram can be disabled via cmdline/props for
bring-up.

## 9. Updated next steps

1. G1+G2+G3 (boot-initrd agent, running) → X-Kernel reaches `/init`.
2. G4 (device-mapper agent, dispatched): dm-linear super (system/system_ext/
   product/vendor extents) + vbmeta AVB + metadata GPT disk + ext4 first-stage
   mounts; bring-up `veritymode=disabled` + unencrypted /data.
3. Attach a `metadata` GPT disk + userdata (vdc) in emulator-run.sh; re-run
   baseline and X-Kernel to compare first-stage mount.
4. Goldfish stubs (G5) for adb shell; graphics via Cuttlefish swiftshader (G6).

## 10. Goldfish stub implementation plan — LANDED (aosp/kgoldfish)

Status: the minimal adb-shell bring-up stubs are implemented in `aosp/kgoldfish`
(host-side Android shim, boundary-correct placement; see its `WIRING.md` for why
it is not under `drivers/`). devfs node `fs/filesystems/devfs/src/nodes/goldfish.rs`
registers the nodes (feature `goldfish`, parent wires `KFEAT_AOSP_GOLDFISH`).

Landed this round:
- `/dev/goldfish_pipe` (+ `android_pipe`/`qemu_pipe` symlinks): open OK; transport
  ioctl/read/write -> ENODEV (no host qemud backend).
- `/dev/goldfish_sync`: open OK; fence ioctls -> ENODEV (real swsync needs a public
  `io/drmdevice` sync_file constructor — follow-up).
- `/dev/ion`: functional ALLOC/FREE/MAP/SHARE/IMPORT shim onto the dma-heap.
- `/dev/qemu_trace`: optional no-op write sink.

Still pending (below): vport/hvc virtio-console binding, cpuctl/zram (disabled
script-side), and goldfish graphics (deferred to Cuttlefish guest_swiftshader).

Original plan (for reference):

Bring-up target: adb shell, not home screen. Order:

1. **goldfish_pipe** char dev (misc): accept open; `PIPE_IOCTL_CONNECT` returns
   -ENODEV (no host backend). init's `qemu-props`/`qemu-adb-keys` fail softly;
   set critical ro.boot.* props via cmdline instead. Symlink android_pipe/qemu_pipe
   handled by init.ranchu.rc.
2. **goldfish_sync**: back with swsync/dma-fence (M1 sync_file/dmabuf). Provide
   the goldfish_sync ioctl surface (create/wait) mapping to fences.
3. **ion → dmabuf shim**: legacy ION ioctls forward to dma-heap (M1).
4. **vport/hvc**: bind virtio-console ports (gnss/timezone/adb/logcat).
5. **cpuctl/zram**: disable via cmdline/props for bring-up (cgroup v2 uclamp later).
6. Defer **goldfish_address_space + gralloc/HWC** (home screen) — prefer Cuttlefish
   guest_swiftshader (virtio-gpu 2D) over emulator goldfish graphics.

Verification: re-run emulator-run.sh after each stub; capture init→zygote→
servicemanager→adb. Kernel-side stubs are new drivers (parent dispatches agent);
this doc only specifies the contract.

## 10. Bring-up disks + metadata-fixed baseline (this round)

`scripts/android/make-bringup-disks.sh` builds the minimal disks reproducibly:
- `metadata.img` (64 MiB): GPT with one ext4 partition **named `metadata`**
  (`sgdisk -n 1:2048:0 -t 1:8300 -c 1:metadata` + `mkfs.ext4 -E offset=1048576`).
  fstab mounts `/metadata` from
  `/dev/block/pci/pci0000:00/0000:00:06.0/by-name/metadata` (vdd1). Empty
  (formattable); vold creates `/metadata/vold/metadata_encryption` at runtime.
- `userdata.img` (256 MiB): **plain ext4** (label userdata), because fstab `/data`
  = `/dev/block/vdc` (whole disk, vdc at PCI 0x5). Unencrypted bring-up.
- zram disabled via `--no-zram` (`zram.num_devices=0`; init loads zram.ko
  `num_devices=0`).

emulator-run.sh attaches system=0x3(vda), vendor=0x4(vdb), userdata=0x5(vdc),
metadata=0x6(vdd).

### Baseline result (official kernel-ranchu, q35/KVM, verbose loglevel)

Serial `emulator-serial-20261201-055023.log`. **The earlier `metadata not found`
blocker is RESOLVED.** First-stage init now:
- loads 57 kernel modules (goldfish_pipe/sync/address_space, md-mod, virtio_*,
  zram num_devices=0, …);
- enumerates vda(vda1 vbmeta, vda2 super), vdb(vdb1 vendor), vdc(userdata),
  vdd(vdd1 metadata);
- then fails:
  ```
  init: [libfs_mgr]ReadFstabFromDt(): failed to read fstab from dt
  init: Using Android DT directory /proc/device-tree/firmware/android/
  init: realpath failed: /dev/block/by-name/super: No such file or directory
  init: Failed to mount required partitions early ...
  init: InitFatalReboot: signal 6
  ```

**New blocker (G4a): `/dev/block/by-name/super` symlink absent.** The `logical`
fstab entries need ueventd to create `/dev/block/by-name/super -> vda2` from the
GPT partition name uevent. Under upstream QEMU virtio-blk the by-name symlink is
not present when fs_mgr realpaths it (no ueventd by-name creation observed on
serial). Not yet at zygote. Next: confirm ueventd coldboot creates by-name for
virtio partitions (partition-name uevent / ueventd timing), or present super so
by-name resolves; then dm-linear LP mapping of system/system_ext/product/vendor.