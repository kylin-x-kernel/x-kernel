#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
# See LICENSES for license details.
#
# Patch /system/etc/init/hw/init.rc so the serial console service runs as ROOT
# (docs/android/xkernel-boot-gap.md §94, Day1-1 observability).
#
# Why: the PMS boot deadlock (§93: PowerManagerService handler holds mLock while
# idle in nativePollOnce; main thread parks in CompletableFuture.get) needs
# standard observability tools — strace, kill -3 ART thread dumps, dumpsys —
# run from the serial console. The stock console service runs as `user shell`,
# which cannot ptrace system_server or signal other UIDs. Under
# androidboot.selinux=permissive the existing `seclabel u:r:shell:s0` does not
# confine DAC, so switching the service to `user root` + `group root ...` is
# sufficient for a root shell on ttyS0.
#
# Edit (inside the `service console /system/bin/sh` block only):
#   user shell                 -> user root
#   group shell log readproc   -> group root shell log readproc
# Everything else (console/disabled/seclabel/setenv, `on init &&
# property:ro.debuggable=1 start console`) is untouched; ro.debuggable=1 is
# already set in the image.
#
# Mechanism: same as patch-art-apex.sh / patch-nterp-binary.sh — locate the
# system logical-partition extent via GPT "super" + LP metadata, dd it out,
# debugfs rm+write init.rc inside the ext4, dd it back at the same sector.
# The system LP is AVB-verity protected; probes run androidboot.veritymode=logging
# + verifiedbootstate=orange, which tolerates the hash mismatch.
#
# A one-shot whole-image backup is kept at <system.img>.bak-console (created on
# the first patch, never overwritten). --revert performs the reverse text edit
# in place (it does NOT restore the backup, so later patches survive).
#
# Usage: patch-console-root.sh [--system-img PATH] [--revert] [--dry-run]
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
SYSTEM_IMG="$REPO_ROOT/target/android-images/emulator-32/extracted/x86_64/system.img"
REVERT=0
DRY_RUN=0
while [[ $# -gt 0 ]]; do
  case "$1" in
    --system-img) SYSTEM_IMG="$2"; shift 2 ;;
    --revert) REVERT=1; shift ;;
    --dry-run) DRY_RUN=1; shift ;;
    -h|--help) grep '^#' "$0" | head -33; exit 0 ;;
    *) echo "unknown arg: $1" >&2; exit 2 ;;
  esac
done

[[ -f "$SYSTEM_IMG" ]] || { echo "system.img not found: $SYSTEM_IMG" >&2; exit 1; }
for t in dd debugfs python3; do
  command -v "$t" >/dev/null 2>&1 || { echo "missing tool: $t" >&2; exit 1; }
done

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

echo "[console-root] system.img=$SYSTEM_IMG sector=$SYS_SECTOR sectors=$SYS_SECTORS"
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
dd if="$SYSTEM_IMG" of="$TMP/system-lp.img" bs=512 skip="$SYS_SECTOR" count="$SYS_SECTORS" status=none

RC_PATH=/system/etc/init/hw/init.rc
debugfs -R "cat $RC_PATH" "$TMP/system-lp.img" 2>/dev/null > "$TMP/init.rc"
[[ -s "$TMP/init.rc" ]] || { echo "[console-root] ERROR: $RC_PATH not found in system LP" >&2; exit 1; }

# Edit only the `service console /system/bin/sh` block. Exit codes:
#   0 = edited, 3 = already in requested state (no-op), 1 = layout unexpected.
set +e
python3 - "$TMP/init.rc" "$REVERT" <<'PY'
import sys
path, revert = sys.argv[1], sys.argv[2] == '1'
lines = open(path, 'r', encoding='utf-8').read().split('\n')
start = None
for i, l in enumerate(lines):
    if l.strip() == 'service console /system/bin/sh':
        start = i; break
if start is None:
    print('[console-root] ERROR: service console block not found', file=sys.stderr)
    sys.exit(1)
end = start + 1
while end < len(lines) and (lines[end].startswith((' ', '\t')) or lines[end] == ''):
    if lines[end] == '':
        break
    end += 1
block = lines[start:end]
want_user = '    user shell' if revert else '    user root'
want_group = '    group shell log readproc' if revert else '    group root shell log readproc'
old_user = '    user root' if revert else '    user shell'
old_group = '    group root shell log readproc' if revert else '    group shell log readproc'
changed = False
for j in range(start, end):
    if lines[j] == old_user:
        lines[j] = want_user; changed = True
    elif lines[j] == old_group:
        lines[j] = want_group; changed = True
    elif lines[j] in (want_user, want_group):
        pass  # already in requested state
    elif lines[j].lstrip().startswith(('user ', 'group ')):
        print(f'[console-root] ERROR: unexpected console option: {lines[j]!r}', file=sys.stderr)
        sys.exit(1)
if not any(l == want_user for l in lines[start:end]):
    print('[console-root] ERROR: user line missing after edit', file=sys.stderr)
    sys.exit(1)
if not changed:
    sys.exit(3)
open(path, 'w', encoding='utf-8').write('\n'.join(lines))
sys.exit(0)
PY
rc=$?
set -e
if [[ $rc == 3 ]]; then
  echo "[console-root] init.rc console service already in requested state (revert=$REVERT); nothing to do."
  exit 0
elif [[ $rc != 0 ]]; then
  exit "$rc"
fi

if [[ "$DRY_RUN" == 1 ]]; then
  echo "[console-root] dry-run: would set console service to:"
  grep -A7 '^service console ' "$TMP/init.rc" | sed 's/^/    /'
  exit 0
fi

# One-shot whole-image backup for emergencies (never overwritten).
BACKUP="$SYSTEM_IMG.bak-console"
if [[ ! -f "$BACKUP" ]]; then
  cp "$SYSTEM_IMG" "$BACKUP"
  echo "[console-root] backup: $BACKUP"
fi

LP_SIZE=$(stat -c %s "$TMP/system-lp.img")
debugfs -w -R "rm $RC_PATH" "$TMP/system-lp.img" >/dev/null 2>&1
debugfs -w -R "write $TMP/init.rc $RC_PATH" "$TMP/system-lp.img" >/dev/null 2>&1
NEW_LP_SIZE=$(stat -c %s "$TMP/system-lp.img")
if [[ "$LP_SIZE" != "$NEW_LP_SIZE" ]]; then
  echo "[console-root] ERROR: system LP image size changed ($LP_SIZE -> $NEW_LP_SIZE); refusing to write back." >&2
  exit 1
fi
# Verify the round-trip before touching the real image.
debugfs -R "cat $RC_PATH" "$TMP/system-lp.img" 2>/dev/null > "$TMP/init.rc.check"
cmp -s "$TMP/init.rc" "$TMP/init.rc.check" \
  || { echo "[console-root] ERROR: init.rc read-back differs after debugfs write" >&2; exit 1; }

dd if="$TMP/system-lp.img" of="$SYSTEM_IMG" bs=512 seek="$SYS_SECTOR" conv=notrunc status=none
echo "[console-root] console service now: $( [[ "$REVERT" == 1 ]] && echo 'user shell (stock)' || echo 'user root / group root shell log readproc' )."
echo "[console-root] done (revert=$REVERT)."