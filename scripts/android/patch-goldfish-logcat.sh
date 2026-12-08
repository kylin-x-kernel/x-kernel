#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
# See LICENSES for license details.
#
# Redirect the emulator `goldfish-logcat` service from /dev/hvc1 to /dev/kmsg.
#
# The ranchu vendor init.ranchu.rc defines:
#   service goldfish-logcat /system/bin/logcat -f /dev/hvc1 ${ro.boot.logcat}
# /dev/hvc1 is the ranchu virtio-console port (absent in X-Kernel bring-up), and
# logcat also cannot read back from logd here, so it exits 1 immediately.
# logcat maps updatable APEX libraries, so init treats it as an "updatable"
# process; its repeated crash trips `sys.init.updatable_crashing=1`, which runs
# flags_health_check UPDATABLE_CRASHING and restarts zygote in a loop — blocking
# system_server (docs/android/xkernel-boot-gap.md G32). goldfish-logcat is only
# host-side logging (non-essential for boot), so mark it `disabled` + `oneshot`:
# it never auto-starts and its exit is excluded from the updatable crash count.
# The vendor logical partition is not AVB-verity protected (fstab vendor line has
# no avb= flag) and the probe runs veritymode=logging.
#
# Layout: same super vendor LP as patch-vendor-fstab.sh (emulator-32 google_apis
# x86_64 android-32 r03): super @ GPT sector 4096, vendor extent target_data
# 5195776 sectors => vendor LP absolute sector 5199872.
#
# Usage: patch-goldfish-logcat.sh [--system-img PATH] [--dry-run]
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

# Locate the vendor logical partition (same parser as patch-vendor-fstab.sh).
read -r VENDOR_SECTOR VENDOR_SECTORS < <(python3 - "$SYSTEM_IMG" <<'PY'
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
        print(5199872, 316824); sys.exit(0)
    base = super_start*512
    geo = rd(f, base+4096, 52)
    if u32(geo, 0) != 0x616c4467:
        print(5199872, 316824); sys.exit(0)
    hdr = rd(f, base+12288, 128)
    if u32(hdr, 0) != 0x414c5030:
        print(5199872, 316824); sys.exit(0)
    header_size = u32(hdr, 8); tables_size = u32(hdr, 44)
    def desc(i):
        return (u32(hdr, 80+i*12), u32(hdr, 84+i*12), u32(hdr, 88+i*12))
    p_off, p_num, p_size = desc(0)
    e_off, e_num, e_size = desc(1)
    tables = rd(f, base+12288+header_size, tables_size)
    vendor_ext = None
    for i in range(p_num):
        p = tables[p_off+i*p_size : p_off+(i+1)*p_size]
        name = p[:36].split(b'\0')[0].decode('utf-8', 'replace')
        if name == 'vendor':
            if u32(p, 44) >= 1:
                vendor_ext = u32(p, 40)
            break
    if vendor_ext is None:
        print(5199872, 316824); sys.exit(0)
    e = tables[e_off+vendor_ext*e_size : e_off+(vendor_ext+1)*e_size]
    if u32(e, 8) != 0:
        print(5199872, 316824); sys.exit(0)
    print(super_start + u64(e, 12), u64(e, 0))
PY
)

echo "[patch-logcat] system.img=$SYSTEM_IMG"
echo "[patch-logcat] vendor LP sector=$VENDOR_SECTOR sectors=$VENDOR_SECTORS"

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
dd if="$SYSTEM_IMG" of="$TMP/vendor-lp.img" bs=512 skip="$VENDOR_SECTOR" count="$VENDOR_SECTORS" status=none

RC=/etc/init/hw/init.ranchu.rc
CUR=$(debugfs -R "cat $RC" "$TMP/vendor-lp.img" 2>/dev/null || true)
if [[ -z "$CUR" ]]; then
  echo "[patch-logcat] ERROR: $RC not found in vendor LP" >&2
  exit 1
fi

if grep -q 'service goldfish-logcat ' <<<"$CUR" && grep -A6 'service goldfish-logcat ' <<<"$CUR" | grep -q '^\s*disabled'; then
  echo "[patch-logcat] goldfish-logcat already disabled; nothing to do."
  exit 0
fi
if ! grep -q 'service goldfish-logcat ' <<<"$CUR"; then
  echo "[patch-logcat] goldfish-logcat service absent; nothing to do."
  exit 0
fi

if [[ "$DRY_RUN" == 1 ]]; then
  echo "[patch-logcat] dry-run: would mark goldfish-logcat disabled+oneshot (and -f /dev/kmsg)."
  exit 0
fi

# Rewrite only the goldfish-logcat service block: redirect hvc1->kmsg and insert
# `disabled` + `oneshot` so it never auto-starts and is excluded from the
# updatable crash count. Leave every other service untouched.
printf '%s\n' "$CUR" > "$TMP/rc.cur"
python3 - "$TMP/rc.cur" "$TMP/rc.new" <<'PY'
import sys
lines = open(sys.argv[1]).read().splitlines()
out = []
in_logcat = False
for line in lines:
    if line.startswith('service goldfish-logcat '):
        in_logcat = True
        line = line.replace('-f /dev/hvc1', '-f /dev/kmsg')
        out.append(line)
        out.append('    disabled')
        out.append('    oneshot')
        continue
    if in_logcat:
        # A new service block or a non-indented line ends the goldfish block.
        if line.startswith('service ') or (line and not line[0].isspace()):
            in_logcat = False
        elif line.strip() in ('disabled', 'oneshot'):
            continue  # de-dup if already present
    out.append(line)
open(sys.argv[2], 'w').write('\n'.join(out) + '\n')
PY

debugfs -w -R "rm $RC" "$TMP/vendor-lp.img" >/dev/null 2>&1
debugfs -w -R "write $TMP/rc.new $RC" "$TMP/vendor-lp.img" >/dev/null 2>&1
dd if="$TMP/vendor-lp.img" of="$SYSTEM_IMG" bs=512 seek="$VENDOR_SECTOR" conv=notrunc status=none
echo "[patch-logcat] goldfish-logcat now:"
debugfs -R "cat $RC" "$TMP/vendor-lp.img" 2>/dev/null | grep -A1 'service goldfish-logcat'
echo "[patch-logcat] done."