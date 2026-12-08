#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
# See LICENSES for license details.
#
# run-cuttlefish-qemu.sh — launch AOSP Cuttlefish via launch_cvd + qemu_cli.
#
# Baseline mode boots the official Android kernel shipped in the device images.
# Pass --kernel-path / --initramfs-path to boot a custom kernel (X-Kernel) instead.
# Graphics default to guest_swiftshader (software); X-Kernel's virtio-gpu does not
# yet support the gfxstream / host-visible-blob path. See docs/android/testbed.md.
#
# This script does not build a kernel and does not download images.

set -euo pipefail

prog="$(basename -- "$0")"

cvd_dir="${HOME}/cuttlefish"
vm_manager="qemu_cli"
gpu_mode="guest_swiftshader"
kernel_path=""
initramfs_path=""
adb_port="6520"
daemon=1
no_wait=0
do_stop=0
extra_args=()

usage() {
    cat >&2 <<EOF
Usage: ${prog} [options] [-- <extra launch_cvd args>]

Launch Cuttlefish with the qemu_cli VM manager.

Options:
  --cvd-dir <dir>        working dir with extracted images + host package
                         (default: ${cvd_dir})
  --vm-manager <name>    qemu_cli | crosvm (default: ${vm_manager})
  --gpu-mode <mode>      guest_swiftshader | gfxstream | drm_virgl | auto
                         (default: ${gpu_mode})
  --kernel-path <file>   custom kernel image (X-Kernel swap)
  --initramfs-path <file> custom initramfs (default: keep Android first-stage init)
  --adb-port <port>      adb connect port (default: ${adb_port})
  --foreground           run launch_cvd in the foreground (default: daemon)
  --no-wait              do not wait for adb / getprop after launch
  --stop                 stop the running instance (stop_cvd) and exit
  -h, --help             show this help

Anything after -- is forwarded verbatim to launch_cvd, e.g.:
  ${prog} -- --report_anonymous_usage_stats=n --cpus=4
EOF
}

log() { printf '%s: %s\n' "${prog}" "$*" >&2; }
die() { log "error: $*"; exit 1; }

while [[ $# -gt 0 ]]; do
    case "$1" in
        --cvd-dir) cvd_dir="${2:?--cvd-dir needs a value}"; shift 2 ;;
        --vm-manager) vm_manager="${2:?--vm-manager needs a value}"; shift 2 ;;
        --gpu-mode) gpu_mode="${2:?--gpu-mode needs a value}"; shift 2 ;;
        --kernel-path) kernel_path="${2:?--kernel-path needs a value}"; shift 2 ;;
        --initramfs-path) initramfs_path="${2:?--initramfs-path needs a value}"; shift 2 ;;
        --adb-port) adb_port="${2:?--adb-port needs a value}"; shift 2 ;;
        --foreground) daemon=0; shift ;;
        --no-wait) no_wait=1; shift ;;
        --stop) do_stop=1; shift ;;
        -h|--help) usage; exit 0 ;;
        --) shift; extra_args=("$@"); break ;;
        *) usage; die "unknown option: $1" ;;
    esac
done

[[ -d "${cvd_dir}" ]] || die "cvd dir not found: ${cvd_dir} (run fetch-cuttlefish.sh first)"

# Prefer a host package extracted into cvd_dir; fall back to system-wide install.
if [[ -x "${cvd_dir}/bin/launch_cvd" ]]; then
    export PATH="${cvd_dir}/bin:${PATH}"
fi
command -v launch_cvd >/dev/null 2>&1 || die "launch_cvd not found (extract cvd-host_package.tar.gz into ${cvd_dir})"

# Cuttlefish keeps instance state under HOME; point it at the working dir.
export HOME="${cvd_dir}"

if [[ "${do_stop}" -eq 1 ]]; then
    command -v stop_cvd >/dev/null 2>&1 || die "stop_cvd not found"
    log "stopping Cuttlefish"
    stop_cvd
    exit 0
fi

args=(
    "--vm_manager=${vm_manager}"
    "--gpu_mode=${gpu_mode}"
)
if [[ "${daemon}" -eq 1 ]]; then
    args+=("--daemon")
fi
if [[ -n "${kernel_path}" ]]; then
    [[ -f "${kernel_path}" ]] || die "kernel image not found: ${kernel_path}"
    args+=("--kernel_path=${kernel_path}")
    log "using custom kernel: ${kernel_path}"
fi
if [[ -n "${initramfs_path}" ]]; then
    [[ -f "${initramfs_path}" ]] || die "initramfs not found: ${initramfs_path}"
    args+=("--initramfs_path=${initramfs_path}")
fi
if [[ "${#extra_args[@]}" -gt 0 ]]; then
    args+=("${extra_args[@]}")
fi

log "launch_cvd ${args[*]}"
launch_cvd "${args[@]}"

if [[ "${no_wait}" -eq 1 || "${daemon}" -eq 0 ]]; then
    exit 0
fi

if command -v adb >/dev/null 2>&1; then
    log "connecting adb at 127.0.0.1:${adb_port}"
    adb connect "127.0.0.1:${adb_port}" >&2 || log "adb connect failed (instance may still be booting)"
    if adb wait-for-device; then
        sdk="$(adb shell getprop ro.build.version.sdk 2>/dev/null | tr -d '\r' || true)"
        log "device online; ro.build.version.sdk=${sdk:-<unknown>}"
    fi
else
    log "adb not installed; skipping device wait"
fi