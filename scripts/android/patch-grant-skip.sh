#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
# See LICENSES for license details.
#
# Patch a compiled services.odex method to return immediately, using the
# oatdump-authoritative code offset (NOT the unreliable methods_offsets array
# bases). The grant boot task
#   PermissionPolicyService.grantOrUpgradeDefaultRuntimePermissionsIfNeeded
# blocks system_server main on AndroidFuture.get() waiting for the
# PermissionController app, which stalls on the PowerManagerService mLock
# monitor chain (G43 PMS deadlock, §93/§96). Returning early lets boot proceed
# past this stall to systemReady -> Launcher.
#
# oatdump (svc_pair/services.odex + services.vdex) authoritative:
#   grant dex_method_idx=16947 code_offset=0x027a8180 (file 0x27a9180, ELF wrap
#   oat begin 0x1000). First bytes 48 85 84 24 ... (stack-check prologue).
#   Patch first byte -> c3 (return-void). Recompute oat adler32 over oat[12:].
#
# Mechanism: same GPT-super -> LP-metadata -> system-extent debugfs path as
# patch-xkdiag.sh / patch-art-apex.sh. In-place same-size byte patch keeps the
# system LP extent allocation stable. One-shot backup <system.img>.bak-grantfix.
#
# Usage: patch-grant-skip.sh [--system-img PATH] [--revert] [--dry-run]
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
SYSTEM_IMG="$REPO_ROOT/target/android-images/emulator-32/extracted/x86_64/system.img"
ODEX_PATH=/system/framework/oat/x86_64/services.odex
# oatdump-authoritative compiled code offset (rel oat) for the grant method.
GRANT_CODE_OFF=0x027a8180
REVERT=0
DRY_RUN=0
while [[ $# -gt 0 ]]; do
  case "$1" in
    --system-img) SYSTEM_IMG="$2"; shift 2 ;;
    --revert) REVERT=1; shift ;;
    --dry-run) DRY_RUN=1; shift ;;
    *) echo "unknown arg: $1" >&2; exit 2 ;;
  esac
done

[[ -f "$SYSTEM_IMG" ]] || { echo "system.img not found: $SYSTEM_IMG" >&2; exit 1; }
for t in dd debugfs python3; do
  command -v "$t" >/dev/null || { echo "missing tool: $t" >&2; exit 1; }
done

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
if [[ "$SYS_SECTOR" == 0 ]]; then
  echo "[grantfix] ERROR: could not locate system LP extent" >&2; exit 1
fi
echo "[grantfix] system.img=$SYSTEM_IMG sector=$SYS_SECTOR sectors=$SYS_SECTORS revert=$REVERT"
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
dd if="$SYSTEM_IMG" of="$TMP/system-lp.img" bs=512 skip="$SYS_SECTOR" count="$SYS_SECTORS" status=none
debugfs -R "dump $ODEX_PATH $TMP/services.odex" "$TMP/system-lp.img" 2>/dev/null
[[ -s "$TMP/services.odex" ]] || { echo "[grantfix] ERROR: $ODEX_PATH not found" >&2; exit 1; }

python3 - "$TMP/services.odex" "$GRANT_CODE_OFF" "$REVERT" <<'PY'
import struct, sys, zlib
path, code_off, revert = sys.argv[1], int(sys.argv[2], 16), sys.argv[3] == '1'
OAT = 0x1000
f = bytearray(open(path, 'rb').read())
fileoff = OAT + code_off
# grant prologue first byte 0x48 (REX.W prefix of stack-check). Patched -> 0xc3.
cur = f[fileoff]
if revert:
    if cur != 0xc3:
        print('[grantfix] grant method not patched (cur=%#x); nothing to revert' % cur); sys.exit(3)
    f[fileoff] = 0x48
else:
    if cur == 0xc3:
        print('[grantfix] grant method already patched'); sys.exit(3)
    if cur != 0x48:
        print('[grantfix] ERROR: unexpected grant prologue byte %#x (offset wrong?)' % cur); sys.exit(1)
    f[fileoff] = 0xc3
# Oat adler32 covers the oat data (.rodata oatdata..oatlastword), NOT .text code.
# Keep the original checksum unchanged when patching compiled code.
adler = struct.unpack_from('<I', f, OAT + 8)[0]
open(path, 'wb').write(f)
print('[grantfix] grant code fileoff=%#x %s, adler32 kept=%#x' % (fileoff, 'reverted' if revert else 'patched c3', adler))
PY
rc=$?
if [[ $rc == 3 ]]; then
  echo "[grantfix] already in requested state."; exit 0
elif [[ $rc != 0 ]]; then
  exit "$rc"
fi

if [[ "$DRY_RUN" == 1 ]]; then
  echo "[grantfix] dry-run: would patch grant method."; exit 0
fi

BACKUP="$SYSTEM_IMG.bak-grantfix"
if [[ ! -f "$BACKUP" ]]; then
  cp "$SYSTEM_IMG" "$BACKUP"; echo "[grantfix] backup: $BACKUP"
fi
LP_SIZE=$(stat -c %s "$TMP/system-lp.img")
debugfs -w -R "rm $ODEX_PATH" "$TMP/system-lp.img" >/dev/null 2>&1
debugfs -w -R "write $TMP/services.odex $ODEX_PATH" "$TMP/system-lp.img" >/dev/null 2>&1
NEW_LP_SIZE=$(stat -c %s "$TMP/system-lp.img")
if [[ "$LP_SIZE" != "$NEW_LP_SIZE" ]]; then
  echo "[grantfix] ERROR: system LP size changed ($LP_SIZE -> $NEW_LP_SIZE); refusing write-back." >&2
  exit 1
fi
debugfs -R "dump $ODEX_PATH $TMP/services.check" "$TMP/system-lp.img" 2>/dev/null
cmp -s "$TMP/services.odex" "$TMP/services.check" \
  || { echo "[grantfix] ERROR: services.odex read-back differs" >&2; exit 1; }
dd if="$TMP/system-lp.img" of="$SYSTEM_IMG" bs=512 seek="$SYS_SECTOR" conv=notrunc status=none
echo "[grantfix] wrote patched services.odex back to $SYSTEM_IMG"