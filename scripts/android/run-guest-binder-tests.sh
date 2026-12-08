#!/bin/sh
# SPDX-License-Identifier: Apache-2.0
# Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
# See LICENSES for license details.
#
# Non-interactive guest run of the Binder raw-protocol suites.
#
# Boots the normal (non-unittest) X-Kernel aarch64 image under QEMU with a
# rootfs whose /etc/profile.d/99-autostart.sh runs /usr/local/bin/binder-raw-test
# and exits the login shell (PID 1 exit -> kernel shutdown -> QEMU exit).
# Serial is captured to a file; no monitor, no reboot.
#
# The host here is x86_64, so aarch64 guests run under TCG (no KVM accel).
# vhost-vsock is omitted by default (guest-cid collisions with other VMs).
#
# Usage:
#   scripts/android/run-guest-binder-tests.sh [--disk-img PATH] [--kernel-image PATH]
#       [--timeout SECS] [--log-dir DIR] [--smp N] [--memory SIZE]
#
# Exit status: 0 if the serial log contains "ALL BINDER RAW TESTS PASSED",
# 1 otherwise (failures, hang, or boot failure). The serial log and a grep
# summary are written under --log-dir for triage.

set -euo pipefail

DISK_IMG="disk.img"
KERNEL_IMAGE="target/xkmake/kplat-aarch64/release/kernel.bin"
TIMEOUT=600
LOG_DIR="target/android-logs"
SMP=4
MEMORY=1g

while [ "$#" -gt 0 ]; do
    case "$1" in
        --disk-img) DISK_IMG="$2"; shift 2 ;;
        --kernel-image) KERNEL_IMAGE="$2"; shift 2 ;;
        --timeout) TIMEOUT="$2"; shift 2 ;;
        --log-dir) LOG_DIR="$2"; shift 2 ;;
        --smp) SMP="$2"; shift 2 ;;
        --memory) MEMORY="$2"; shift 2 ;;
        *) echo "unknown arg: $1" >&2; exit 2 ;;
    esac
done

mkdir -p "${LOG_DIR}"
SERIAL="${LOG_DIR}/serial.log"
STAMP="$(date +%Y%m%d-%H%M%S)"
SERIAL="${LOG_DIR}/serial-${STAMP}.log"

: > "${SERIAL}"

# shellcheck disable=SC2086
qemu-system-aarch64 \
    -m "${MEMORY}" -smp "${SMP}" \
    -cpu cortex-a76 -machine virt,gic-version=3 \
    -accel tcg,thread=multi \
    -kernel "${KERNEL_IMAGE}" \
    -device virtio-blk-pci,drive=disk0 \
    -drive "id=disk0,if=none,format=raw,file=${DISK_IMG}" \
    -device virtio-net-pci,netdev=net0 \
    -netdev user,id=net0 \
    -object rng-random,id=host_rng0 \
    -device virtio-rng-pci,rng=host_rng0 \
    -display none \
    -serial "file:${SERIAL}" \
    -monitor none \
    -no-reboot &
QEMU_PID=$!

# Wait for QEMU to exit (guest shutdown) or the timeout to fire.
elapsed=0
while kill -0 "${QEMU_PID}" 2>/dev/null; do
    if [ "${elapsed}" -ge "${TIMEOUT}" ]; then
        echo "timeout after ${TIMEOUT}s; killing QEMU" >&2
        kill "${QEMU_PID}" 2>/dev/null || true
        break
    fi
    sleep 5
    elapsed=$((elapsed + 5))
done
wait "${QEMU_PID}" 2>/dev/null || true

SUMMARY="${LOG_DIR}/summary-${STAMP}.txt"
{
    echo "serial: ${SERIAL}"
    echo "=== autostart / binder markers ==="
    grep -nE 'autostart|=== binder|failures:|all checks passed|ALL BINDER RAW TESTS|SOME BINDER RAW TESTS|FAIL|panic|Kernel panic|init failed' "${SERIAL}" || true
    echo "=== tail ==="
    tail -40 "${SERIAL}"
} > "${SUMMARY}"

cat "${SUMMARY}"

if grep -q 'ALL BINDER RAW TESTS PASSED' "${SERIAL}"; then
    echo "GUEST BINDER TESTS: PASSED"
    exit 0
fi
echo "GUEST BINDER TESTS: NOT PASSED (see ${SUMMARY})"
exit 1