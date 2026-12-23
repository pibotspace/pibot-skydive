#!/usr/bin/env bash
# Runs a shell script (file argument) in the Linux VM as root, fetched over the host-only
# share (scripts/vm/share.sh). Extra arguments are passed to the script.
# Env: SKYDIVE_LINUX_VM (default "Ubuntu 26.04 ARM64"), SKYDIVE_THROWAWAY_VM (handed to the script).
set -euo pipefail
vm="${SKYDIVE_LINUX_VM:-Ubuntu 26.04 ARM64}"
dir="${SKYDIVE_SHARE_DIR:?run under scripts/vm/share.sh}"
url="${SKYDIVE_SHARE_URL:?run under scripts/vm/share.sh}"
script="$1"; shift
throwaway="${SKYDIVE_THROWAWAY_VM:-}"
[[ "$throwaway" =~ ^[A-Za-z0-9._-]*$ ]] || { echo "SKYDIVE_THROWAWAY_VM is no host name" >&2; exit 2; }
name="_run_$$_$RANDOM.sh"
cp "$script" "$dir/$name"
set +e
# prlctl exec joins its arguments and runs them through the guest's shell: pass one string.
prlctl exec "$vm" "curl -sf $url/$name -o /tmp/$name && SKYDIVE_THROWAWAY_VM=$throwaway bash /tmp/$name $url $*; rc=\$?; rm -f /tmp/$name; exit \$rc"
rc=$?
rm -f "$dir/$name"
exit $rc
