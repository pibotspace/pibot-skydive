#!/usr/bin/env bash
# Linux (X11) check from the Mac: cross-compiles with cargo-zigbuild (clippy, test binaries,
# release module) and runs everything in the Parallels Linux VM on a private Xvfb display.
# Needs: cargo-zigbuild, zig, the VM running with xvfb, openbox, x11-utils installed.
# Start/stop the VM yourself; keep at most one test VM running at a time.
# The tests run as root there: SKYDIVE_THROWAWAY_VM must be the VM's own host name, or they refuse.
# Env: SKYDIVE_LINUX_TARGET (default aarch64-unknown-linux-gnu), SKYDIVE_LINUX_VM.
set -euo pipefail
cd "$(dirname "$0")/.."
: "${SKYDIVE_THROWAWAY_VM:?set it to the host name of the VM, which must be a throwaway test machine}"
target="${SKYDIVE_LINUX_TARGET:-aarch64-unknown-linux-gnu}"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target/zig}"
share="$PWD/target/vm-share/linux"
step() { printf '\n==> %s\n' "$*"; }

step "clippy ($target)"
cargo clippy --target "$target" --workspace --all-targets -- -D warnings

step "test binaries"
rm -rf "$share/bin"; mkdir -p "$share/bin"
# glibc 2.31 keeps the binaries loadable on older distributions too.
cargo zigbuild --target "$target.2.31" -p skydive-core --tests --message-format=json 2>/dev/null |
  python3 -I -c '
import json, os, re, shutil, sys
out = sys.argv[1]
for line in sys.stdin:
    m = json.loads(line)
    exe = m.get("executable") if m.get("reason") == "compiler-artifact" else None
    if exe:
        shutil.copy(exe, os.path.join(out, re.sub(r"-[0-9a-f]{16}$", "", os.path.basename(exe))))
' "$share/bin"
ls "$share/bin"

step "release module"
cargo zigbuild --release --target "$target.2.31" -p skydive-napi
cp "$CARGO_TARGET_DIR/$target/release/libskydive_napi.so" "$share/skydive.node"
cp scripts/napi-smoke.mjs scripts/window-capture-smoke.mjs scripts/vm/gtk-focus.py "$share/"
# SKYDIVE_BENCH=1 also runs scripts/bench.mjs against the smoke's GTK text window.
rm -f "$share/bench.mjs"; [[ -n "${SKYDIVE_BENCH:-}" ]] && cp scripts/bench.mjs "$share/"
arch=arm64; [[ "$target" == x86_64* ]] && arch=x64
node_tar="$PWD/target/vm-share/node-linux-$arch.tar.xz"
if [[ ! -f "$node_tar" ]]; then
  v=$(curl -sf https://nodejs.org/dist/index.json | python3 -I -c "import json,sys; print(next(x['version'] for x in json.load(sys.stdin) if x['lts']))")
  curl -sfLo "$node_tar" "https://nodejs.org/dist/$v/node-$v-linux-$arch.tar.xz"
fi
cp "$node_tar" "$share/node-linux.tar.xz"

step "run in the VM"
scripts/vm/share.sh "$share" scripts/vm/linuxsh.sh scripts/vm/linux-tests.sh "$@"
