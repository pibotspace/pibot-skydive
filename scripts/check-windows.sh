#!/usr/bin/env bash
# Windows check from the Mac: cross-compiles with cargo-xwin (clippy, test binaries, release
# module) and runs everything inside the Parallels Windows VM's desktop session.
# The tests take over that desktop for a few minutes: keep hands off.
# Needs: cargo-xwin, the VM running and logged in. Start/stop the VM yourself; keep at most one
# test VM running at a time.
# Env: SKYDIVE_WIN_TARGET (default aarch64-pc-windows-msvc), SKYDIVE_WIN_VM.
set -euo pipefail
cd "$(dirname "$0")/.."
target="${SKYDIVE_WIN_TARGET:-aarch64-pc-windows-msvc}"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target/xwin}"
share="$PWD/target/vm-share/windows"
step() { printf '\n==> %s\n' "$*"; }

step "clippy ($target)"
cargo xwin clippy --target "$target" --workspace --all-targets -- -D warnings

step "test binaries"
rm -rf "$share"; mkdir -p "$share/bin"
cargo xwin test --target "$target" -p skydive-core --no-run --message-format=json 2>/dev/null |
  python3 -I -c '
import json, os, re, shutil, sys
out = sys.argv[1]
for line in sys.stdin:
    m = json.loads(line)
    exe = m.get("executable") if m.get("reason") == "compiler-artifact" else None
    if exe:
        name = re.sub(r"-[0-9a-f]{16}\.exe$", ".exe", os.path.basename(exe))
        shutil.copy(exe, os.path.join(out, name))
' "$share/bin"
ls "$share/bin"

step "release module"
cargo xwin build --release --target "$target" -p skydive-napi
cp "$CARGO_TARGET_DIR/$target/release/skydive_napi.dll" "$share/skydive.node"
cp scripts/napi-smoke.mjs scripts/window-capture-smoke.mjs "$share/"
# SKYDIVE_BENCH=1 also runs scripts/bench.mjs against the smoke's text window.
rm -f "$share/bench.mjs"; [[ -n "${SKYDIVE_BENCH:-}" ]] && cp scripts/bench.mjs "$share/"
arch=arm64; [[ "$target" == x86_64* ]] && arch=x64
node_zip="$PWD/target/vm-share/node-win-$arch.zip"
if [[ ! -f "$node_zip" ]]; then
  v=$(curl -sf https://nodejs.org/dist/index.json | python3 -I -c "import json,sys; print(next(x['version'] for x in json.load(sys.stdin) if x['lts'] and 'win-$arch-zip' in x['files']))")
  curl -sfLo "$node_zip" "https://nodejs.org/dist/$v/node-$v-win-$arch.zip"
fi
cp "$node_zip" "$share/node-win.zip"
# The VM keeps one unpacked Node per architecture (an arm64 Node cannot load an x64 module).
printf %s "$arch" > "$share/node-arch.txt"

step "run in the VM"
scripts/vm/share.sh "$share" scripts/vm/winps.sh scripts/vm/windows-tests.ps1
