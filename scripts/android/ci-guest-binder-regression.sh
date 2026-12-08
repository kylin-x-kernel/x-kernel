#!/bin/sh
# SPDX-License-Identifier: Apache-2.0
# Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
# See LICENSES for license details.
#
# CI entry point: periodic guest Binder raw-protocol regression.
#
# Prepares a rootfs with the binder-raw-test suites injected, builds the NORMAL
# (non-unittest) aarch64 bundle, and runs the guest under QEMU (TCG on x86_64
# hosts, KVM on aarch64 hosts). Serial + summary are always retained under
# --log-dir; on failure the serial log path is printed for triage.
#
# Usage:
#   scripts/android/ci-guest-binder-regression.sh [--skip-build] [--skip-rootfs]
#       [--disk-img PATH] [--timeout SECS] [--log-dir DIR] [--smp N] [--memory SIZE]
#
# Exit status: 0 if the guest prints "ALL BINDER RAW TESTS PASSED", 1 otherwise.
#
# NOTE: this script runs `make build`, which overwrites the shared kernel.bin
# bundle. Do not run it concurrently with `make unittest` or another guest run.

set -euo pipefail

SKIP_BUILD=0
SKIP_ROOTFS=0
DISK_IMG=""
TIMEOUT=600
LOG_DIR="target/android-logs"
SMP=4
MEMORY=1g

while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1; shift ;;
        --skip-rootfs) SKIP_ROOTFS=1; shift ;;
        --disk-img) DISK_IMG="$2"; shift 2 ;;
        --timeout) TIMEOUT="$2"; shift 2 ;;
        --log-dir) LOG_DIR="$2"; shift 2 ;;
        --smp) SMP="$2"; shift 2 ;;
        --memory) MEMORY="$2"; shift 2 ;;
        *) echo "unknown arg: $1" >&2; exit 2 ;;
    esac
done

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "${REPO_ROOT}"

if [ "${SKIP_BUILD}" -eq 0 ]; then
    if [ ! -f .config ]; then
        cp platforms/kplat-aarch64/qemu_defconfig .config
    fi
    make defconfig
    make build
fi

if [ -z "${DISK_IMG}" ]; then
    DISK_IMG="${REPO_ROOT}/disk.img"
    if [ "${SKIP_ROOTFS}" -eq 0 ]; then
        make rootfs
        make uapps UAPPS=binder-raw-test
        # Force init.sh to fall through to the login shell so /etc/profile.d
        # autostart runs the suites and exits PID 1 (-> guest shutdown).
        debugfs -w -R 'rm /usr/sbin/init' "${DISK_IMG}" >/dev/null 2>&1 || true
    fi
fi

if [ ! -f "${DISK_IMG}" ]; then
    echo "disk image not found: ${DISK_IMG} (run without --skip-rootfs)" >&2
    exit 1
fi

mkdir -p "${LOG_DIR}"
if scripts/android/run-guest-binder-tests.sh \
    --disk-img "${DISK_IMG}" \
    --timeout "${TIMEOUT}" \
    --log-dir "${LOG_DIR}" \
    --smp "${SMP}" \
    --memory "${MEMORY}"; then
    echo "CI GUEST BINDER REGRESSION: PASSED"
    exit 0
fi

echo "CI GUEST BINDER REGRESSION: FAILED (serial logs under ${LOG_DIR})" >&2
exit 1