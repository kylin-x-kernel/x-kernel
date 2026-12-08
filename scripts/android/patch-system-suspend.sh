#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
# See LICENSES for license details.
#
# Disable the `system_suspend` HAL service (android.system.suspend@1.0) for
# X-Kernel bring-up.
#
# PowerManagerService obtains ISystemSuspend/default and pings it during
# StartPowerManager. The system_suspend binder thread parks after its early
# acquireWakeLock/setAutosuspendEnable traffic and never services the later
# ping, so system_server's main thread blocks in BINDER_WRITE_READ until the
# Watchdog fires (WAITED_HALF) and boot stalls before boot_completed
# (docs/android/xkernel-boot-gap.md G34). Autosuspend is not required to reach
# the home screen, so mark the service `disabled` + `oneshot`: it never
# auto-starts, ISystemSuspend is absent, and PowerManagerService proceeds
# without it.
#
# The service rc lives in the system logical partition
# (/system/etc/init/android.system.suspend@1.0-service.rc). The system LP is
# AVB-verity protected, but the probe runs veritymode=logging +
# verifiedbootstate=orange, which tolerates the hash mismatch (same posture as
# patch-art-apex.sh).
#
# Chain: system.img GPT "super" -> LP metadata "system" extent -> system LP ext4
# (emulator-32 google_apis x86_64 android-32 r03: super @ GPT sector 4096,
# system extent target_data 2048 => system LP absolute sector 6144).
#
# Usage: patch-system-suspend.sh [--system-img PATH] [--dry-run]
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
SYSTEM_IMG="$REPO_ROOT/target/android-images/emulator-32/extracted/x86_64/system.img"
DRY_RUN=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --system-img) SYSTEM_IMG="$2"; shift 2 ;;
    --dry-run) DRY_RUN=1; shift ;;
    -h|--help) grep '^#' "$0" | head -32; exit 0 ;;
    *) echo "unknown arg: $1" >&2; exit 2 ;;
  esac
done

for t in dd debugfs python3; do
  command -v "$t" >/dev/null || { echo "missing tool: $t" >&2; exit 1; }
done
[[ -f "$SYSTEM_IMG" ]] || { echo "system.img not found: $SYSTEM_IMG" >&2; exit 1; }

# Locate the system logical partition (same parser as patch-art-apex.sh).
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
        print(6144, 1717984); sys.exit(0)
    base = super_start*512
    geo = rd(f, base+4096, 52)
    hdr = rd(f, base+12288, 128)
    if u32(geo, 0) != 0x616c4467 or u32(hdr, 0) != 0x414c5030:
        print(6144, 1717984); sys.exit(0)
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
        print(6144, 1717984); sys.exit(0)
    e = tables[e_off+sys_ext*e_size : e_off+(sys_ext+1)*e_size]
    if u32(e, 8) != 0:
        print(6144, 1717984); sys.exit(0)
    print(super_start + u64(e, 12), u64(e, 0))
PY
)

echo "[patch-suspend] system.img=$SYSTEM_IMG"
echo "[patch-suspend] system LP sector=$SYS_SECTOR sectors=$SYS_SECTORS"

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
dd if="$SYSTEM_IMG" of="$TMP/system-lp.img" bs=512 skip="$SYS_SECTOR" count="$SYS_SECTORS" status=none

RC=/system/etc/init/android.system.suspend@1.0-service.rc
CUR=$(debugfs -R "cat $RC" "$TMP/system-lp.img" 2>/dev/null || true)
if [[ -z "$CUR" ]]; then
  echo "[patch-suspend] ERROR: $RC not found in system LP" >&2
  exit 1
fi

if grep -q 'service system_suspend ' <<<"$CUR" && grep -A6 'service system_suspend ' <<<"$CUR" | grep -q '^\s*disabled'; then
  echo "[patch-suspend] system_suspend already disabled; nothing to do."
  exit 0
fi
if ! grep -q 'service system_suspend ' <<<"$CUR"; then
  echo "[patch-suspend] system_suspend service absent; nothing to do."
  exit 0
fi

if [[ "$DRY_RUN" == 1 ]]; then
  echo "[patch-suspend] dry-run: would mark system_suspend disabled+oneshot."
  exit 0
fi

printf '%s\n' "$CUR" > "$TMP/rc.cur"
python3 - "$TMP/rc.cur" "$TMP/rc.new" <<'PY'
import sys
lines = open(sys.argv[1]).read().splitlines()
out = []
in_svc = False
for line in lines:
    if line.startswith('service system_suspend '):
        in_svc = True
        out.append(line)
        out.append('    disabled')
        out.append('    oneshot')
        continue
    if in_svc:
        if line.startswith('service ') or (line and not line[0].isspace()):
            in_svc = False
        elif line.strip() in ('disabled', 'oneshot'):
            continue
    out.append(line)
open(sys.argv[2], 'w').write('\n'.join(out) + '\n')
PY

debugfs -w -R "rm $RC" "$TMP/system-lp.img" >/dev/null 2>&1
debugfs -w -R "write $TMP/rc.new $RC" "$TMP/system-lp.img" >/dev/null 2>&1
dd if="$TMP/system-lp.img" of="$SYSTEM_IMG" bs=512 seek="$SYS_SECTOR" conv=notrunc status=none
echo "[patch-suspend] system_suspend now:"
debugfs -R "cat $RC" "$TMP/system-lp.img" 2>/dev/null | grep -A2 'service system_suspend'
echo "[patch-suspend] done."