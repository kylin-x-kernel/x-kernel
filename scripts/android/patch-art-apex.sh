#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
# See LICENSES for license details.
#
# Patch the ART APEX linker.config.pb so its linker namespace is exported
# (visible=true), and disable apexd signature/verity verification for bring-up.
#
# Why (docs/android/xkernel-boot-gap.md §58, G31):
#   zygote -> art::Runtime::Start -> LoadNativeLibrary -> libnativeloader
#   OpenNativeLibrary aborts:
#     LOG_ALWAYS_FATAL_IF(boot_namespace == nullptr,
#                         "Error finding namespace of apex: no namespace called %s")
#   The emulator-32 com.google.android.art.capex linker.config.pb carries only
#   two permitted_paths (field 1) and NO `visible` field (field 2). linkerconfig
#   reads is_visible_ from that field, so the ART namespace is never exported and
#   libnativeloader cannot find "com_android_art". The runtime/media APEX pb have
#   visible=true (0x10 0x01); ART's is exactly 38 bytes without it. Appending the
#   protobuf field-2 varint `10 01` (visible=true) makes linkerconfig export it.
#
#   The payload edit is done IN PLACE inside original_apex (preserving its zip
#   headers), then original_apex is RE-SIGNED with a bring-up debug key via
#   apksigner (v1+v2+v3): PackageManagerService verifies the decompressed APEX
#   with APK Signature Scheme v3 (SHA-512 content digest), which the edit breaks
#   (G36, §60.7). Only the outer capex is re-zipped; its signature and the payload
#   dm-verity hashtree no longer match apex_manifest.pb, so apexd skips both when
#   apexd.config.verifyApex=false (added to /system/build.prop). The system LP is
#   AVB-verity protected, but the probe runs androidboot.veritymode=logging +
#   verifiedbootstate=orange, tolerating the hash mismatch (same as vendor fstab).
#
# Chain: system.img GPT "super" -> LP metadata "system" extent -> system LP ext4
#   -> /system/apex/com.google.android.art.capex (zip) -> original_apex (zip)
#   -> apex_payload.img (ext4) -> /etc/linker.config.pb.
#
# Usage: patch-art-apex.sh [--system-img PATH] [--dry-run]
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
SYSTEM_IMG="$REPO_ROOT/target/android-images/emulator-32/extracted/x86_64/system.img"
DRY_RUN=0
FORCE=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --system-img) SYSTEM_IMG="$2"; shift 2 ;;
    --dry-run) DRY_RUN=1; shift ;;
    --force) FORCE=1; shift ;;
    -h|--help) grep '^#' "$0" | head -34; exit 0 ;;
    *) echo "unknown arg: $1" >&2; exit 2 ;;
  esac
done

for t in dd debugfs python3 unzip zip keytool; do
  command -v "$t" >/dev/null || { echo "missing tool: $t" >&2; exit 1; }
done
[[ -f "$SYSTEM_IMG" ]] || { echo "system.img not found: $SYSTEM_IMG" >&2; exit 1; }

# Locate the super partition start and the "system" logical-partition extent.
# Emits: <system_abs_sector> <system_sectors>. Falls back to the known layout.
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

echo "[art-patch] system.img=$SYSTEM_IMG"
echo "[art-patch] system LP sector=$SYS_SECTOR sectors=$SYS_SECTORS"

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
dd if="$SYSTEM_IMG" of="$TMP/system-lp.img" bs=512 skip="$SYS_SECTOR" count="$SYS_SECTORS" status=none

CAPEX_PATH=/system/apex/com.google.android.art.capex
debugfs -R "dump $CAPEX_PATH $TMP/art.capex" "$TMP/system-lp.img" 2>/dev/null
[[ -s "$TMP/art.capex" ]] || { echo "[art-patch] ERROR: $CAPEX_PATH not found" >&2; exit 1; }

