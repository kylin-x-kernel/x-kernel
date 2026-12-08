#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
# See LICENSES for license details.
#
# Disable the Nterp fast interpreter (G43 Nterp implicit-null-check SIGSEGV).
#
# Every G43 crash is an implicit null check in nterp_op_invoke_interface that
# the ART FaultManager declines to convert to a NullPointerException. The
# switch interpreter uses explicit null checks (no implicit-null-check fault),
# so forcing it removes the whole crash class without touching ART logic.
#
# `-Xint` (Opt::Interpret -> Instrumentation::ForceInterpretOnly) makes the
# runtime use the switch interpreter. It conflicts with `-Xusejit:true`, so
# dalvik.vm.usejit is flipped to false as well. Both are baked into
# /system/build.prop (system logical partition, same debugfs mechanism as
# patch-art-apex.sh); veritymode=logging tolerates the modification.
#
# Usage: patch-nterp-disable.sh [--system-img PATH] [--revert]

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
SYSTEM_IMG="$REPO_ROOT/target/android-images/emulator-32/extracted/x86_64/system.img"
REVERT=0
while [[ $# -gt 0 ]]; do
  case "$1" in
    --system-img) SYSTEM_IMG="$2"; shift 2 ;;
    --revert) REVERT=1; shift ;;
    *) echo "unknown arg: $1" >&2; exit 2 ;;
  esac
done

[[ -f "$SYSTEM_IMG" ]] || { echo "system.img not found: $SYSTEM_IMG" >&2; exit 1; }

# Locate the super partition start and the "system" logical-partition extent.
read -r SYS_SECTOR SYS_SECTORS < <(python3 - "$SYSTEM_IMG" <<'PY'
import struct, sys
img = sys.argv[1]
def rd(f, off, n):
    f.seek(off); return f.read(n)
def u32(b, o): return struct.unpack_from('<I', b, o)[0]
def u64(b, o): return struct.unpack_from('<Q', b, o)[0]
with open(img, 'rb') as f:
    hdr = rd(f, 512, 92)
    part_lba = u64(hdr, 72); num_parts = u32(hdr, 80); part_size = u32(hdr, 84)
    super_start = None
    for i in range(num_parts):
        e = rd(f, part_lba*512 + i*part_size, part_size)
        if e[:16] == b'\0'*16:
            continue
        name = e[56:128].decode('utf-16-le').rstrip('\0')
        if name == 'super':
            super_start = u64(e, 32); break
    if super_start is None:
        print(4096, 1759216); sys.exit(0)
    base = super_start*512
    geo = rd(f, base+4096, 52)
    hdr = rd(f, base+12288, 128)
    if u32(geo, 0) != 0x616c4467 or u32(hdr, 0) != 0x414c5030:
        print(super_start, 1759216); sys.exit(0)
    header_size = u32(hdr, 8); tables_size = u32(hdr, 44)
    def desc(i): return (u32(hdr, 80+i*12), u32(hdr, 84+i*12), u32(hdr, 88+i*12))
    p_off, p_num, p_size = desc(0)
    e_off, e_num, e_size = desc(1)
    tables = rd(f, base+12288+header_size, tables_size)
    sys_ext = None
    for i in range(p_num):
        p = tables[p_off+i*p_size : p_off+(i+1)*p_size]
        name = p[:36].split(b'\0')[0].decode('utf-8', 'replace')
        if name == 'system':
            if u32(p, 44) >= 1:
                sys_ext = u32(p, 40)
            break
    if sys_ext is None:
        print(super_start, 1759216); sys.exit(0)
    e = tables[e_off+sys_ext*e_size : e_off+(sys_ext+1)*e_size]
    num_sectors = u64(e, 0); target_type = u32(e, 8); target_data = u64(e, 12)
    if target_type != 0:
        print(super_start, 1759216); sys.exit(0)
    print(super_start + target_data, num_sectors)
PY
)

echo "[nterp-patch] system.img=$SYSTEM_IMG"
echo "[nterp-patch] system LP sector=$SYS_SECTOR sectors=$SYS_SECTORS"

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
dd if="$SYSTEM_IMG" of="$TMP/system-lp.img" bs=512 skip="$SYS_SECTOR" count="$SYS_SECTORS" status=none

debugfs -R "cat /system/build.prop" "$TMP/system-lp.img" 2>/dev/null > "$TMP/build.prop" || true

if [[ "$REVERT" == 1 ]]; then
  # Restore usejit=true and drop the -Xint extra-opts marker.
  sed -i 's/^dalvik.vm.usejit=false$/dalvik.vm.usejit=true/' "$TMP/build.prop"
  grep -v '^dalvik.vm.extra-opts=-Xint$' "$TMP/build.prop" \
    | grep -v '^# X-Kernel bring-up: disable Nterp' > "$TMP/build.prop.new" || true
  mv "$TMP/build.prop.new" "$TMP/build.prop"
else
  sed -i 's/^dalvik.vm.usejit=true$/dalvik.vm.usejit=false/' "$TMP/build.prop"
  if ! grep -q '^dalvik.vm.extra-opts=-Xint' "$TMP/build.prop"; then
    printf '\n# X-Kernel bring-up: disable Nterp (force switch interpreter, explicit null checks).\ndalvik.vm.extra-opts=-Xint\n' >> "$TMP/build.prop"
  fi
fi

debugfs -w -R "rm /system/build.prop" "$TMP/system-lp.img" >/dev/null 2>&1
debugfs -w -R "write $TMP/build.prop /system/build.prop" "$TMP/system-lp.img" >/dev/null 2>&1

dd if="$TMP/system-lp.img" of="$SYSTEM_IMG" bs=512 seek="$SYS_SECTOR" conv=notrunc status=none
echo "[nterp-patch] usejit=false + extra-opts=-Xint written (revert=$REVERT)."
echo "[nterp-patch] done."