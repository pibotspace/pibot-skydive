#!/usr/bin/env bash
# 构建 skydive-napi 并在 Node 中加载，运行 JS 冒烟测试（不会真实注入键鼠事件）。
set -euo pipefail
cd "$(dirname "$0")/.."

cargo build -p skydive-napi
case "$(uname -s)" in
  Darwin) LIB=target/debug/libskydive_napi.dylib ;;
  Linux) LIB=target/debug/libskydive_napi.so ;;
  *) LIB=target/debug/skydive_napi.dll ;;
esac
OUT=target/debug/skydive.node
cp "$LIB" "$OUT"
node scripts/napi-smoke.mjs "$PWD/$OUT"
node scripts/capture-smoke.mjs "$PWD/$OUT"

# 同一套检查再跑一遍 skydive 程序：它的行为要与模块一致
cargo build -p skydive-cli
SKYDIVE_PROGRAM="$PWD/target/debug/skydive" node scripts/napi-smoke.mjs "$PWD/scripts/program.cjs"
