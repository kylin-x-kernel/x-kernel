#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
# See LICENSES for license details.
#
# Download an Android emulator x86_64 system image from dl.google.com (anonymous).
# Cuttlefish artifacts on ci.android.com need authenticated/signed GCS URLs; the
# emulator SDK images are publicly downloadable and provide a usable AOSP
# userspace source (system/vendor/ramdisk) for X-Kernel boot bring-up.
#
# Usage:
#   emulator-fetch.sh [--api 32] [--tag google_apis] [--rev r03] [--out DIR]
#
# The image zip contains ramdisk.img (cpio), system.img, vendor.img, and a
# ranchu kernel (we substitute X-Kernel kernel.bzimg). Emulator images expect
# goldfish/ranchu devices; see docs/android/emulator-path.md for the gap list.
set -euo pipefail

API=32
TAG=google_apis
REV=r03
OUT=TARGET_ANDROID_IMAGES_EMULATOR

while [[ $# -gt 0 ]]; do
  case "$1" in
    --api) API="$2"; shift 2 ;;
    --tag) TAG="$2"; shift 2 ;;
    --rev) REV="$2"; shift 2 ;;
    --out) OUT="$2"; shift 2 ;;
    -h|--help) grep '^#' "$0" | head -20; exit 0 ;;
    *) echo "unknown arg: $1" >&2; exit 2 ;;
  esac
done

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
if [[ "$OUT" == TARGET_ANDROID_IMAGES_EMULATOR ]]; then
  OUT="$REPO_ROOT/target/android-images/emulator-$API"
fi
mkdir -p "$OUT"

NAME="x86_64-${API}_${REV}.zip"
URL="https://dl.google.com/android/repository/sys-img/${TAG}/${NAME}"

echo "[fetch] $URL"
code=$(curl -s -o /dev/null -w '%{http_code}' --max-time 30 -I "$URL")
if [[ "$code" != 200 ]]; then
  echo "[fetch] HEAD $code — try other --api/--rev (probe google_apis x86_64-32_r02/r03 known good)" >&2
  exit 1
fi

if [[ ! -f "$OUT/$NAME" ]]; then
  curl -fL --retry 3 --max-time 3600 -o "$OUT/$NAME" "$URL"
fi
echo "[fetch] downloaded $OUT/$NAME ($(stat -c%s "$OUT/$NAME") bytes)"

if command -v unzip >/dev/null; then
  unzip -o -q "$OUT/$NAME" -d "$OUT/extracted"
  echo "[fetch] extracted to $OUT/extracted"
  find "$OUT/extracted" -maxdepth 2 -type f | head -30
fi