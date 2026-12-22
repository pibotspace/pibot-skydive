#!/usr/bin/env bash
# Runs a shell script (file argument) in the Linux VM as root, fetched over the host-only
# share (scripts/vm/share.sh). Extra arguments are passed to the script.
# Env: SKYDIVE_LINUX_VM (default "Ubuntu 26.04 ARM64").
set -euo pipefail
vm="${SKYDIVE_LINUX_VM:-Ubuntu 26.04 ARM64}"
dir="${SKYDIVE_SHARE_DIR:?run under scripts/vm/share.sh}"
url="${SKYDIVE_SHARE_URL:?run under scripts/vm/share.sh}"
script="$1"; shift
name="_run_$$_$RANDOM.sh"
cp "$script" "$dir/$name"
set +e
# prlctl exec joins its arguments and runs them through the guest's shell: pass one string.
prlctl exec "$vm" "curl -sf $url/$name -o /tmp/$name && bash /tmp/$name $url $*; rc=\$?; rm -f /tmp/$name; exit \$rc"
rc=$?
rm -f "$dir/$name"
exit $rc
