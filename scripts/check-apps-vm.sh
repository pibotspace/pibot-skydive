#!/usr/bin/env bash
# Real-app matrix (scripts/app-matrix.mjs) in a Parallels VM, from the Mac:
#   scripts/check-apps-vm.sh windows [targets...]   default targets: edge notepad
#   scripts/check-apps-vm.sh linux   [targets...]   default targets: firefox texteditor
# Builds only the release module for the VM, then runs the matrix in the logged-in desktop
# session. Needs the VM running and logged in; start and stop it yourself, one VM at a time.
# It takes over the VM's desktop: SKYDIVE_THROWAWAY_VM must be the VM's own host name, or it refuses.
# Keep hands off the VM's window while it runs: real input trips the guard (by design).
# Env: SKYDIVE_WIN_TARGET (default aarch64-pc-windows-msvc), SKYDIVE_LINUX_TARGET (default
# aarch64-unknown-linux-gnu), SKYDIVE_WIN_VM, SKYDIVE_LINUX_VM.
set -euo pipefail
cd "$(dirname "$0")/.."
os="${1:?windows or linux}"; shift
: "${SKYDIVE_THROWAWAY_VM:?set it to the host name of the VM, which must be a throwaway test machine}"
step() { printf '\n==> %s\n' "$*"; }

case "$os" in
windows)
  target="${SKYDIVE_WIN_TARGET:-aarch64-pc-windows-msvc}"
  export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target/xwin}"
  share="$PWD/target/vm-share/windows-apps"
  rm -rf "$share"; mkdir -p "$share"
  step "release module ($target)"
  cargo xwin build --release --target "$target" -p skydive-napi
  cp "$CARGO_TARGET_DIR/$target/release/skydive_napi.dll" "$share/skydive.node"
  arch=arm64; [[ "$target" == x86_64* ]] && arch=x64
  node_zip="$PWD/target/vm-share/node-win-$arch.zip"
  [[ -f "$node_zip" ]] || { echo "missing $node_zip: run scripts/check-windows.sh once" >&2; exit 1; }
  cp "$node_zip" "$share/node-win.zip"
  printf %s "$arch" > "$share/node-arch.txt"
  cp scripts/app-matrix.mjs "$share/"
  printf '%s' "${*:-edge notepad}" > "$share/matrix-targets.txt"
  step "matrix in the VM: ${*:-edge notepad}"
  scripts/vm/share.sh "$share" scripts/vm/winps.sh scripts/vm/windows-matrix.ps1
  ;;
linux)
  target="${SKYDIVE_LINUX_TARGET:-aarch64-unknown-linux-gnu}"
  export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target/zig}"
  share="$PWD/target/vm-share/linux"
  [[ -f "$share/node-linux.tar.xz" ]] || { echo "missing $share/node-linux.tar.xz: run scripts/check-linux.sh first" >&2; exit 1; }
  # The module of the code as it is now, as for Windows (it used to be the last check's).
  step "release module ($target)"
  cargo zigbuild --release --target "$target.2.31" -p skydive-napi
  cp "$CARGO_TARGET_DIR/$target/release/libskydive_napi.so" "$share/skydive.node"
  cp scripts/app-matrix.mjs "$share/"
  printf '%s' "${*:-firefox texteditor}" > "$share/matrix-targets.txt"
  step "matrix in the VM: ${*:-firefox texteditor}"
  scripts/vm/share.sh "$share" scripts/vm/linuxsh.sh scripts/vm/linux-matrix.sh
  ;;
*) echo "unknown platform $os" >&2; exit 2 ;;
esac
