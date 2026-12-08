#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
# See LICENSES for license details.
#
# fetch-cuttlefish.sh — download / verify / extract AOSP Cuttlefish artifacts.
#
# Fetches the device image zip and the cvd host package from ci.android.com,
# verifies archive integrity, and extracts both into a single working directory
# that run-cuttlefish-qemu.sh and swap-xkernel.sh consume.
#
# Two modes:
#   * remote: requires --build-id (ci.android.com artifacts are build-numbered).
#   * offline: pass --img-zip and --host-tar pointing at already-downloaded files.
#
# Nothing here builds or runs a kernel. See docs/android/testbed.md.

set -euo pipefail

prog="$(basename -- "$0")"

branch="aosp-android-latest-release"
target="aosp_cf_arm64_only_phone-userdebug"
build_id=""
out_dir="${HOME}/cuttlefish"
img_zip=""
host_tar=""
img_name_override=""
dry_run=0
skip_host=0

usage() {
    cat >&2 <<EOF
Usage: ${prog} [options]

Download and extract Cuttlefish device images + cvd host package.

Options:
  --branch <name>      ci.android.com branch (default: ${branch})
  --target <name>      build target (default: ${target})
                       e.g. aosp_cf_x86_64_phone-userdebug
  --build-id <id>      ci.android.com build number (required for remote fetch)
  --out <dir>          extraction directory (default: ${out_dir})
  --img-zip <file>     local device image zip (offline mode)
  --img-name <name>    override device image artifact name (default: computed)
  --host-tar <file>    local cvd-host_package.tar.gz (offline mode)
  --skip-host          do not fetch/extract the cvd host package
  --dry-run            print resolved URLs/paths without downloading
  -h, --help           show this help

Remote URL layout (buildId-first):
  https://ci.android.com/builds/submitted/<build-id>/<target>/latest/
    <target-without-variant-or-_only>-img-<build-id>.zip
    cvd-host_package.tar.gz

Find the build number via:
  https://ci.android.com/builds/branches/<branch>/status.json
  (targets[].last_known_good_build for your target).
EOF
}

log() { printf '%s: %s\n' "${prog}" "$*" >&2; }
die() { log "error: $*"; exit 1; }

while [[ $# -gt 0 ]]; do
    case "$1" in
        --branch) branch="${2:?--branch needs a value}"; shift 2 ;;
        --target) target="${2:?--target needs a value}"; shift 2 ;;
        --build-id) build_id="${2:?--build-id needs a value}"; shift 2 ;;
        --out) out_dir="${2:?--out needs a value}"; shift 2 ;;
        --img-zip) img_zip="${2:?--img-zip needs a value}"; shift 2 ;;
        --img-name) img_name_override="${2:?--img-name needs a value}"; shift 2 ;;
        --host-tar) host_tar="${2:?--host-tar needs a value}"; shift 2 ;;
        --skip-host) skip_host=1; shift ;;
        --dry-run) dry_run=1; shift ;;
        -h|--help) usage; exit 0 ;;
        *) usage; die "unknown option: $1" ;;
    esac
done

need() { command -v "$1" >/dev/null 2>&1 || die "missing required tool: $1"; }

# The image artifact prefix drops the build variant suffix (-userdebug/-eng)
# and the "_only" infix (target aosp_cf_x86_64_only_phone-userdebug ships as
# aosp_cf_x86_64_phone-img-<id>.zip). Pass --img-name to override when a target
# uses a different artifact naming (e.g. some arm64 builds).
img_prefix="${target%-userdebug}"
img_prefix="${img_prefix%-eng}"
img_prefix="${img_prefix/_only/}"

# Public artifact layout is buildId-first (verified against ci.android.com):
#   /builds/submitted/<build-id>/<target>/latest/<artifact>
# Discover build ids via /builds/branches/<branch>/status.json (last_known_good_build).
remote_base="https://ci.android.com/builds/submitted/${build_id}/${target}/latest"
if [[ -n "${img_name_override}" ]]; then
    img_name="${img_name_override}"
else
    img_name="${img_prefix}-img-${build_id}.zip"
fi
host_name="cvd-host_package.tar.gz"

# Resolve source paths/URLs for the device image.
if [[ -n "${img_zip}" ]]; then
    [[ -f "${img_zip}" ]] || die "img zip not found: ${img_zip}"
    img_src="${img_zip}"
    img_is_local=1
else
    [[ -n "${build_id}" ]] || die "remote fetch needs --build-id (or pass --img-zip)"
    img_src="${remote_base}/${img_name}"
    img_is_local=0
fi

# Resolve source paths/URLs for the host package.
host_src=""
host_is_local=0
if [[ "${skip_host}" -eq 0 ]]; then
    if [[ -n "${host_tar}" ]]; then
        [[ -f "${host_tar}" ]] || die "host tar not found: ${host_tar}"
        host_src="${host_tar}"
        host_is_local=1
    else
        [[ -n "${build_id}" ]] || die "remote fetch needs --build-id (or pass --host-tar)"
        host_src="${remote_base}/${host_name}"
        host_is_local=0
    fi
fi

log "branch=${branch} target=${target} build_id=${build_id:-<local>}"
log "out_dir=${out_dir}"
log "image: ${img_src}"
if [[ -n "${host_src}" ]]; then
    log "host:  ${host_src}"
fi

if [[ "${dry_run}" -eq 1 ]]; then
    log "dry-run: nothing downloaded"
    exit 0
fi

need unzip
need tar
if [[ "${img_is_local}" -eq 0 || "${host_is_local}" -eq 0 ]]; then
    need curl
fi

mkdir -p -- "${out_dir}"

fetch_one() {
    # fetch_one <url-or-path> <is_local> <dest-file>
    local src="$1" is_local="$2" dest="$3"
    if [[ "${is_local}" -eq 1 ]]; then
        cp -- "${src}" "${dest}"
    else
        log "downloading ${src}"
        curl --fail --location --retry 3 --retry-delay 2 \
            --output "${dest}" "${src}"
    fi
}

img_dest="${out_dir}/${img_name}"
if [[ "${img_is_local}" -eq 1 ]]; then
    img_dest="${out_dir}/$(basename -- "${img_zip}")"
fi
fetch_one "${img_src}" "${img_is_local}" "${img_dest}"
log "verifying image archive"
unzip -tqq "${img_dest}" >/dev/null || die "image zip failed integrity check: ${img_dest}"
log "extracting image into ${out_dir}"
unzip -oqq "${img_dest}" -d "${out_dir}"

if [[ -n "${host_src}" ]]; then
    host_dest="${out_dir}/${host_name}"
    if [[ "${host_is_local}" -eq 1 ]]; then
        host_dest="${out_dir}/$(basename -- "${host_tar}")"
    fi
    fetch_one "${host_src}" "${host_is_local}" "${host_dest}"
    log "verifying host archive"
    tar -tzf "${host_dest}" >/dev/null || die "host tar failed integrity check: ${host_dest}"
    log "extracting host package into ${out_dir}"
    tar -xzf "${host_dest}" -C "${out_dir}"
fi

log "done. Working directory: ${out_dir}"
log "next: scripts/android/run-cuttlefish-qemu.sh --cvd-dir ${out_dir}"