# Extract capex -> original_apex (kept INTACT) -> apex_payload.img -> pb.
#
# G35c (§60.7): rebuilding original_apex from scratch drops its inner
# META-INF/CERT.{SF,RSA} + MANIFEST.MF signatures, so PackageManagerService
# collectCertificates() hits a fatal parse error and zygote restart-loops.
# Instead we patch apex_payload.img IN PLACE (debugfs rewrite of linker.config.pb
# keeps the ext4 image size constant) and overwrite only the STORED
# apex_payload.img byte range inside original_apex, preserving every zip header
# and the inner META-INF signatures. Only the outer capex is re-zipped (its
# signature is skipped via apexd.config.verifyApex=false).
unzip -o "$TMP/art.capex" -d "$TMP/capex" >/dev/null 2>&1 || true
[[ -s "$TMP/capex/original_apex" ]] || { echo "[art-patch] ERROR: original_apex missing in capex" >&2; exit 1; }
unzip -o "$TMP/capex/original_apex" apex_payload.img -d "$TMP/orig" >/dev/null 2>&1 || true
[[ -s "$TMP/orig/apex_payload.img" ]] || { echo "[art-patch] ERROR: apex_payload.img missing" >&2; exit 1; }
debugfs -R "dump /etc/linker.config.pb $TMP/pb" "$TMP/orig/apex_payload.img" 2>/dev/null

if [[ "$FORCE" == 0 ]] && python3 - "$TMP/pb" <<'PY'
import sys
b = open(sys.argv[1], 'rb').read()
sys.exit(0 if b'\x10\x01' in b else 1)
PY
then
  echo "[art-patch] linker.config.pb already visible=true; nothing to do (use --force to re-patch)."
  exit 0
fi

if [[ "$DRY_RUN" == 1 ]]; then
  echo "[art-patch] dry-run: would in-place append visible=true (10 01) to ART linker.config.pb + apexd.config.verifyApex=false."
  exit 0
fi

# Append protobuf field-2 varint visible=true (idempotent under --force).
if ! python3 -c "import sys; sys.exit(0 if b'\x10\x01' in open(sys.argv[1],'rb').read() else 1)" "$TMP/pb"; then
  printf '\x10\x01' >> "$TMP/pb"
fi
PAYLOAD_SIZE=$(stat -c %s "$TMP/orig/apex_payload.img")
debugfs -w -R "rm /etc/linker.config.pb" "$TMP/orig/apex_payload.img" >/dev/null 2>&1
debugfs -w -R "write $TMP/pb /etc/linker.config.pb" "$TMP/orig/apex_payload.img" >/dev/null 2>&1
NEW_PAYLOAD_SIZE=$(stat -c %s "$TMP/orig/apex_payload.img")
if [[ "$PAYLOAD_SIZE" != "$NEW_PAYLOAD_SIZE" ]]; then
  echo "[art-patch] ERROR: apex_payload.img size changed ($PAYLOAD_SIZE -> $NEW_PAYLOAD_SIZE); in-place overwrite unsafe." >&2
  exit 1
fi

# Locate the STORED apex_payload.img data offset inside original_apex and
# overwrite just that byte range (preserves zip headers + inner META-INF).
read -r PAYLOAD_OFF PAYLOAD_LEN < <(python3 - "$TMP/capex/original_apex" <<'PY'
import struct, sys
path = sys.argv[1]
with open(path, 'rb') as f:
    data = f.read()
# Find End Of Central Directory.
eocd = data.rfind(b'PK\x05\x06')
if eocd < 0:
    print(-1, -1); sys.exit(0)
cd_size = struct.unpack_from('<I', data, eocd + 12)[0]
cd_off = struct.unpack_from('<I', data, eocd + 16)[0]
p = cd_off
end = cd_off + cd_size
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
            print(-1, -1); sys.exit(0)  # must be STORED
        lnlen = struct.unpack_from('<H', data, lho + 26)[0]
        lelen = struct.unpack_from('<H', data, lho + 28)[0]
        doff = lho + 30 + lnlen + lelen
        print(doff, csize); sys.exit(0)
    p += 46 + nlen + elen + clen
print(-1, -1)
PY
)
if [[ "$PAYLOAD_OFF" -lt 0 || "$PAYLOAD_LEN" != "$PAYLOAD_SIZE" ]]; then
  echo "[art-patch] ERROR: apex_payload.img not STORED at expected size (off=$PAYLOAD_OFF len=$PAYLOAD_LEN want=$PAYLOAD_SIZE)." >&2
  exit 1
fi
dd if="$TMP/orig/apex_payload.img" of="$TMP/capex/original_apex" bs=1 seek="$PAYLOAD_OFF" conv=notrunc status=none
echo "[art-patch] in-place patched apex_payload.img at original_apex offset $PAYLOAD_OFF (inner META-INF preserved)."

