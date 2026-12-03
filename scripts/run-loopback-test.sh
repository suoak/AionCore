#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Fail closed unless the subprocess has a fresh, loopback-only Linux network.
set -euo pipefail
export WORKMATE_PARENT_NETNS="$(readlink /proc/self/ns/net)"
exec unshare --user --map-root-user --net -- python3 -c '
import fcntl, os, socket, struct, sys

def interfaces():
    with open("/proc/net/dev") as f:
        return {row.split(":")[0].strip() for row in f if ":" in row}

if os.readlink("/proc/self/ns/net") == os.environ["WORKMATE_PARENT_NETNS"] or interfaces() != {"lo"}:
    raise SystemExit("Expected a fresh network namespace with only lo")
with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
    loopback = b"lo".ljust(16, b"\0")
    current = fcntl.ioctl(sock, 0x8913, struct.pack("16sH22x", loopback, 0))
    flags = struct.unpack("16sH22x", current)[1]
    fcntl.ioctl(sock, 0x8914, struct.pack("16sH22x", loopback, flags | 1))
with open("/proc/net/route") as f:
    if len(f.read().splitlines()) != 1 or interfaces() != {"lo"}:
        raise SystemExit("Unexpected non-loopback route")
with socket.socket() as sock:
    sock.bind(("127.0.0.1", 0))
os.execvp(sys.argv[1], sys.argv[1:])
' "$@"
