#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
# See LICENSES for license details.
#
# Trim the Nterp fast interpreter (G43 Nterp implicit-null-check SIGSEGV) by
# binary-patching libart.so inside the ART APEX:
#   art::interpreter::CanRuntimeUseNterp()  -> return false
#   art::CanMethodUseNterp()                -> return false
# Each function entry becomes `xor eax,eax; ret` (31 c0 c3). This is a feature
# trim, NOT a change to ART transition logic: with nterp ineligible, ART links
# methods to the switch interpreter (explicit null checks, no implicit-null-check
# fault) while JIT / AOT-compiled code is retained.
#
# libart.so file offset = vaddr - 0x200000 (.text LOAD delta):
#   CanRuntimeUseNterp vaddr 0x991410 -> file 0x791410
#   CanMethodUseNterp  vaddr 0x778920 -> file 0x578920
#
# Same in-place apex_payload.img + re-sign mechanism as patch-art-apex.sh;
# veritymode=logging + apexd.config.verifyApex=false tolerate the modification.
#
# Usage: patch-nterp-binary.sh [--system-img PATH] [--revert]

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
for t in dd debugfs python3 unzip zip keytool; do
  command -v "$t" >/dev/null 2>&1 || { echo "missing tool: $t" >&2; exit 1; }
done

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

echo "[nterp-bin] system.img=$SYSTEM_IMG sector=$SYS_SECTOR sectors=$SYS_SECTORS"
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
dd if="$SYSTEM_IMG" of="$TMP/system-lp.img" bs=512 skip="$SYS_SECTOR" count="$SYS_SECTORS" status=none

CAPEX_PATH=/system/apex/com.google.android.art.capex
debugfs -R "dump $CAPEX_PATH $TMP/art.capex" "$TMP/system-lp.img" 2>/dev/null
[[ -s "$TMP/art.capex" ]] || { echo "[nterp-bin] ERROR: $CAPEX_PATH not found" >&2; exit 1; }
unzip -o "$TMP/art.capex" -d "$TMP/capex" >/dev/null 2>&1 || true
[[ -s "$TMP/capex/original_apex" ]] || { echo "[nterp-bin] ERROR: original_apex missing" >&2; exit 1; }
unzip -o "$TMP/capex/original_apex" apex_payload.img -d "$TMP/orig" >/dev/null 2>&1 || true
[[ -s "$TMP/orig/apex_payload.img" ]] || { echo "[nterp-bin] ERROR: apex_payload.img missing" >&2; exit 1; }
debugfs -R "dump /lib64/libart.so $TMP/libart.so" "$TMP/orig/apex_payload.img" 2>/dev/null
[[ -s "$TMP/libart.so" ]] || { echo "[nterp-bin] ERROR: libart.so missing" >&2; exit 1; }

# Patch (or revert) the two nterp-eligibility functions.
python3 - "$TMP/libart.so" "$REVERT" <<'PY'
import sys
path, revert = sys.argv[1], sys.argv[2] == '1'
b = bytearray(open(path, 'rb').read())
# (file_offset, original_first3, patched_first3)
sites = [
    (0x791410, bytes([0x53, 0x48, 0x8b]), bytes([0x31, 0xc0, 0xc3])),  # CanRuntimeUseNterp
    (0x578920, bytes([0x50, 0x8b, 0x47]), bytes([0x31, 0xc0, 0xc3])),  # CanMethodUseNterp
]
for off, orig, patched in sites:
    cur = bytes(b[off:off+3])
    if revert:
        if cur == patched:
            b[off:off+3] = orig
        elif cur != orig:
            print(f"[nterp-bin] WARN offset {off:#x} unexpected {cur.hex()}, leave", file=sys.stderr)
    else:
        if cur == orig:
            b[off:off+3] = patched
        elif cur == patched:
            pass  # already patched
        else:
            print(f"[nterp-bin] ERROR offset {off:#x} unexpected {cur.hex()}", file=sys.stderr)
            sys.exit(1)
open(path, 'wb').write(b)
print("[nterp-bin] libart.so nterp functions " + ("reverted" if revert else "patched -> return false"))
PY

PAYLOAD_SIZE=$(stat -c %s "$TMP/orig/apex_payload.img")
debugfs -w -R "rm /lib64/libart.so" "$TMP/orig/apex_payload.img" >/dev/null 2>&1
debugfs -w -R "write $TMP/libart.so /lib64/libart.so" "$TMP/orig/apex_payload.img" >/dev/null 2>&1
NEW_PAYLOAD_SIZE=$(stat -c %s "$TMP/orig/apex_payload.img")
if [[ "$PAYLOAD_SIZE" != "$NEW_PAYLOAD_SIZE" ]]; then
  echo "[nterp-bin] ERROR: apex_payload.img size changed ($PAYLOAD_SIZE -> $NEW_PAYLOAD_SIZE)." >&2
  exit 1
fi

