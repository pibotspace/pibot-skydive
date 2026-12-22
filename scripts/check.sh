#!/usr/bin/env bash
# 本地完整检查：格式、零告警构建、clippy、测试、依赖约束、napi 冒烟
set -euo pipefail
cd "$(dirname "$0")/.."

step() { printf '\n==> %s\n' "$*"; }

step "cargo fmt --check"
cargo fmt --all -- --check

step "cargo build（不允许任何 warning，含 manifest 告警）"
BUILD_LOG=$(cargo build --workspace --all-targets 2>&1) || { echo "$BUILD_LOG"; exit 1; }
echo "$BUILD_LOG"
if grep -q '^warning' <<<"$BUILD_LOG"; then
  echo "构建产生 warning（见上），本仓库要求零告警" >&2
  exit 1
fi

step "cargo clippy (-D warnings)"
cargo clippy --workspace --all-targets -- -D warnings

step "cargo test"
cargo test --workspace

step "禁用依赖检查"
BANNED='^(axum|tower|tower-http|enigo|scrap|cocoa|core-graphics|core-foundation|core-video|tokio|cpal|x11rb|atspi|image) '
if cargo tree --workspace --prefix none -e normal,build | sort -u | grep -E "$BANNED"; then
  echo "发现禁用依赖（见上）" >&2
  exit 1
fi

step "skydive-core 不得依赖 napi"
if cargo tree -p skydive-core --prefix none -e normal | grep -E '^napi'; then
  echo "skydive-core 依赖了 napi" >&2
  exit 1
fi

step "napi 冒烟测试（Node 加载 .node，不注入键鼠事件）"
if command -v node >/dev/null 2>&1; then
  bash scripts/napi-smoke.sh
else
  echo "未找到 node，跳过"
fi

printf '\n全部检查通过\n'
