#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
# See LICENSES for license details.
#
# Boot an Android emulator x86_64 system image's userspace under X-Kernel using
# the *Android emulator host* (not plain QEMU). The emulator process supplies the
# ranchu machine + goldfish devices + the gfxstream host renderer that the ranchu
# graphics HALs (hwcomposer.ranchu / allocator@3.0) need over the opengles pipe
# (docs/android/xkernel-boot-gap.md §42/§43, G25).
#
# Verified bring-up facts (emulator 37.4.2, build 16982698):
#   * X-Kernel kernel.bzimg boots under the ranchu machine: ACPI RSDP is present,
#     the 16550 UART at 0x3f8 (console=ttyS0) works, SMP comes up.
#   * The emulator refuses a kernel without a "Linux version X.Y.Z" banner
#     ("Can't get kernel version from the kernel image file"). X-Kernel does not
#     emit one, so this script appends a banner to a *copy* of the bzImage. The
#     loader uses the header payload_length, so trailing bytes are ignored at
#     boot; the emulator's version scanner finds the banner.
#   * With AndroidbootProps2=on (the image default) the emulator appends a
#     bootconfig trailer to the initrd; X-Kernel's initramfs unpack then fails
#     InvalidData on the trailer. `-feature -AndroidbootProps2` switches the
#     emulator to the legacy cmdline path (androidboot.* on the kernel cmdline,
#     no initrd trailer) and init first stage starts.
#   * androidboot.selinux / veritymode are passed with -append-userspace-opt.
#
# Current boot ceiling (G27): virtio-blk activates (the kernel virtio-pci
# transport supports the ranchu I/O-BAR notify region), GPT super/metadata/vbmeta
# are found, /system + logical partitions mount, init reaches second stage and
# starts the full service set including surfaceflinger + zygote. Remaining
# downstream blockers: /data write I/O error (G16/G18 class) and the ranchu
# graphics HALs needing the goldfish pipe host renderer (G25). See §46.
#
# Usage:
#   emulator-host-run.sh [--emu DIR] [--image-dir DIR] [--kernel PATH]
#                        [--timeout SEC] [--log-dir DIR] [--gpu MODE]
#                        [--memory MB] [--no-kvm] [--extra-opt K=V]...
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
EMU_DIR="$REPO_ROOT/target/android-images/emulator-host/extracted/emulator"
IMAGE_DIR="$REPO_ROOT/target/android-images/emulator-32/extracted/x86_64"
KERNEL="$REPO_ROOT/target/xkmake/kplat-x86_64/release/kernel.bzimg"
TIMEOUT=120
LOG_DIR="$REPO_ROOT/target/android-logs"
GPU=swiftshader
ACCEL=on
# AVD name + console port. Defaults match the historical single-probe layout;
# override (--avd-name / --port) to run isolated concurrent probes without the
# "Running multiple emulators with the same AVD" lock conflict (G56).
AVD_NAME=xk
PORT=5554
# Guest RAM (MiB). Android boot's kernel byte-heap working set (VFS/pagecache
# metadata + system_server mappings) exceeds what a 2 GiB guest leaves for the
# heap after user pages, causing kalloc OOM ~82-98s (G40, §62). 4 GiB gives the
# heap headroom; X-Kernel's linear map covers 512 GiB and discovers all RAM via
# e820, so no kernel-side cap applies. 12 GiB accommodates the full boot working
# set (system_server + dex2oat + pagecache) through boot_completed.
MEMORY_MB=12288
NCORE=4
EXTRA_OPTS=()
# Boot-time system properties (-prop name=value, repeatable via --prop). Used to
# reduce ART fork/GC/join event rate (the G43 Nterp transition-window race
# accumulates from late-boot compilation/GC/process-start events): disable JIT,
# single-thread dex2oat, lighter dexopt. See §89.
PROPS=()
# Extra args passed through to the ranchu QEMU after `-qemu` (repeatable via
# --qemu-arg). The ranchu machine creates virtio-blk with its notify region in an
# I/O BAR ("modern PIO notify"); X-Kernel's virtio-pci transport supports that
# directly (G27), so no device-model override is needed by default.
QEMU_ARGS=()

