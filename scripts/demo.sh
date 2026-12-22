#!/usr/bin/env bash
# 交互演示（macOS）：编译 skydive-napi，然后运行 scripts/demo.mjs。在要授权的终端里直接运行。
set -euo pipefail
cd "$(dirname "$0")/.."
cargo build -q -p skydive-napi
cp target/debug/libskydive_napi.dylib target/debug/skydive.node
node scripts/demo.mjs "$PWD/target/debug/skydive.node"
