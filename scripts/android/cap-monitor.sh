#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Watch an emulator-host serial log for sys.boot_completed=1, then capture the
# Launcher/home-screen frame via adb screencap (and a short screenrecord).
# Usage: cap-monitor.sh LOG ADB_PORT OUTDIR [MAX_WAIT_SEC]
set -uo pipefail
LOG="$1"; ADB_PORT="$2"; OUTDIR="$3"; MAX_WAIT="${4:-2400}"
ADB=/opt/android-sdk/platform-tools/adb
mkdir -p "$OUTDIR"
start=$(date +%s)
while true; do
  now=$(date +%s)
  if (( now - start > MAX_WAIT )); then echo "[cap-monitor] timeout waiting boot_completed"; exit 2; fi
  if grep -qE 'boot_completed' "$LOG" 2>/dev/null; then
    echo "[cap-monitor] boot_completed marker seen at $(date +%T)"
    "$ADB" connect "127.0.0.1:$ADB_PORT" >/dev/null 2>&1
    sleep 8
    # wait for Launcher / home activity to settle
    for i in $(seq 1 12); do
      "$ADB" -s "127.0.0.1:$ADB_PORT" shell screencap -p "$OUTDIR/launcher-$i.png" >/dev/null 2>&1 && \
        echo "[cap-monitor] captured launcher-$i.png"
      sleep 5
    done
    "$ADB" -s "127.0.0.1:$ADB_PORT" shell 'getprop sys.boot_completed; getprop init.svc.bootanim; dumpsys activity activities | grep -E "mResumedActivity|topResumedActivity" | head -3' > "$OUTDIR/boot-state.txt" 2>&1
    echo "[cap-monitor] boot-state:"; cat "$OUTDIR/boot-state.txt" 2>/dev/null
    exit 0
  fi
  sleep 20
done