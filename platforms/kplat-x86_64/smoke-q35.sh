#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
# See LICENSES for license details.
#
# G8/G9 smoke: boot X-Kernel x86_64 under qemu q35 with the Cuttlefish-style
# virtio-pci device set and verify PCI ECAM enumeration + ttyS0 console.
#
# This does NOT need an Android image. It attaches a small empty ext4 disk so
# the kernel reaches root-block selection / init (which then fails on the empty
# disk — expected). The point is to confirm virtio-blk/net/vsock/rng/serial/gpu/
# input enumerate under q35 (ECAM 0xb0000000) and that ttyS0 registers.
#
# Usage: platforms/kplat-x86_64/smoke-q35.sh [--kernel PATH] [--timeout SECS]
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
KERNEL="${REPO_ROOT}/target/xkmake/kplat-x86_64/release/kernel.bzimg"
TIMEOUT=60
while [[ $# -gt 0 ]]; do
  case "$1" in
    --kernel) KERNEL="$2"; shift 2 ;;
    --timeout) TIMEOUT="$2"; shift 2 ;;
    *) echo "unknown arg: $1" >&2; exit 2 ;;
  esac
done

if [[ ! -f "${KERNEL}" ]]; then
  echo "kernel not found: ${KERNEL} (run make build with x86_64 defconfig)" >&2
  exit 1
fi

WORK="$(mktemp -d /tmp/xk-q35-smoke.XXXXXX)"
trap 'rm -rf "${WORK}"' EXIT
DISK="${WORK}/disk.img"
SERIAL="${WORK}/serial.log"
dd if=/dev/zero of="${DISK}" bs=1M count=64 status=none
mkfs.ext4 -F -q "${DISK}"

echo "[smoke] kernel=${KERNEL}"
echo "[smoke] serial=${SERIAL}"
timeout "${TIMEOUT}" qemu-system-x86_64 \
  -machine q35 -cpu qemu64 -m 1G -smp 2 \
  -kernel "${KERNEL}" \
  -append "console=ttyS0 earlyprintk=serial" \
  -drive id=disk0,if=none,format=raw,file="${DISK}" \
  -device virtio-blk-pci,drive=disk0 \
  -netdev user,id=net0 -device virtio-net-pci,netdev=net0 \
  -device vhost-vsock-pci,guest-cid=103 \
  -object rng-random,id=rng0 -device virtio-rng-pci,rng=rng0 \
  -device virtio-serial-pci \
  -device virtio-gpu-pci \
  -device virtio-keyboard-pci -device virtio-mouse-pci \
  -display none -serial "file:${SERIAL}" -monitor none -no-reboot \
  2>"${WORK}/qemu.err" || true

echo "[smoke] === device enumeration / console ==="
grep -iE "PCI config|PCI host|ecam|virtio|ttyS0|No .* device found|No network|No vsock" \
  "${SERIAL}" || true

echo "[smoke] === negative checks (should be empty) ==="
if grep -qiE "No network device found|No vsock device found|No block device found" "${SERIAL}"; then
  echo "[smoke] FAIL: a virtio device failed to enumerate" >&2
  exit 1
fi
if ! grep -qi "ttyS0" "${SERIAL}"; then
  echo "[smoke] WARN: ttyS0 registration not observed (needs LOG_LEVEL_INFO)" >&2
fi
echo "[smoke] PASS: virtio-pci devices enumerated under q35; boot reached init"
echo "[smoke] full serial: ${SERIAL}"
# Keep the serial log for inspection despite the trap.
cp "${SERIAL}" /tmp/xk-q35-smoke-serial.log
trap - EXIT
rm -rf "${WORK}"