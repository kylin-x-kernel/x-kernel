#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
# See LICENSES for license details.
#
# Inject a ROOT oneshot boot-observability service (xkdiag) into the system image
# so the PMS boot deadlock (docs/android/xkernel-boot-gap.md §93/§95) can be
# observed with standard tools WITHOUT an interactive tty (the serial console
# input path is a separate kernel gap, §95). xkdiag runs as `user root` with
# `stdio_to_kmsg`: everything it prints lands on /dev/kmsg -> serial.
#
# What xkdiag does (once, DELAY seconds after `on boot`, by which time the PMS
# deadlock is stable — it is NOT timing-sensitive):
#   * ps -T -o TID,NAME,STAT            (locate the PowerManagerService handler)
#   * cat /proc/<pmtid>/{wchan,stack,syscall,status}   (guarded; procfs may lack some)
#   * timeout 8 strace -f -p <pmtid> -tt -T            (last blocking syscall/fd)
#   * kill -3 <system_server pid>  -> ART SIGQUIT thread dump (monitor owner chain
#     "waiting to lock <0x..> held by tid=N"), pulled from logcat + /data/anr
#   * timeout 8 dumpsys power / dumpsys activity services  (timeout so a deadlock
#     on mLock cannot hang the probe)
#
# ALSO decouples surfaceflinger from zygote (removes `onrestart restart zygote`
# from /system/etc/init/surfaceflinger.rc). Why: in the plain-QEMU no-gfxstream
# path surfaceflinger aborts (§46/G25) and its onrestart kills zygote/system_server
# in a loop, so system_server NEVER reaches the PMS deadlock. Removing that single
# onrestart lets system_server survive to the deadlock while surfaceflinger keeps
# crash-looping harmlessly. Skip with --no-decouple (e.g. for the emulator-host
# path where gfxstream keeps surfaceflinger alive).
#
# Mechanism: same GPT-super -> LP-metadata -> system-extent debugfs path as
# patch-console-root.sh / patch-art-apex.sh. veritymode=logging + verifiedbootstate
# =orange tolerate the AVB hash mismatch. Idempotent; --revert removes xkdiag and
# restores the surfaceflinger onrestart; one-shot backup <system.img>.bak-xkdiag.
#
# Usage: patch-xkdiag.sh [--system-img PATH] [--delay SEC] [--no-decouple]
#                        [--revert] [--dry-run]
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
SYSTEM_IMG="$REPO_ROOT/target/android-images/emulator-32/extracted/x86_64/system.img"
DELAY=25
DECOUPLE=1
REVERT=0
DRY_RUN=0
while [[ $# -gt 0 ]]; do
  case "$1" in
    --system-img) SYSTEM_IMG="$2"; shift 2 ;;
    --delay) DELAY="$2"; shift 2 ;;
    --no-decouple) DECOUPLE=0; shift ;;
    --revert) REVERT=1; shift ;;
    --dry-run) DRY_RUN=1; shift ;;
    -h|--help) grep '^#' "$0" | head -40; exit 0 ;;
    *) echo "unknown arg: $1" >&2; exit 2 ;;
  esac
done

[[ -f "$SYSTEM_IMG" ]] || { echo "system.img not found: $SYSTEM_IMG" >&2; exit 1; }
for t in dd debugfs python3; do
  command -v "$t" >/dev/null 2>&1 || { echo "missing tool: $t" >&2; exit 1; }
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

echo "[xkdiag] system.img=$SYSTEM_IMG sector=$SYS_SECTOR sectors=$SYS_SECTORS delay=${DELAY}s decouple=$DECOUPLE revert=$REVERT"
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
dd if="$SYSTEM_IMG" of="$TMP/system-lp.img" bs=512 skip="$SYS_SECTOR" count="$SYS_SECTORS" status=none

