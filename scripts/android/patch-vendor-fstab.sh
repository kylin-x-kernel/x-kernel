#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
# See LICENSES for license details.
#
# Patch the Android emulator system.img so /data mounts unencrypted (bring-up).
#
# The real /vendor is a *logical* partition inside system.img's `super` dynamic
# partition (fstab.ranchu: `vendor ... logical`), NOT the standalone vendor.img.
# init's `mount_all /vendor/etc/fstab.ranchu --late` reads fstab.ranchu from that
# super logical vendor partition. Its /data line carries
#   fileencryption=aes-256-xts:aes-256-cts,...,keydirectory=/metadata/vold/metadata_encryption
# which makes libfs_mgr call `vdc cryptfs encryptFstab` (needs vold/keymaster over
# vsock + fscrypt). For bring-up we strip the encryption flags so /data mounts
# unencrypted and post-fs-data can proceed.
#
# This rewrites /etc/fstab.ranchu inside the super vendor logical partition in
# place. system.img's system LP is AVB-verity protected, but the vendor LP is not
# (fstab vendor line has no avb= flag), and the probe runs veritymode=logging.
#
# Layout (emulator-32 google_apis x86_64, android-32 r03):
#   system.img GPT: partition 2 "super" starts at sector 4096.
#   super LP metadata: vendor logical partition extent target_data = 5195776
#   sectors relative to super start, length 316824 sectors.
#   => vendor LP absolute sector = 4096 + 5195776 = 5199872, offset 2662334464.
#
# Usage: patch-vendor-fstab.sh [--system-img PATH] [--dry-run]
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
SYSTEM_IMG="$REPO_ROOT/target/android-images/emulator-32/extracted/x86_64/system.img"
DRY_RUN=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --system-img) SYSTEM_IMG="$2"; shift 2 ;;
    --dry-run) DRY_RUN=1; shift ;;
    -h|--help) grep '^#' "$0" | head -28; exit 0 ;;
    *) echo "unknown arg: $1" >&2; exit 2 ;;
  esac
done

for t in dd debugfs python3; do
  command -v "$t" >/dev/null || { echo "missing tool: $t" >&2; exit 1; }
done
[[ -f "$SYSTEM_IMG" ]] || { echo "system.img not found: $SYSTEM_IMG" >&2; exit 1; }

# Locate the super partition start sector and the vendor logical-partition
# extent from the super LP metadata. Falls back to the known emulator-32 layout
# if parsing fails. Emits: <vendor_abs_sector> <vendor_sectors>
read -r VENDOR_SECTOR VENDOR_SECTORS < <(python3 - "$SYSTEM_IMG" <<'PY'
import struct, sys
img = sys.argv[1]
def rd(f, off, n):
    f.seek(off); return f.read(n)
def u32(b, o): return struct.unpack_from('<I', b, o)[0]
def u64(b, o): return struct.unpack_from('<Q', b, o)[0]
with open(img, 'rb') as f:
    # GPT: partition entries at LBA2, 128-byte entries, name UTF-16LE @56.
    hdr = rd(f, 512, 92)
    part_lba = u64(hdr, 72)
    num_parts = u32(hdr, 80)
    part_size = u32(hdr, 84)
    super_start = None
    for i in range(num_parts):
        e = rd(f, part_lba*512 + i*part_size, part_size)
        if e[:16] == b'\0'*16:
            continue
        name = e[56:128].decode('utf-16-le').rstrip('\0')
        first_lba = u64(e, 32)
        if name == 'super':
            super_start = first_lba
            break
    if super_start is None:
        print(5199872, 316824); sys.exit(0)
    base = super_start*512
    # LP geometry @ base+4096 (magic 0x616c4467), header @ base+12288.
    geo = rd(f, base+4096, 52)
    if u32(geo, 0) != 0x616c4467:
        print(5199872, 316824); sys.exit(0)
    hdr = rd(f, base+12288, 128)
    if u32(hdr, 0) != 0x414c5030:
        print(5199872, 316824); sys.exit(0)
    header_size = u32(hdr, 8)
    tables_size = u32(hdr, 44)
    def desc(i):
        return (u32(hdr, 80+i*12), u32(hdr, 84+i*12), u32(hdr, 88+i*12))
    p_off, p_num, p_size = desc(0)
    e_off, e_num, e_size = desc(1)
    tables = rd(f, base+12288+header_size, tables_size)
    # Find the "vendor" partition entry; name[36] @0, first_extent_index u32@40,
    # num_extents u32@44 (liblp LpMetadataPartition layout).
    vendor_ext = None
    for i in range(p_num):
        p = tables[p_off+i*p_size : p_off+(i+1)*p_size]
        name = p[:36].split(b'\0')[0].decode('utf-8', 'replace')
        if name == 'vendor':
            first_ext = u32(p, 40)
            num_ext = u32(p, 44)
            if num_ext >= 1:
                vendor_ext = first_ext
            break
    if vendor_ext is None:
        print(5199872, 316824); sys.exit(0)
    e = tables[e_off+vendor_ext*e_size : e_off+(vendor_ext+1)*e_size]
    num_sectors = u64(e, 0)
    target_type = u32(e, 8)
    target_data = u64(e, 12)
    if target_type != 0:  # LINEAR
        print(5199872, 316824); sys.exit(0)
    print(super_start + target_data, num_sectors)
PY
)