while [[ $# -gt 0 ]]; do
  case "$1" in
    --emu) EMU_DIR="$2"; shift 2 ;;
    --image-dir) IMAGE_DIR="$2"; shift 2 ;;
    --kernel) KERNEL="$2"; shift 2 ;;
    --timeout) TIMEOUT="$2"; shift 2 ;;
    --log-dir) LOG_DIR="$2"; shift 2 ;;
    --gpu) GPU="$2"; shift 2 ;;
    --avd-name) AVD_NAME="$2"; shift 2 ;;
    --port) PORT="$2"; shift 2 ;;
    --memory) MEMORY_MB="$2"; shift 2 ;;
    --ncore) NCORE="$2"; shift 2 ;;
    --no-kvm) ACCEL=off; shift ;;
    --extra-opt) EXTRA_OPTS+=("$2"); shift 2 ;;
    --prop) PROPS+=("$2"); shift 2 ;;
    --qemu-arg) QEMU_ARGS+=("$2"); shift 2 ;;
    -h|--help) grep '^#' "$0" | head -40; exit 0 ;;
    *) echo "unknown arg: $1" >&2; exit 2 ;;
  esac
done

EMU="$EMU_DIR/emulator"
[[ -x "$EMU" ]] || { echo "emulator not found: $EMU (download emulator-linux_x64 zip; see §43)" >&2; exit 1; }
[[ -f "$KERNEL" ]] || { echo "kernel not found: $KERNEL (run make build for x86_64)" >&2; exit 1; }
[[ -f "$IMAGE_DIR/system.img" ]] || { echo "system.img not found under $IMAGE_DIR" >&2; exit 1; }

mkdir -p "$LOG_DIR"
STAMP=$(date +%Y%m%d-%H%M%S)
LOG="$LOG_DIR/emulator-host-$STAMP.log"

# --- SDK root + AVD layout the emulator requires -----------------------------
SDK="$REPO_ROOT/target/android-images/emulator-host/sdk"
AVD_HOME="$REPO_ROOT/target/android-images/emulator-host/avd"
mkdir -p "$SDK/platform-tools" "$SDK/system-images/android-32/default" "$AVD_HOME/$AVD_NAME.avd"
# The emulator only checks that platform-tools exists; a stub adb suffices for
# headless bring-up (no adb bridge is used by this probe).
[[ -x "$SDK/platform-tools/adb" ]] || { printf '#!/bin/sh\nexit 0\n' > "$SDK/platform-tools/adb"; chmod +x "$SDK/platform-tools/adb"; }
ln -sfn "$IMAGE_DIR" "$SDK/system-images/android-32/default/x86_64"
cat > "$AVD_HOME/$AVD_NAME.avd/config.ini" <<EOF
avd.ini.encoding=UTF-8
abi.type=x86_64
hw.cpu.arch=x86_64
hw.cpu.ncore=$NCORE
hw.ramSize=$MEMORY_MB
hw.device.name=pixel
image.sysdir.1=system-images/android-32/default/x86_64/
tag.display=Default
tag.id=default
disk.dataPartition.size=2G
hw.gpu.enabled=yes
hw.gpu.mode=$GPU
hw.keyboard=yes
hw.lcd.density=420
hw.lcd.width=1080
hw.lcd.height=1920
vm.heapSize=256
EOF
cat > "$AVD_HOME/$AVD_NAME.ini" <<EOF
avd.ini.encoding=UTF-8
path=$AVD_HOME/$AVD_NAME.avd
path.rel=avd/$AVD_NAME.avd
target=android-32
EOF

# --- kernel version banner injection (emulator compatibility) ----------------
KRN_COPY="$LOG_DIR/kernel-ver-$STAMP.bzimg"
cp "$KERNEL" "$KRN_COPY"
printf 'Linux version 5.10.0-xkernel (xkernel@bringup) #1 SMP PREEMPT\n\0' >> "$KRN_COPY"

export ANDROID_SDK_HOME="$SDK" ANDROID_SDK_ROOT="$SDK" ANDROID_AVD_HOME="$AVD_HOME"

