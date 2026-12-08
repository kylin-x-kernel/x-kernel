#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
# See LICENSES for license details.
#
# One low-load boot_completed/Launcher capture probe (G43 §89). Runs the
# emulator-host with the best-known settle combo + ART-event-reducing boot
# props, and a cap-monitor that screenshots the Launcher once
# sys.boot_completed=1 appears. Single isolated probe (unique AVD/port) so no
# competing qemu inflates host load (the Nterp race is load-sensitive).
#
# Usage: run-cap-probe.sh [AVD_NAME] [PORT] [TIMEOUT] [SETTLE_US] [EXIT_US] [NCORE]
set -uo pipefail
REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
AVD="${1:-xkcap}"
PORT="${2:-5650}"
TIMEOUT="${3:-2400}"
SETTLE="${4:-200}"
EXITSETTLE="${5:-100}"
NCORE="${6:-4}"
LOG_DIR="$REPO_ROOT/target/android-logs"
OUTDIR="$LOG_DIR/cap-$AVD"
mkdir -p "$OUTDIR"

# ART-event-reducing boot props. PROFILE selects the set:
#   minimal (default): disable JIT + single-thread dex2oat (fewer compiler forks
#     / GC churn) without changing dexopt level (verify-none raised interpretation
#     overhead and worsened the race in round 1).
#   full: also lighter dexopt (verify-none) — experimental.
#   none: no props (pure settle-combo capture).
PROFILE="${PROFILE:-minimal}"
PROPS=()
case "$PROFILE" in
  minimal)
    PROPS=(dalvik.vm.usejit=false dalvik.vm.dex2oat-threads=1 dalvik.vm.image-dex2oat-threads=1) ;;
  full)
    PROPS=(
      dalvik.vm.usejit=false dalvik.vm.dex2oat-threads=1 dalvik.vm.image-dex2oat-threads=1
      pm.dexopt.first-boot=verify-none pm.dexopt.boot=verify-none pm.dexopt.install=verify-none
      pm.dexopt.bg-dexopt=verify-none pm.dexopt.ab-ota=verify-none pm.dexopt.inactive=verify-none
      pm.dexopt.share=verify-none
    ) ;;
  none) PROPS=() ;;
esac
PROP_ARGS=()
for p in ${PROPS[@]+"${PROPS[@]}"}; do PROP_ARGS+=(--prop "$p"); done

echo "[cap-probe] avd=$AVD port=$PORT timeout=$TIMEOUT settle=$SETTLE exit=$EXITSETTLE ncore=$NCORE"
# Launch emulator in background; capture its serial log path from stdout.
RUNLOG="$OUTDIR/run.log"
bash "$REPO_ROOT/scripts/android/emulator-host-run.sh" \
  --avd-name "$AVD" --port "$PORT" --timeout "$TIMEOUT" --ncore "$NCORE" \
  --memory 12288 \
  --extra-opt "xkernel.g43wokenyield=1" \
  --extra-opt "xkernel.g43settle_us=$SETTLE" \
  --extra-opt "xkernel.g43exitsettle_us=$EXITSETTLE" \
  "${PROP_ARGS[@]}" >"$RUNLOG" 2>&1 &
RUN_PID=$!
# Wait for the serial log path to be announced.
LOG=""
for _ in $(seq 1 60); do
  LOG=$(grep -oE 'log=[^ ]+emulator-host-[0-9-]+\.log' "$RUNLOG" 2>/dev/null | head -1 | cut -d= -f2)
  [[ -n "$LOG" && -f "$LOG" ]] && break
  sleep 1
done
if [[ -z "$LOG" ]]; then echo "[cap-probe] no serial log found"; cat "$RUNLOG"; exit 1; fi
echo "[cap-probe] serial=$LOG"
# Monitor for boot_completed and capture Launcher frames.
bash "$REPO_ROOT/scripts/android/cap-monitor.sh" "$LOG" "$PORT" "$OUTDIR" "$TIMEOUT" &
CAP_PID=$!
wait "$RUN_PID"
echo "[cap-probe] emulator done"
sleep 3
kill "$CAP_PID" 2>/dev/null
echo "--- markers ---"
echo "boot_completed=$(grep -c boot_completed "$LOG" 2>/dev/null)"
echo "segv=$(grep -c 'segfault' "$LOG" 2>/dev/null)"
echo "exit9=$(grep -c 'exit with code: 9' "$LOG" 2>/dev/null)"
echo "watchdog=$(grep -c 'WATCHDOG KILLING' "$LOG" 2>/dev/null)"
echo "bootanim=$(grep -c 'Enter boot animation' "$LOG" 2>/dev/null)"
grep -oE 'OnBootPhase_[0-9]+' "$LOG" 2>/dev/null | sort -u | tail -3
echo "[cap-probe] frames: $(ls "$OUTDIR"/*.png 2>/dev/null | wc -l)"
echo "[cap-probe] outdir=$OUTDIR"