RC_PATH=/system/etc/init/hw/init.rc
SF_PATH=/system/etc/init/surfaceflinger.rc
debugfs -R "cat $RC_PATH" "$TMP/system-lp.img" 2>/dev/null > "$TMP/init.rc"
[[ -s "$TMP/init.rc" ]] || { echo "[xkdiag] ERROR: $RC_PATH not found" >&2; exit 1; }
debugfs -R "cat $SF_PATH" "$TMP/system-lp.img" 2>/dev/null > "$TMP/surfaceflinger.rc" || true

# The observation script run by the xkdiag service (root, stdio_to_kmsg).
cat > "$TMP/xkdiag.sh" <<'XKSH'
#!/system/bin/sh
# xkdiag — root boot observability for the PMS deadlock (§93/§95). Output goes to
# /dev/kmsg (stdio_to_kmsg) -> serial. No interactive tty required.
DELAY=__XKDIAG_DELAY__
echo "XKDIAG: begin; base sleep ${DELAY}s then poll for system_server (boot is racy, G43)"
sleep "$DELAY"
# The G43 ART bring-up race makes zygote->system_server fork timing vary (and
# sometimes stall). Poll for system_server instead of betting on a fixed delay;
# once it is up, settle so the PMS deadlock (stable, non-timing-sensitive) forms.
# pidof can miss the zygote-forked system_server (comm rename); use ps grep too.
find_ss() {
  p=$(pidof system_server 2>/dev/null)
  if [ -z "$p" ]; then
    p=$(ps -A -o PID,NAME 2>/dev/null | grep -w system_server | head -1 | awk '{print $1}')
  fi
  echo "$p"
}
SSPID=$(find_ss)
n=0
while [ -z "$SSPID" ] && [ "$n" -lt 150 ]; do
  sleep 5; n=$((n+1))
  SSPID=$(find_ss)
done
if [ -n "$SSPID" ]; then
  echo "XKDIAG: system_server pid=$SSPID up; settling 8s for the PMS deadlock"
  sleep 8
else
  echo "XKDIAG: system_server never appeared after ~$((DELAY + n*5))s (zygote stalled/aborted?)"
fi

echo "XKDIAG: ==== ps -T -o TID,NAME,STAT ===="
ps -T -o TID,NAME,STAT 2>&1 | head -160

SSPID=$(pidof system_server 2>/dev/null)
echo "XKDIAG: system_server pid=[$SSPID]"
PMTID=$(ps -T -o TID,NAME 2>/dev/null | grep -i PowerManager | head -1 | awk '{print $1}')
echo "XKDIAG: PowerManager handler tid=[$PMTID]"
echo "XKDIAG: ---- power/system threads ----"
ps -T -o TID,NAME,STAT 2>/dev/null | grep -iE 'PowerManager|system_server|SystemServer|Binder'

if [ -n "$PMTID" ]; then
  for f in wchan stack syscall status; do
    if [ -e "/proc/$PMTID/$f" ]; then
      echo "XKDIAG: ---- /proc/$PMTID/$f ----"
      cat "/proc/$PMTID/$f" 2>&1 | head -40
    else
      echo "XKDIAG: /proc/$PMTID/$f absent"
    fi
  done
  echo "XKDIAG: ---- strace -f -p $PMTID -tt -T (8s) ----"
  timeout 8 strace -f -p "$PMTID" -tt -T 2>&1 | head -80
  echo "XKDIAG: ---- strace section end ----"
else
  echo "XKDIAG: no PowerManager thread found (system_server not up?)"
fi

if [ -n "$SSPID" ]; then
  echo "XKDIAG: ---- kill -3 $SSPID (ART SIGQUIT thread dump) ----"
  kill -3 "$SSPID" 2>&1
  sleep 3
  echo "XKDIAG: ---- logcat ART/monitor dump ----"
  logcat -d -s art:* System.err:* 2>&1 | tail -160
  for t in /data/anr/traces.txt /data/anr/anr_*.txt; do
    if [ -e "$t" ]; then
      echo "XKDIAG: ---- $t (tail) ----"
      tail -160 "$t" 2>&1
    fi
  done
