#!/usr/bin/env bash
# 交叉编译 Linux 版 aetherhub-broker（静态链接 musl，丢到任何 Linux 服务器上都能跑），
# 产物放在 dist/broker/，并生成 SHA256SUMS。
#
# 依赖: zig、cargo-zigbuild、rustup 里的 *-unknown-linux-musl target。
#   brew install zig && cargo install cargo-zigbuild
#   rustup target add aarch64-unknown-linux-musl x86_64-unknown-linux-musl
#
# 用法: scripts/build-broker.sh [target...]   （默认两个架构都编）
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

TARGETS=("$@")
if [ ${#TARGETS[@]} -eq 0 ]; then
  TARGETS=(aarch64-unknown-linux-musl x86_64-unknown-linux-musl)
fi

command -v cargo-zigbuild >/dev/null 2>&1 || { echo "缺少 cargo-zigbuild（cargo install cargo-zigbuild）" >&2; exit 1; }
command -v zig >/dev/null 2>&1 || { echo "缺少 zig（brew install zig）" >&2; exit 1; }

mkdir -p dist/broker
for t in "${TARGETS[@]}"; do
  echo "== 编译 $t"
  cargo zigbuild --release -p aetherhub-mesh --bin aetherhub-broker --target "$t"
  cp "target/$t/release/aetherhub-broker" "dist/broker/aetherhub-broker-$t"
  # 中间产物很大，编完一个就清掉，免得磁盘吃紧时两个架构互相挤。
  if [ "${KEEP_TARGET:-0}" != "1" ]; then rm -rf "target/$t"; fi
done
(cd dist/broker && shasum -a 256 aetherhub-broker-* | tee SHA256SUMS)