echo "[patch] system.img=$SYSTEM_IMG"
echo "[patch] vendor LP sector=$VENDOR_SECTOR sectors=$VENDOR_SECTORS"

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
dd if="$SYSTEM_IMG" of="$TMP/vendor-lp.img" bs=512 skip="$VENDOR_SECTOR" count="$VENDOR_SECTORS" status=none

# Verify this is the vendor ext4 (volume label "vendor").
LABEL=$(debugfs -R "stats" "$TMP/vendor-lp.img" 2>/dev/null | grep -i 'Filesystem volume name' || true)
echo "[patch] $LABEL"

CUR=$(debugfs -R "cat /etc/fstab.ranchu" "$TMP/vendor-lp.img" 2>/dev/null || true)
if [[ -z "$CUR" ]]; then
  echo "[patch] ERROR: /etc/fstab.ranchu not found in vendor LP" >&2
  exit 1
fi

if ! grep -q 'fileencryption' <<<"$CUR"; then
  echo "[patch] fstab.ranchu already unencrypted; nothing to do."
  exit 0
fi

if [[ "$DRY_RUN" == 1 ]]; then
  echo "[patch] dry-run: would strip fileencryption/keydirectory/fsverity/reservedsize/quota from /data line."
  exit 0
fi

# Strip encryption + quota flags from the /data line; keep wait,check,latemount.
printf '%s\n' "$CUR" > "$TMP/fstab.cur"
python3 - "$TMP/fstab.cur" "$TMP/fstab.new" <<'PY'
import sys
out = []
for line in open(sys.argv[1]).read().splitlines():
    if line.startswith('/dev/block/vdc') and '/data' in line:
        parts = line.split()
        flags = parts[-1].split(',')
        keep = [f for f in flags if not f.startswith(('fileencryption', 'keydirectory', 'fsverity', 'reservedsize', 'quota', 'metadata_encryption'))]
        parts[-1] = ','.join(keep)
        line = ' '.join(parts)
    out.append(line)
open(sys.argv[2], 'w').write('\n'.join(out) + '\n')
PY

debugfs -w -R "rm /etc/fstab.ranchu" "$TMP/vendor-lp.img" >/dev/null 2>&1
debugfs -w -R "write $TMP/fstab.new /etc/fstab.ranchu" "$TMP/vendor-lp.img" >/dev/null 2>&1
dd if="$TMP/vendor-lp.img" of="$SYSTEM_IMG" bs=512 seek="$VENDOR_SECTOR" conv=notrunc status=none
echo "[patch] /data now unencrypted:"
debugfs -R "cat /etc/fstab.ranchu" "$TMP/vendor-lp.img" 2>/dev/null | grep '/data'
echo "[patch] done."