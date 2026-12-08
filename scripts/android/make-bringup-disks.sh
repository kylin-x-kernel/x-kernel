#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
# See LICENSES for license details.
#
# Build minimal bring-up disks for the Android emulator userspace probe:
#   metadata.img  — GPT disk with one ext4 partition named "metadata"
#                   (fstab.ranchu mounts /metadata from
#                    /dev/block/pci/.../0000:00:06.0/by-name/metadata).
#   userdata.img  — plain ext4 filesystem (fstab.ranchu /data = /dev/block/vdc,
#                   the whole disk; unencrypted bring-up).
#
# The metadata partition is created empty (formattable); vold's
# /metadata/vold/metadata_encryption key directory is created by vold at runtime.
#
# Usage: make-bringup-disks.sh [--out DIR] [--metadata-mb N] [--userdata-mb N]
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
OUT="$REPO_ROOT/target/android-images/bringup"
META_MB=64
DATA_MB=256

while [[ $# -gt 0 ]]; do
  case "$1" in
    --out) OUT="$2"; shift 2 ;;
    --metadata-mb) META_MB="$2"; shift 2 ;;
    --userdata-mb) DATA_MB="$2"; shift 2 ;;
    -h|--help) grep '^#' "$0" | head -16; exit 0 ;;
    *) echo "unknown arg: $1" >&2; exit 2 ;;
  esac
done

for t in dd sgdisk mkfs.ext4; do
  command -v "$t" >/dev/null || { echo "missing tool: $t" >&2; exit 1; }
done

mkdir -p "$OUT"
META="$OUT/metadata.img"
DATA="$OUT/userdata.img"

# --- metadata.img: GPT + one ext4 partition named "metadata" ---
dd if=/dev/zero of="$META" bs=1M count="$META_MB" status=none
sgdisk -o "$META" >/dev/null
# partition 1 from sector 2048 to end, type 8300 (Linux fs), name "metadata"
sgdisk -n 1:2048:0 -t 1:8300 -c 1:metadata "$META" >/dev/null
# Format the partition in place (offset = 2048 sectors * 512 = 1 MiB).
# Size the ext4 to the GPT partition window exactly (kext4 rejects a filesystem
# larger than the partition). Partition 1 spans sector 2048..last_usable, where
# last_usable = disk_sectors - 34 (backup GPT). blocks = sectors * 512 / 4096.
meta_bytes=$(stat -c %s "$META")
meta_sectors=$((meta_bytes / 512))
part_sectors=$((meta_sectors - 34 - 2048 + 1))
meta_blocks=$((part_sectors * 512 / 4096))
# Android 12's e2fsck (1.45.4) and X-Kernel kext4 do not support the newer
# host-mkfs defaults (orphan_file=FEATURE_C12, metadata_csum_seed, quota,
# project). Disable them so userdata passes e2fsck and metadata stays writable.
MKFS_COMPAT="-O ^orphan_file,^metadata_csum_seed,^quota,^project,^casefold"
mkfs.ext4 -F -q -b 4096 $MKFS_COMPAT -E offset=1048576 -L metadata "$META" "$meta_blocks"
echo "[disks] metadata: $META (${META_MB} MiB, GPT partition 'metadata', ext4)"
sgdisk -p "$META" 2>/dev/null | sed -n '/Number/,$p'

# --- userdata.img: plain ext4 (whole-disk /dev/block/vdc) ---
dd if=/dev/zero of="$DATA" bs=1M count="$DATA_MB" status=none
mkfs.ext4 -F -q $MKFS_COMPAT -L userdata "$DATA"
echo "[disks] userdata: $DATA (${DATA_MB} MiB, plain ext4, label userdata)"

# --- patch system.img vendor LP fstab: /data unencrypted (bring-up) ---
# The real /vendor is a logical partition inside system.img's super; init reads
# fstab.ranchu from it. Strip fileencryption/keydirectory so /data mounts
# unencrypted (avoids vold cryptfs encryptFstab over vsock/fscrypt).
SYSTEM_IMG="$REPO_ROOT/target/android-images/emulator-32/extracted/x86_64/system.img"
if [[ -f "$SYSTEM_IMG" ]]; then
  bash "$REPO_ROOT/scripts/android/patch-vendor-fstab.sh" --system-img "$SYSTEM_IMG"
  # Patch ART APEX linker.config.pb visible=true + apexd.config.verifyApex=false
  # so libnativeloader finds the com_android_art namespace (G31, §58.1).
  bash "$REPO_ROOT/scripts/android/patch-art-apex.sh" --system-img "$SYSTEM_IMG"
  # Disable goldfish-logcat (writes to absent /dev/hvc1, crashes as an updatable
  # process, trips sys.init.updatable_crashing -> restarts zygote; G32, §59).
  bash "$REPO_ROOT/scripts/android/patch-goldfish-logcat.sh" --system-img "$SYSTEM_IMG"
  # system_suspend HAL is left enabled: the binder parked-reader lost-wakeup
  # root cause is fixed in-kernel (BThread::is_idle deferred-work, G35 §60.5),
  # so PowerManagerService's ISystemSuspend ping is serviced normally.
else
  echo "[disks] system.img not found; skip vendor fstab / ART apex patch (run emulator-fetch.sh first)."
fi

echo "[disks] done. Attach metadata at PCI 0x6 (vdd), userdata at 0x5 (vdc)."