else
  echo "XKDIAG: no system_server pid; skipping ART dump"
fi

echo "XKDIAG: ---- dumpsys power (8s timeout) ----"
timeout 8 dumpsys power 2>&1 | head -60
echo "XKDIAG: ---- dumpsys activity services (8s timeout) ----"
timeout 8 dumpsys activity services 2>&1 | head -40

# Scheduler wake/switch history (xkernel.schedtrace=1): the holder's
# wake->run->re-block loop distinguishes kernel wake loss from userspace idle-hold.
echo "XKDIAG: ---- sched trace ring (/proc/tracing/trace) ----"
if [ -e /proc/tracing/trace ]; then
  if [ -n "$PMTID" ]; then
    echo "XKDIAG: ---- sched events for holder tid=$PMTID ----"
    cat /proc/tracing/trace 2>&1 | grep -E "sched_wakeup|sched_switch" | grep -E "tid=$PMTID|=$PMTID| $PMTID " | tail -60
  fi
  echo "XKDIAG: ---- sched events tail ----"
  cat /proc/tracing/trace 2>&1 | grep -E 'sched_wakeup|sched_switch' | tail -60
else
  echo "XKDIAG: /proc/tracing/trace absent (schedtrace off or procfs trace_nodes missing)"
fi

# Crash diagnostics: if system_server never came up, zygote (app_process64)
# usually aborted first — the reason lives in the logcat crash buffer and the
# debuggerd tombstone, not on the kernel console. Capture both.
echo "XKDIAG: ---- logcat crash buffer (zygote/ART abort reason) ----"
logcat -d -b crash 2>&1 | tail -120
echo "XKDIAG: ---- logcat art/AndroidRuntime (main) ----"
logcat -d -s art:* AndroidRuntime:* 2>&1 | tail -80
echo "XKDIAG: ---- logcat full tail (zygote/system_server story) ----"
logcat -d 2>&1 | tail -200
echo "XKDIAG: ---- latest tombstones ----"
for t in $(ls -t /data/tombstones/tombstone_* 2>/dev/null | head -2); do
  echo "XKDIAG: ---- $t (head) ----"
  head -80 "$t" 2>&1
done
echo "XKDIAG: ==== end ===="
XKSH
sed -i "s/__XKDIAG_DELAY__/$DELAY/" "$TMP/xkdiag.sh"
chmod 0755 "$TMP/xkdiag.sh"

# --- edit init.rc: add/remove the xkdiag service + trigger -------------------
set +e
python3 - "$TMP/init.rc" "$REVERT" <<'PY'
import sys, re
path, revert = sys.argv[1], sys.argv[2] == '1'
txt = open(path, encoding='utf-8').read()
SVC = ('service xkdiag /system/bin/sh /system/bin/xkdiag.sh\n'
       '    class core\n'
       '    oneshot\n'
       '    disabled\n'
       '    user root\n'
       '    group root\n'
       '    seclabel u:r:shell:s0\n'
       '    stdio_to_kmsg\n')
TRIG = 'on boot\n    start xkdiag\n'
has_svc = 'service xkdiag ' in txt
has_trig = re.search(r'^on boot\n    start xkdiag\n', txt, re.M) is not None
if revert:
    if not has_svc and not has_trig:
        sys.exit(3)
    txt = re.sub(r'service xkdiag /system/bin/sh /system/bin/xkdiag\.sh\n(?:    .*\n)+', '', txt)
    txt = txt.replace('on boot\n    start xkdiag\n', '')
else:
    if has_svc and has_trig:
        sys.exit(3)
    if not has_svc:
        txt = txt.replace('service console /system/bin/sh', SVC + '\nservice console /system/bin/sh', 1)
    if not has_trig:
        # append a dedicated `on boot` trigger block at end (init merges same-trigger blocks)
        txt = txt.rstrip('\n') + '\n\n' + TRIG
