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
# 其他语言用的桥接程序：一问一答，标准输入关闭后自行退出。
ANSWER=$(printf '{"id":1,"method":"state"}\n' | node examples/bridge.mjs "$OUT")
[ "$ANSWER" = '{"id":1,"result":"armed"}' ] || { echo "桥接程序回答不对：$ANSWER" >&2; exit 1; }
echo "bridge smoke test passed"
