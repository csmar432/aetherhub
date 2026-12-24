#!/usr/bin/env bash
# 构建内嵌 Web 管理控制台的 aetherhubd 单文件二进制。
#
# 用法:
#   scripts/build-server.sh                 # 编译当前机器架构的 release 二进制 -> dist/server/aetherhubd
#   scripts/build-server.sh --docker-linux  # 使用 Docker 编译 Linux (debian/ubuntu glibc) 发行版二进制
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

mkdir -p dist/server

if [ "${1:-}" = "--docker-linux" ]; then
  IMAGE_TAG="aetherhubd-build:local"
  echo "== [1/2] 使用 Docker 多阶段构建 Linux 版 aetherhubd（含 Web 管理控制台）"
  docker build -f deploy/Dockerfile.server -t "$IMAGE_TAG" .
  echo "== [2/2] 导出 Linux 二进制到 dist/server/"
  CID="$(docker create "$IMAGE_TAG")"
  trap 'docker rm -f "$CID" >/dev/null 2>&1 || true' EXIT
  ARCH="$(docker inspect --format '{{.Architecture}}' "$IMAGE_TAG")"
  OUT="dist/server/aetherhubd-linux-${ARCH}"
  docker cp "$CID:/usr/local/bin/aetherhubd" "$OUT"
  chmod +x "$OUT"
  (cd dist/server && shasum -a 256 "$(basename "$OUT")" | tee SHA256SUMS)
  echo "== 完成: $OUT"
  exit 0
fi

echo "== [1/2] 构建前端 Web 管理控制台静态资源 (apps/desktop/dist-web)"
(cd apps/desktop && npm run build:web)

echo "== [2/2] 编译 aetherhubd 单文件服务端二进制"
cargo build --release -p aetherhub-server --bin aetherhubd
cp target/release/aetherhubd dist/server/aetherhubd
(cd dist/server && shasum -a 256 aetherhubd | tee SHA256SUMS)
echo "== 完成: dist/server/aetherhubd"