# Re-sign original_apex with a bring-up debug key (G36, §60.7). Preserving the
# inner META-INF (v1/JAR) is NOT enough: PackageManagerService's ApexManager
# verifies the decompressed APEX with APK Signature Scheme v3, whose SHA-512
# chunk digest covers the whole file contents. The in-place payload edit breaks
# that digest ("SHA-512 digest of contents did not verify" -> system_server
# fatal -> zygote restart loop). apksigner re-signs v1+v2+v3 over the modified
# contents so the integrity check passes. apexd's own apex_pubkey/hashtree check
# is skipped via apexd.config.verifyApex=false below.
APKSIGNER=$(ls -1 /opt/android-sdk/build-tools/*/apksigner 2>/dev/null | sort -V | tail -1)
[[ -n "$APKSIGNER" ]] || { echo "[art-patch] ERROR: apksigner not found under /opt/android-sdk/build-tools" >&2; exit 1; }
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
  || { echo "[art-patch] ERROR: re-signed original_apex failed apksigner verify" >&2; exit 1; }
echo "[art-patch] re-signed original_apex (v1+v2+v3) with bring-up debug key."

# Re-zip the outer capex (inner original_apex now validly re-signed), then
# RE-SIGN the outer capex too. G48 (§67): `zip -X -r` rebuilds the archive and
# STRIPS the APK Signing Block (v2/v3) that sits between the last file data and
# the central directory, while the stale META-INF/CERT.SF still claims v2/v3
# signing -> `apksigner verify` reports "DOES NOT VERIFY ... Signature stripped?".
# PackageManagerService's ApexManager parses the capex with APK Signature Scheme
# v3; a stripped signing block makes it fatal ("Unable to parse
# /system/apex/com.google.android.art.capex") on system_server restart, even though
# the first boot parsed the (validly re-signed) decompressed apex. Re-signing the
# outer capex with the same bring-up debug key restores a consistent v1+v2+v3
# signature chain across capex -> original_apex -> decompressed apex.
( cd "$TMP/capex" && rm -f "$TMP/art.capex.new" \
  && zip -X -r "$TMP/art.capex.new" AndroidManifest.xml META-INF apex_build_info.pb apex_manifest.pb apex_pubkey original_apex >/dev/null 2>&1 )
"$APKSIGNER" sign --ks "$KS" --ks-pass pass:android --key-pass pass:android \
  --ks-key-alias androiddebugkey --v1-signing-enabled true --v2-signing-enabled true \
  --v3-signing-enabled true "$TMP/art.capex.new"
"$APKSIGNER" verify "$TMP/art.capex.new" >/dev/null 2>&1 \
  || { echo "[art-patch] ERROR: re-signed outer capex failed apksigner verify" >&2; exit 1; }
echo "[art-patch] re-signed outer capex (v1+v2+v3); signature chain capex->original_apex consistent."

debugfs -w -R "rm $CAPEX_PATH" "$TMP/system-lp.img" >/dev/null 2>&1
debugfs -w -R "write $TMP/art.capex.new $CAPEX_PATH" "$TMP/system-lp.img" >/dev/null 2>&1

# Disable apexd signature/verity verification (re-zip broke both). Idempotent.
debugfs -R "cat /system/build.prop" "$TMP/system-lp.img" 2>/dev/null > "$TMP/build.prop" || true
if ! grep -q '^apexd.config.verifyApex=false' "$TMP/build.prop"; then
  printf '\n# X-Kernel bring-up: patched ART capex breaks zip signature + payload hashtree.\napexd.config.verifyApex=false\n' >> "$TMP/build.prop"
  debugfs -w -R "rm /system/build.prop" "$TMP/system-lp.img" >/dev/null 2>&1
  debugfs -w -R "write $TMP/build.prop /system/build.prop" "$TMP/system-lp.img" >/dev/null 2>&1
fi

dd if="$TMP/system-lp.img" of="$SYSTEM_IMG" bs=512 seek="$SYS_SECTOR" conv=notrunc status=none
echo "[art-patch] ART linker.config.pb visible=true + apexd.config.verifyApex=false written."
echo "[art-patch] done."