ARGS=(
  -avd "$AVD_NAME" -kernel "$KRN_COPY" -gpu "$GPU"
  -no-snapshot -no-window -no-audio -show-kernel -accel "$ACCEL"
  -port "$PORT" -wipe-data
  # Legacy cmdline path: no bootconfig trailer appended to the initrd.
  -feature -AndroidbootProps2
  # G43 adb-offline: VirtioWifi=on makes the guest network mac80211_hwsim wifi
  # (qemu.virtiowifi=1), which X-Kernel has no wifi stack for -> no guest network
  # -> adbd TCP mode cannot be reached. Disable VirtioWifi so ranchu presents a
  # virtio-net ethernet (X-Kernel KFEAT_DRIVER_VIRTIO_NET=y probes it -> eth0).
  -feature -VirtioWifi
  -append-userspace-opt androidboot.selinux=permissive
  -append-userspace-opt androidboot.veritymode=logging
  -append-userspace-opt androidboot.verifiedbootstate=orange
  # goldfish-logcat expands ${ro.boot.logcat}; without androidboot.logcat the
  # property is absent, logcat aborts, and (being `updatable`) its repeated
  # crash trips sys.init.updatable_crashing=1 -> flags_health_check loop that
  # restarts zygote. Provide an empty value so the property exists (G32).
  -append-userspace-opt androidboot.logcat=-s
  # G43 ART Nterp implicit-null-check SIGSEGV mitigation: the ART
  # suspended->runnable transition sets state=kRunnable before acquiring the
  # mutator lock (RegisterAsLocked). Aggressive child/woken-thread immediate
  # execution races this window on the forking/waking parent. Yielding once
  # after clone and after FUTEX_WAKE lets the child/woken thread settle first,
  # closing the race (verified: 1497s guest 0 segv vs 70 crash loop baseline).
  -append-userspace-opt xkernel.cloneyield=1
  -append-userspace-opt xkernel.futexwakeyield=1
  # G43 settle: after clone, yield + sleep 200us so cross-CPU woken/child
  # threads complete the ART suspended->runnable transition (mutator
  # SharedLock/RegisterAsLocked) before the parent resumes. Verified 0 Nterp
  # segv @490s vs 9 with yield-only. Clone path only (futex-wake stays
  # yield-only; per-wake sleep stalls the hot path).
  -append-userspace-opt xkernel.g43settle_us=200
  # G63: folio read-watchdog threshold 2s (vs 10s default) releases abandoned/
  # stranded folios timely so PMS ParallelPackageParser scan completes instead
  # of stalling until the Android Watchdog kills system_server.
  -append-userspace-opt xkernel.foliowd_ms=2000
)
for opt in ${EXTRA_OPTS[@]+"${EXTRA_OPTS[@]}"}; do
  ARGS+=(-append-userspace-opt "$opt")
done
for prop in ${PROPS[@]+"${PROPS[@]}"}; do
  ARGS+=(-prop "$prop")
done
if [[ ${#QEMU_ARGS[@]} -gt 0 ]]; then
  ARGS+=(-qemu "${QEMU_ARGS[@]}")
fi

echo "[host-run] emulator=$EMU"
echo "[host-run] kernel=$KERNEL (banner copy: $KRN_COPY)"
echo "[host-run] image=$IMAGE_DIR gpu=$GPU accel=$ACCEL memory=${MEMORY_MB}MiB timeout=${TIMEOUT}s"
echo "[host-run] log=$LOG"

set +e
timeout "$TIMEOUT" "$EMU" "${ARGS[@]}" </dev/null >"$LOG" 2>&1
rc=$?
set -e

echo "[host-run] emulator exit=$rc (124=timeout)"
echo "--- boot markers ---"
grep -nE 'firmware: boot cmdline|firmware: boot ramdisk|init first stage|second stage|InitFatalReboot|Failed to|panic|not found after polling|zygote|system_server|surfaceflinger|opengles pipe' "$LOG" 2>/dev/null | head -40 || true
echo "[host-run] full log: $LOG"
