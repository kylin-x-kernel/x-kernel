#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
# See LICENSES for license details.
#
# Plain-QEMU interactive root-console probe for Android boot observability
# (docs/android/xkernel-boot-gap.md §94, Day1-1). Same q35/ECAM virtio-blk path
# as emulator-run.sh (fixed PCI BDFs + androidboot.boot_devices + veritymode=
# logging), but the serial is wired to stdio (-nographic -serial mon:stdio) so
# the init `console` service gives an INTERACTIVE shell on ttyS0.
#
# Why plain QEMU and not emulator-host-run.sh: the emulator host path swallows
# the guest console (no `console` service start in emulator-host-* logs), while
# the plain path provably reaches init second stage + `console:/ $` in ~6 s
# (emulator-serial-20261202-* logs). The PMS deadlock (§93) happens before any
# graphics, so gfxstream is not needed; keep emulator-host-run.sh for
# rendering/Launcher frame capture only.
#
# Prerequisite: scripts/android/patch-console-root.sh (console service runs as
# `user shell` in the stock image; the patch makes it root so strace / kill -3 /
# dumpsys can observe system_server).
#
# QEMU mux keys on stdio: Ctrl-a c switches serial<->monitor, Ctrl-a x quits.
#
# Usage:
#   emulator-console-run.sh                     # interactive root shell
#   emulator-console-run.sh --verify            # scripted acceptance probe:
#                                               #   id / ps -T / strace presence
#   emulator-console-run.sh --cmd 'strace -p 1' --cmd '...'   # scripted commands
#   Options: [--image-dir DIR] [--kernel PATH] [--timeout SEC] [--log-dir DIR]
#            [--memory MB] [--append EXTRA] [--no-kvm] [--cmd-delay SEC]
#            [--cmd-gap SEC] [--cmd-tail SEC] [--cmd-file FILE]
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
IMAGE_DIR="$REPO_ROOT/target/android-images/emulator-32/extracted"
BRINGUP="$REPO_ROOT/target/android-images/bringup"
KERNEL="$REPO_ROOT/target/xkmake/kplat-x86_64/release/kernel.bzimg"
TIMEOUT=300
LOG_DIR="$REPO_ROOT/target/android-logs"
EXTRA_APPEND=""
ACCEL=kvm
METADATA="$BRINGUP/metadata.img"
USERDATA="$BRINGUP/userdata.img"
# §62/G40: 2 GiB guests kalloc-OOM around 82-98 s into Android boot; 4 GiB gives
# the kernel byte-heap headroom through the PMS-deadlock observation window.
MEMORY_MB=4096
CMDS=()
CMD_FILE=""
CMD_DELAY=30   # seconds to wait for init second stage + console before typing
CMD_GAP=3      # seconds between scripted commands
CMD_TAIL=8     # seconds to keep capturing after the last command

while [[ $# -gt 0 ]]; do
  case "$1" in
    --image-dir) IMAGE_DIR="$2"; shift 2 ;;
    --kernel) KERNEL="$2"; shift 2 ;;
    --timeout) TIMEOUT="$2"; shift 2 ;;
    --log-dir) LOG_DIR="$2"; shift 2 ;;
    --append) EXTRA_APPEND="$2"; shift 2 ;;
    --metadata) METADATA="$2"; shift 2 ;;
    --userdata) USERDATA="$2"; shift 2 ;;
    --memory) MEMORY_MB="$2"; shift 2 ;;
    --no-kvm) ACCEL=tcg; shift ;;
    --cmd) CMDS+=("$2"); shift 2 ;;
    --cmd-file) CMD_FILE="$2"; shift 2 ;;
    --cmd-delay) CMD_DELAY="$2"; shift 2 ;;
    --cmd-gap) CMD_GAP="$2"; shift 2 ;;
    --cmd-tail) CMD_TAIL="$2"; shift 2 ;;
    --verify)
      CMDS+=('id' \
             'ps -T -o TID,NAME,STAT | head -20' \
             'ls -l /system/bin/strace /system/bin/simpleperf /system/bin/debuggerd /system/bin/dumpsys' \
             'strace -V')
      shift ;;
    -h|--help) grep '^#' "$0" | head -31; exit 0 ;;
    *) echo "unknown arg: $1" >&2; exit 2 ;;
  esac
done

mkdir -p "$LOG_DIR"
STAMP=$(date +%Y%m%d-%H%M%S)
SERIAL="$LOG_DIR/emulator-console-$STAMP.log"

find_img() { find "$IMAGE_DIR" -maxdepth 3 -name "$1" -type f | head -1; }
RAMDISK=$(find_img ramdisk.img || true)
SYSTEM=$(find_img system.img || true)
VENDOR=$(find_img vendor.img || true)