read -r PAYLOAD_OFF PAYLOAD_LEN < <(python3 - "$TMP/capex/original_apex" <<'PY'
import struct, sys
path = sys.argv[1]
with open(path, 'rb') as f:
    data = f.read()
eocd = data.rfind(b'PK\x05\x06')
if eocd < 0:
    print(-1, -1); sys.exit(0)
cd_size = struct.unpack_from('<I', data, eocd + 12)[0]
cd_off = struct.unpack_from('<I', data, eocd + 16)[0]
p = cd_off; end = cd_off + cd_size
while p < end:
    if data[p:p+4] != b'PK\x01\x02':
        break
    method = struct.unpack_from('<H', data, p + 10)[0]
    csize = struct.unpack_from('<I', data, p + 20)[0]
    nlen = struct.unpack_from('<H', data, p + 28)[0]
    elen = struct.unpack_from('<H', data, p + 30)[0]
    clen = struct.unpack_from('<H', data, p + 32)[0]
    lho = struct.unpack_from('<I', data, p + 42)[0]
    name = data[p+46:p+46+nlen].decode('utf-8', 'replace')
    if name == 'apex_payload.img':
        if method != 0:
            print(-1, -1); sys.exit(0)
        lnlen = struct.unpack_from('<H', data, lho + 26)[0]
        lelen = struct.unpack_from('<H', data, lho + 28)[0]
        doff = lho + 30 + lnlen + lelen
        print(doff, csize); sys.exit(0)
    p += 46 + nlen + elen + clen
print(-1, -1)
PY
)
if [[ "$PAYLOAD_OFF" -lt 0 || "$PAYLOAD_LEN" != "$PAYLOAD_SIZE" ]]; then
  echo "[nterp-bin] ERROR: apex_payload.img not STORED at expected size." >&2
  exit 1
fi
dd if="$TMP/orig/apex_payload.img" of="$TMP/capex/original_apex" bs=1 seek="$PAYLOAD_OFF" conv=notrunc status=none

APKSIGNER=$(ls -1 /opt/android-sdk/build-tools/*/apksigner 2>/dev/null | sort -V | tail -1)
[[ -n "$APKSIGNER" ]] || { echo "[nterp-bin] ERROR: apksigner not found" >&2; exit 1; }
KS="$REPO_ROOT/target/android-images/bringup-debug.keystore"
if [[ ! -f "$KS" ]]; then
  keytool -genkeypair -keystore "$KS" -storepass android -keypass android \
    -alias androiddebugkey -dname "CN=Android Debug,O=Android,C=US" \
    -keyalg RSA -keysize 2048 -validity 10000 >/dev/null 2>&1
fi
"$APKSIGNER" sign --ks "$KS" --ks-pass pass:android --key-pass pass:android \
  --ks-key-alias androiddebugkey --v1-signing-enabled true --v2-signing-enabled true \
  --v3-signing-enabled true "$TMP/capex/original_apex"
"$APKSIGNER" verify "$TMP/capex/original_apex" >/dev/null 2>&1 \
  || { echo "[nterp-bin] ERROR: re-signed original_apex failed verify" >&2; exit 1; }
( cd "$TMP/capex" && rm -f "$TMP/art.capex.new" \
  && zip -X -r "$TMP/art.capex.new" AndroidManifest.xml META-INF apex_build_info.pb apex_manifest.pb apex_pubkey original_apex >/dev/null 2>&1 )
"$APKSIGNER" sign --ks "$KS" --ks-pass pass:android --key-pass pass:android \
  --ks-key-alias androiddebugkey --v1-signing-enabled true --v2-signing-enabled true \
  --v3-signing-enabled true "$TMP/art.capex.new"
"$APKSIGNER" verify "$TMP/art.capex.new" >/dev/null 2>&1 \
  || { echo "[nterp-bin] ERROR: re-signed outer capex failed verify" >&2; exit 1; }

debugfs -w -R "rm $CAPEX_PATH" "$TMP/system-lp.img" >/dev/null 2>&1
debugfs -w -R "write $TMP/art.capex.new $CAPEX_PATH" "$TMP/system-lp.img" >/dev/null 2>&1

debugfs -R "cat /system/build.prop" "$TMP/system-lp.img" 2>/dev/null > "$TMP/build.prop" || true
if ! grep -q '^apexd.config.verifyApex=false' "$TMP/build.prop"; then
  printf '\n# X-Kernel bring-up: patched ART capex breaks zip signature + payload hashtree.\napexd.config.verifyApex=false\n' >> "$TMP/build.prop"
  debugfs -w -R "rm /system/build.prop" "$TMP/system-lp.img" >/dev/null 2>&1
  debugfs -w -R "write $TMP/build.prop /system/build.prop" "$TMP/system-lp.img" >/dev/null 2>&1
fi

dd if="$TMP/system-lp.img" of="$SYSTEM_IMG" bs=512 seek="$SYS_SECTOR" conv=notrunc status=none
echo "[nterp-bin] done (revert=$REVERT)."