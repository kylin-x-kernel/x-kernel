#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Capture an Android emulator framebuffer frame via the emulator console.

Connects to the emulator console (telnet-style), authenticates with the
console auth token, runs `screenrecord` for a short interval, and pulls the
resulting webm. Used to verify Launcher/home-screen rendering once
sys.boot_completed=1 is reached. Usage: capture-frame.py PORT OUTDIR [SECS]
"""
import os
import socket
import sys
import time


def read_until(sock, marker, timeout=10.0):
    sock.settimeout(timeout)
    buf = b""
    while marker not in buf:
        try:
            chunk = sock.recv(4096)
        except socket.timeout:
            break
        if not chunk:
            break
        buf += chunk
    return buf


def main():
    port = int(sys.argv[1])
    outdir = sys.argv[2]
    secs = float(sys.argv[3]) if len(sys.argv) > 3 else 3.0
    token_path = os.path.expanduser("~/.emulator_console_auth_token")
    token = open(token_path).read().strip()
    os.makedirs(outdir, exist_ok=True)
    s = socket.create_connection(("127.0.0.1", port), timeout=10)
    read_until(s, b"OK", 5)
    s.sendall(f"auth {token}\n".encode())
    read_until(s, b"OK", 5)
    remote = "/data/local/tmp/xkframe.webm"
    s.sendall(f"screenrecord start {remote}\n".encode())
    read_until(s, b"OK", 5)
    time.sleep(secs)
    s.sendall(b"screenrecord stop\n")
    read_until(s, b"OK", 8)
    # Pull via console `pull` is not available; use adb if present else note.
    s.sendall(b"quit\n")
    s.close()
    print(f"recorded {remote} on emulator port {port}; pull with adb pull {remote} {outdir}/")


if __name__ == "__main__":
    main()