[[ -f "$KERNEL" ]] || { echo "kernel not found: $KERNEL (run make build for x86_64)" >&2; exit 1; }
[[ -n "$RAMDISK" ]] || { echo "ramdisk.img not found under $IMAGE_DIR" >&2; exit 1; }
[[ -n "$SYSTEM" ]] || { echo "system.img not found under $IMAGE_DIR" >&2; exit 1; }

# androidboot.console=ttyS0: init's `console` service opens "/dev/$ro.boot.console"
# (default /dev/console). The current X-Kernel devfs publishes /dev/ttyS0 (4:64)
# but NOT /dev/console (5:1) — a kernel-side gap (§94) — so the stock console
# service hits open("/dev/console")=ENOENT, which init swallows (ErrorIgnoreEnoent)
# and silently disables. Pointing ro.boot.console at ttyS0 makes the console
# service open the existing /dev/ttyS0 alias instead. Drop this once the kernel
# publishes /dev/console.
CMDLINE="console=ttyS0 earlyprintk=serial androidboot.hardware=ranchu androidboot.selinux=permissive androidboot.veritymode=logging androidboot.verifiedbootstate=orange androidboot.console=ttyS0 androidboot.boot_devices=vda,vdb,vdc,vdd,pci0000:00/0000:00:03.0,pci0000:00/0000:00:04.0,pci0000:00/0000:00:05.0,pci0000:00/0000:00:06.0 rdinit=/init"
CMDLINE="$CMDLINE $EXTRA_APPEND"

ARGS=(
  -machine q35 -cpu host -accel "$ACCEL"
  -m "$MEMORY_MB" -smp 4
  -kernel "$KERNEL"
  -initrd "$RAMDISK"
  -append "$CMDLINE"
  -nographic -no-reboot
  -serial mon:stdio
)
# PCI slots fixed so fstab by-name paths match: vda=system(0x3), vdb=vendor(0x4),
# vdc=userdata(0x5), metadata at 0x6 (same layout as emulator-run.sh).
ARGS+=(-drive "id=system0,if=none,format=raw,file=$SYSTEM" -device virtio-blk-pci,drive=system0,addr=0x3)
[[ -n "$VENDOR" ]] && ARGS+=(-drive "id=vendor0,if=none,format=raw,file=$VENDOR" -device virtio-blk-pci,drive=vendor0,addr=0x4)
[[ -f "$USERDATA" ]] && ARGS+=(-drive "id=userdata0,if=none,format=raw,file=$USERDATA" -device virtio-blk-pci,drive=userdata0,addr=0x5)
[[ -f "$METADATA" ]] && ARGS+=(-drive "id=metadata0,if=none,format=raw,file=$METADATA" -device virtio-blk-pci,drive=metadata0,addr=0x6)

echo "[console-run] kernel=$KERNEL mem=${MEMORY_MB}M accel=$ACCEL"
echo "[console-run] system=$SYSTEM vendor=$VENDOR userdata=$USERDATA metadata=$METADATA"
echo "[console-run] cmdline=$CMDLINE"
echo "[console-run] mux keys: Ctrl-a c = serial<->monitor, Ctrl-a x = quit"

run_qemu() {
  if [[ "$TIMEOUT" == 0 ]]; then
    qemu-system-x86_64 "${ARGS[@]}"
  else
    timeout "$TIMEOUT" qemu-system-x86_64 "${ARGS[@]}"
  fi
}

if [[ ${#CMDS[@]} == 0 && -z "$CMD_FILE" ]]; then
  # Interactive: stdio is the guest serial; type at the `console:/ $` prompt.
  echo "[console-run] interactive mode; serial log via 'Ctrl-a c' + monitor log not kept — use --cmd/--verify for logged probes."
  run_qemu
  exit $?
fi

# Scripted mode: feed commands into the serial after boot, capture everything.
echo "[console-run] scripted mode: delay=${CMD_DELAY}s gap=${CMD_GAP}s tail=${CMD_TAIL}s log=$SERIAL"
feed_cmds() {
  sleep "$CMD_DELAY"
  if [[ -n "$CMD_FILE" ]]; then
    while IFS= read -r line || [[ -n "$line" ]]; do
      printf '%s\n' "$line"; sleep "$CMD_GAP"
    done < "$CMD_FILE"
  fi
  local c
  for c in ${CMDS[@]+"${CMDS[@]}"}; do
    printf '%s\n' "$c"; sleep "$CMD_GAP"
  done
  sleep "$CMD_TAIL"
  printf '\001x'   # Ctrl-a x: ask the QEMU mux to quit cleanly
  sleep 10
}
set +e
feed_cmds | run_qemu 2>&1 | tee "$SERIAL"
rc=${PIPESTATUS[1]}
set -e
echo "[console-run] qemu exit=$rc (124=timeout)"
echo "--- console evidence ---"
grep -anE "starting service 'console'|uid=0|strace|TID" "$SERIAL" | head -20 || true
echo "[console-run] full serial: $SERIAL"