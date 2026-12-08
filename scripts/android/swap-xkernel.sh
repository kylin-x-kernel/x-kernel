#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
# See LICENSES for license details.
#
# swap-xkernel.sh — boot Cuttlefish with an X-Kernel image and capture the first
# failure point (console / dmesg / logcat) into a gap report.
#
# Workflow:
#   1. (optional --build) build X-Kernel from a platform defconfig.
#   2. Locate the raw kernel image (target/xkmake/<platform>/<profile>/kernel.bin).
#   3. Launch Cuttlefish via run-cuttlefish-qemu.sh with --kernel_path.
#   4. Capture kernel console + adb dmesg/logcat, grep failure markers, write a
#      gap report for triage (init -> servicemanager -> zygote -> system_server).
#
# This script never edits kernel sources. Building is opt-in via --build.

set -euo pipefail

prog="$(basename -- "$0")"
repo_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)"

cvd_dir="${HOME}/cuttlefish"
kernel_image=""
initramfs_path=""
profile="release"
gpu_mode="guest_swiftshader"
defconfig="platforms/kplat-aarch64/qemu_defconfig"
report_dir="${repo_root}/target/android-logs"
do_build=0
no_wait=0
extra_args=()

usage() {
    cat >&2 <<EOF
Usage: ${prog} [options] [-- <extra launch_cvd args>]

Swap the Cuttlefish guest kernel for an X-Kernel image and capture a gap report.

Options:
  --cvd-dir <dir>        Cuttlefish working dir (default: ${cvd_dir})
  --kernel-image <file>  explicit X-Kernel raw image (default: discover bundle)
  --initramfs-path <file> custom initramfs (default: keep Android first-stage init)
  --profile <name>       bundle profile to discover (default: ${profile})
  --gpu-mode <mode>      guest_swiftshader | gfxstream | ... (default: ${gpu_mode})
  --defconfig <file>     defconfig used by --build (default: ${defconfig})
  --report-dir <dir>     gap report output dir (default: ${report_dir})
  --build                run make defconfig + make build before swapping
  --no-wait              do not wait for adb before capturing logs
  -h, --help             show this help

Discover order for the kernel image:
  --kernel-image, else newest target/xkmake/*/<profile>/kernel.bin
EOF
}

log() { printf '%s: %s\n' "${prog}" "$*" >&2; }
die() { log "error: $*"; exit 1; }

while [[ $# -gt 0 ]]; do
    case "$1" in
        --cvd-dir) cvd_dir="${2:?--cvd-dir needs a value}"; shift 2 ;;
        --kernel-image) kernel_image="${2:?--kernel-image needs a value}"; shift 2 ;;
        --initramfs-path) initramfs_path="${2:?--initramfs-path needs a value}"; shift 2 ;;
        --profile) profile="${2:?--profile needs a value}"; shift 2 ;;
        --gpu-mode) gpu_mode="${2:?--gpu-mode needs a value}"; shift 2 ;;
        --defconfig) defconfig="${2:?--defconfig needs a value}"; shift 2 ;;
        --report-dir) report_dir="${2:?--report-dir needs a value}"; shift 2 ;;
        --build) do_build=1; shift ;;
        --no-wait) no_wait=1; shift ;;
        -h|--help) usage; exit 0 ;;
        --) shift; extra_args=("$@"); break ;;
        *) usage; die "unknown option: $1" ;;
    esac
done

run_script="${repo_root}/scripts/android/run-cuttlefish-qemu.sh"
[[ -x "${run_script}" ]] || die "missing companion script: ${run_script}"

if [[ "${do_build}" -eq 1 ]]; then
    log "building X-Kernel from ${defconfig}"
    ( cd -- "${repo_root}" \
        && cp -- "${defconfig}" .config \
        && make defconfig \
        && make build )
fi

if [[ -z "${kernel_image}" ]]; then
    log "discovering X-Kernel image (profile=${profile})"
    # x86_64 Cuttlefish (qemu_cli) expects a Linux bzImage; X-Kernel ships it as
    # kernel.bzimg (LinuxBoot). aarch64 uses the raw Image (kernel.bin). Prefer
    # kernel.bzimg when present, else fall back to kernel.bin.
    kernel_image="$(find "${repo_root}/target/xkmake" -maxdepth 3 \
        -path "*/${profile}/kernel.bzimg" -type f -printf '%T@ %p\n' 2>/dev/null \
        | sort -rn | head -n 1 | cut -d ' ' -f 2- || true)"
    if [[ -z "${kernel_image}" ]]; then
        kernel_image="$(find "${repo_root}/target/xkmake" -maxdepth 3 \
            -path "*/${profile}/kernel.bin" -type f -printf '%T@ %p\n' 2>/dev/null \
            | sort -rn | head -n 1 | cut -d ' ' -f 2- || true)"
    fi
fi
[[ -n "${kernel_image}" && -f "${kernel_image}" ]] \
    || die "no X-Kernel image found; run 'make build' or pass --kernel-image"
log "kernel image: ${kernel_image}"

[[ -d "${cvd_dir}" ]] || die "cvd dir not found: ${cvd_dir} (run fetch-cuttlefish.sh first)"
mkdir -p -- "${report_dir}"
stamp="$(date -u +%Y%m%dT%H%M%SZ)"
run_dir="${report_dir}/${stamp}"
mkdir -p -- "${run_dir}"

launch_args=(
    "--cvd-dir=${cvd_dir}"
    "--kernel-path=${kernel_image}"
    "--gpu-mode=${gpu_mode}"
)
if [[ -n "${initramfs_path}" ]]; then
    launch_args+=("--initramfs-path=${initramfs_path}")
fi
if [[ "${no_wait}" -eq 1 ]]; then
    launch_args+=("--no-wait")
fi
if [[ "${#extra_args[@]}" -gt 0 ]]; then
    launch_args+=("--" "${extra_args[@]}")
fi

log "launching Cuttlefish with X-Kernel"
"${run_script}" "${launch_args[@]}"

# Best-effort log capture. Cuttlefish log layout varies by version; search the
# common locations and copy whatever exists.
log "capturing logs into ${run_dir}"
for log_dir in "${cvd_dir}/logs" "${cvd_dir}/instances/cvd-1/logs" "${cvd_dir}/cuttlefish_runtime/logs"; do
    if [[ -d "${log_dir}" ]]; then
        cp -a -- "${log_dir}" "${run_dir}/cvd-logs" 2>/dev/null || true
        break
    fi
done

if command -v adb >/dev/null 2>&1; then
    adb shell dmesg >"${run_dir}/dmesg.log" 2>/dev/null || log "dmesg capture failed (guest may not be up)"
    adb logcat -d >"${run_dir}/logcat.log" 2>/dev/null || log "logcat capture failed"
    adb shell getprop >"${run_dir}/getprop.log" 2>/dev/null || true
fi

# Triage: surface the first failure markers across captured logs.
gap_report="${run_dir}/gap-report.txt"
{
    printf 'X-Kernel Cuttlefish gap report\n'
    printf 'timestamp: %s\n' "${stamp}"
    printf 'kernel-image: %s\n' "${kernel_image}"
    printf 'cvd-dir: %s\n\n' "${cvd_dir}"
    printf '== failure markers (first hits) ==\n'
    grep -rniE \
        'kernel panic|Unable to handle|ENOSYS|Unsupported|Unknown syscall|unimplemented|Failed to mount|mount.*failed|No such device|binder.*fail|selinux.*fail|init: .*failed|segfault|Oops' \
        "${run_dir}" 2>/dev/null | head -n 80 || printf '(no markers found — guest may not have booted)\n'
} >"${gap_report}"

log "gap report: ${gap_report}"
log "next: triage init -> servicemanager -> zygote -> system_server -> SurfaceFlinger"