open(path, 'w', encoding='utf-8').write(txt)
sys.exit(0)
PY
rc=$?
set -e
if [[ $rc == 3 ]]; then
  echo "[xkdiag] init.rc already in requested state (revert=$REVERT)."
elif [[ $rc != 0 ]]; then
  exit "$rc"
fi

# --- edit surfaceflinger.rc: remove/restore `onrestart restart zygote` -------
SF_CHANGED=0
if [[ "$DECOUPLE" == 1 && -s "$TMP/surfaceflinger.rc" ]]; then
  if [[ "$REVERT" == 1 ]]; then
    if ! grep -q 'onrestart restart zygote' "$TMP/surfaceflinger.rc"; then
      # restore it right after the service's class line
      python3 - "$TMP/surfaceflinger.rc" <<'PY'
import sys
p=sys.argv[1]; lines=open(p).read().split('\n')
for i,l in enumerate(lines):
    if l.startswith('service surfaceflinger '):
        lines.insert(i+1, '    onrestart restart zygote'); break
open(p,'w').write('\n'.join(lines))
PY
      SF_CHANGED=1
    fi
  else
    if grep -q 'onrestart restart zygote' "$TMP/surfaceflinger.rc"; then
      grep -v 'onrestart restart zygote' "$TMP/surfaceflinger.rc" > "$TMP/sf.new"
      mv "$TMP/sf.new" "$TMP/surfaceflinger.rc"
      SF_CHANGED=1
    fi
  fi
fi

if [[ "$DRY_RUN" == 1 ]]; then
  echo "[xkdiag] dry-run: would inject xkdiag service + on boot trigger (delay=${DELAY}s), decouple sf=$SF_CHANGED."
  exit 0
fi

BACKUP="$SYSTEM_IMG.bak-xkdiag"
if [[ ! -f "$BACKUP" ]]; then
  cp "$SYSTEM_IMG" "$BACKUP"
  echo "[xkdiag] backup: $BACKUP"
fi

LP_SIZE=$(stat -c %s "$TMP/system-lp.img")
debugfs -w -R "rm $RC_PATH" "$TMP/system-lp.img" >/dev/null 2>&1
debugfs -w -R "write $TMP/init.rc $RC_PATH" "$TMP/system-lp.img" >/dev/null 2>&1
if [[ "$REVERT" == 1 ]]; then
  debugfs -w -R "rm /system/bin/xkdiag.sh" "$TMP/system-lp.img" >/dev/null 2>&1 || true
else
  debugfs -w -R "rm /system/bin/xkdiag.sh" "$TMP/system-lp.img" >/dev/null 2>&1 || true
  debugfs -w -R "write $TMP/xkdiag.sh /system/bin/xkdiag.sh" "$TMP/system-lp.img" >/dev/null 2>&1
fi
if [[ "$SF_CHANGED" == 1 ]]; then
  debugfs -w -R "rm $SF_PATH" "$TMP/system-lp.img" >/dev/null 2>&1
  debugfs -w -R "write $TMP/surfaceflinger.rc $SF_PATH" "$TMP/system-lp.img" >/dev/null 2>&1
fi
NEW_LP_SIZE=$(stat -c %s "$TMP/system-lp.img")
if [[ "$LP_SIZE" != "$NEW_LP_SIZE" ]]; then
  echo "[xkdiag] ERROR: system LP image size changed ($LP_SIZE -> $NEW_LP_SIZE); refusing write-back." >&2
  exit 1
fi
debugfs -R "cat $RC_PATH" "$TMP/system-lp.img" 2>/dev/null > "$TMP/init.rc.check"
cmp -s "$TMP/init.rc" "$TMP/init.rc.check" \
  || { echo "[xkdiag] ERROR: init.rc read-back differs" >&2; exit 1; }

dd if="$TMP/system-lp.img" of="$SYSTEM_IMG" bs=512 seek="$SYS_SECTOR" conv=notrunc status=none
echo "[xkdiag] done (revert=$REVERT, delay=${DELAY}s, sf-decouple=$SF_CHANGED)."