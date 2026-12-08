#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
# See LICENSES for license details.
#
# Boot an Android emulator x86_64 system image's userspace under X-Kernel using
# qemu-system-x86_64 + KVM. Substitutes X-Kernel kernel.bzimg for the ranchu
# kernel; attaches system/vendor as virtio-blk and the Android ramdisk as -initrd.
#
# This is a bring-up probe: X-Kernel currently lacks initramfs/cpio unpack (G1/G2
# in docs/android/xkernel-boot-gap.md), so expect a root-block panic until those
# land. The script captures serial so the exact boot stage/gap is recorded.
#
# Usage:
#   emulator-run.sh [--image-dir DIR] [--kernel PATH] [--timeout SEC]
#                   [--log-dir DIR] [--append EXTRA] [--no-kvm]
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
IMAGE_DIR="$REPO_ROOT/target/android-images/emulator-32/extracted"
BRINGUP="$REPO_ROOT/target/android-images/bringup"
KERNEL="$REPO_ROOT/target/xkmake/kplat-x86_64/release/kernel.bzimg"
TIMEOUT=120
LOG_DIR="$REPO_ROOT/target/android-logs"
EXTRA_APPEND=""
ACCEL=kvm
METADATA="$BRINGUP/metadata.img"
USERDATA="$BRINGUP/userdata.img"
NO_ZRAM=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --image-dir) IMAGE_DIR="$2"; shift 2 ;;
    --kernel) KERNEL="$2"; shift 2 ;;
    --timeout) TIMEOUT="$2"; shift 2 ;;
    --log-dir) LOG_DIR="$2"; shift 2 ;;
    --append) EXTRA_APPEND="$2"; shift 2 ;;
    --metadata) METADATA="$2"; shift 2 ;;
    --userdata) USERDATA="$2"; shift 2 ;;
    --no-zram) NO_ZRAM=1; shift ;;
    --no-kvm) ACCEL=tcg; shift ;;
    -h|--help) grep '^#' "$0" | head -22; exit 0 ;;
    *) echo "unknown arg: $1" >&2; exit 2 ;;
  esac
done

mkdir -p "$LOG_DIR"
STAMP=$(date +%Y%m%d-%H%M%S)
SERIAL="$LOG_DIR/emulator-serial-$STAMP.log"

find_img() { find "$IMAGE_DIR" -maxdepth 3 -name "$1" -type f | head -1; }
RAMDISK=$(find_img ramdisk.img || true)
SYSTEM=$(find_img system.img || true)
VENDOR=$(find_img vendor.img || true)

[[ -f "$KERNEL" ]] || { echo "kernel not found: $KERNEL (run make build for x86_64)" >&2; exit 1; }
[[ -n "$RAMDISK" ]] || { echo "ramdisk.img not found under $IMAGE_DIR" >&2; exit 1; }

CMDLINE="console=ttyS0 earlyprintk=serial androidboot.hardware=ranchu androidboot.selinux=permissive androidboot.veritymode=logging androidboot.verifiedbootstate=orange androidboot.boot_devices=vda,vdb,vdc,vdd,pci0000:00/0000:00:03.0,pci0000:00/0000:00:04.0,pci0000:00/0000:00:05.0,pci0000:00/0000:00:06.0 rdinit=/init"
[[ "$NO_ZRAM" == 1 ]] && CMDLINE="$CMDLINE zram.num_devices=0"
CMDLINE="$CMDLINE $EXTRA_APPEND"

ARGS=(
  -machine q35 -cpu host -accel "$ACCEL"
  -m 2G -smp 4
  -kernel "$KERNEL"
  -initrd "$RAMDISK"
  -append "$CMDLINE"
  -nographic -no-reboot
  -serial "file:$SERIAL"
  -monitor none
)
# PCI slots fixed so fstab by-name paths match: vda=system(0x3), vdb=vendor(0x4),
# vdc=userdata(0x5), metadata at 0x6 (fstab /dev/block/pci/pci0000:00/0000:00:06.0/by-name/metadata).
[[ -n "$SYSTEM" ]] && ARGS+=(-drive "id=system0,if=none,format=raw,file=$SYSTEM" -device virtio-blk-pci,drive=system0,addr=0x3)
[[ -n "$VENDOR" ]] && ARGS+=(-drive "id=vendor0,if=none,format=raw,file=$VENDOR" -device virtio-blk-pci,drive=vendor0,addr=0x4)
[[ -f "$USERDATA" ]] && ARGS+=(-drive "id=userdata0,if=none,format=raw,file=$USERDATA" -device virtio-blk-pci,drive=userdata0,addr=0x5)
[[ -f "$METADATA" ]] && ARGS+=(-drive "id=metadata0,if=none,format=raw,file=$METADATA" -device virtio-blk-pci,drive=metadata0,addr=0x6)

echo "[run] kernel=$KERNEL"
echo "[run] ramdisk=$RAMDISK system=$SYSTEM vendor=$VENDOR userdata=$USERDATA metadata=$METADATA"
echo "[run] serial=$SERIAL timeout=${TIMEOUT}s accel=$ACCEL"
echo "[run] cmdline=$CMDLINE"

set +e
timeout "$TIMEOUT" qemu-system-x86_64 "${ARGS[@]}" </dev/null >"$LOG_DIR/emulator-qemu-$STAMP.log" 2>&1
rc=$?
set -e

echo "[run] qemu exit=$rc (124=timeout)"
echo "--- serial tail ---"
tail -40 "$SERIAL" 2>/dev/null || true
echo "--- gap markers ---"
grep -nE 'panic|No block device|initramfs|cpio|/init|Kernel panic|not found|Unsupported|ENOSYS|Failed' "$SERIAL" 2>/dev/null | head -30 || true
echo "[run] full serial: $SERIAL"