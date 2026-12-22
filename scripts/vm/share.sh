#!/usr/bin/env bash
# Serves a folder to the Parallels VMs on the host-only network (never on other interfaces)
# while a command runs: scripts/vm/share.sh <dir> <command...>
set -euo pipefail
dir="$1"; shift
host="${SKYDIVE_HOST_IP:-10.211.55.2}"
port="${SKYDIVE_SHARE_PORT:-8765}"
python3 -I -m http.server "$port" --bind "$host" --directory "$dir" >/dev/null 2>&1 &
server=$!
trap 'kill $server 2>/dev/null || true' EXIT
for _ in $(seq 1 50); do curl -sf "http://$host:$port/" >/dev/null && break; sleep 0.1; done
SKYDIVE_SHARE_DIR="$dir" SKYDIVE_SHARE_URL="http://$host:$port" "$@"
