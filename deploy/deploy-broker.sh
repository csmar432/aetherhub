#!/usr/bin/env bash
# ==============================================================================
# 把新的 aetherhub-broker 部署到一台已经按 setup-ec2.sh 准备好的服务器（带健康检查与自动回滚）。
#
# 用法:
#   deploy/deploy-broker.sh [-m systemd|docker] [-i ~/.ssh/key.pem] [-p 22] [-b 二进制路径] [-d nexus.roviix.com] user@host
#
# -m systemd（默认）  broker 以 systemd 服务跑在 /opt/nexus（deploy/setup-ec2.sh 准备的机器）
# -m docker           broker 以 docker 容器跑，前面是另一个 Caddy 容器（生产环境就是这样）
#                     可用环境变量覆盖: NEXUS_CONTAINER / NEXUS_NETWORK / NEXUS_PUBLISH_HTTP / NEXUS_IMAGE
#
# 对外只需要 443：配对、密文中继和出借隧道（GET /v2/mesh/tunnel 协议升级）都走 Caddy 的 HTTPS。
# 二进制默认取 dist/broker/aetherhub-broker-<服务器架构>-unknown-linux-musl（由 scripts/build-broker.sh 生成）。
# 流程: 探测架构 → 上传并校验 → 备份旧版 → 安装 → 健康检查（含经反向代理的隧道升级）→ 失败则自动回滚。
# ==============================================================================
set -euo pipefail

KEY=""; PORT=22; BIN=""; DOMAIN="nexus.roviix.com"; TARGET=""; MODE="systemd"
usage() { sed -n '2,15p' "$0" | sed 's/^# \{0,1\}//'; exit "${1:-0}"; }
die() { echo "错误: $*" >&2; exit 1; }

while [ $# -gt 0 ]; do
  case "$1" in
    -m) MODE="$2"; shift 2 ;;
    -i) KEY="$2"; shift 2 ;;
    -p) PORT="$2"; shift 2 ;;
    -b) BIN="$2"; shift 2 ;;
    -d) DOMAIN="$2"; shift 2 ;;
    -h|--help) usage 0 ;;
    -*) die "未知参数 $1" ;;
    *) TARGET="$1"; shift ;;
  esac
done
[ -n "$TARGET" ] || usage 1
case "$MODE" in systemd|docker) ;; *) die "-m 只能是 systemd 或 docker" ;; esac

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SSH_OPTS=(-o BatchMode=yes -o ConnectTimeout=15 -o StrictHostKeyChecking=accept-new -p "$PORT")
SCP_OPTS=(-o BatchMode=yes -o ConnectTimeout=15 -o StrictHostKeyChecking=accept-new -P "$PORT")
if [ -n "$KEY" ]; then SSH_OPTS+=(-i "$KEY"); SCP_OPTS+=(-i "$KEY"); fi
remote() { ssh "${SSH_OPTS[@]}" "$TARGET" "$@"; }

echo "== 1/5 探测服务器"
ARCH="$(remote uname -m)"
case "$ARCH" in
  x86_64) RUST_TARGET=x86_64-unknown-linux-musl ;;
  aarch64|arm64) RUST_TARGET=aarch64-unknown-linux-musl ;;
  *) die "不支持的服务器架构: $ARCH" ;;
esac
echo "   架构 $ARCH → $RUST_TARGET"
[ -n "$BIN" ] || BIN="$REPO_ROOT/dist/broker/aetherhub-broker-$RUST_TARGET"
[ -f "$BIN" ] || die "找不到二进制 ${BIN}（先运行 scripts/build-broker.sh）"
SUM="$(shasum -a 256 "$BIN" | cut -d' ' -f1)"
echo "   二进制 $BIN"
echo "   sha256 $SUM"

echo "== 2/5 上传（模式: ${MODE}）"
STAGE=/tmp/nexus-deploy
remote "rm -rf $STAGE && mkdir -m 700 $STAGE"
if [ "$MODE" = docker ]; then
  scp "${SCP_OPTS[@]}" "$BIN" "$TARGET:$STAGE/aetherhub-broker"
  scp "${SCP_OPTS[@]}" "$REPO_ROOT/deploy/Dockerfile" "$REPO_ROOT/deploy/remote-docker-install.sh" "$TARGET:$STAGE/"
  UPLOADED="$STAGE/aetherhub-broker"
else
  scp "${SCP_OPTS[@]}" "$BIN" "$TARGET:$STAGE/aetherhub-broker.new"
  scp "${SCP_OPTS[@]}" "$REPO_ROOT/deploy/aetherhub-broker.service" "$REPO_ROOT/deploy/broker.env.example" \
    "$REPO_ROOT/deploy/remote-install.sh" "$TARGET:$STAGE/"
  UPLOADED="$STAGE/aetherhub-broker.new"
fi
echo "   校验上传完整性"
REMOTE_SUM="$(remote "sha256sum $UPLOADED | cut -d' ' -f1")"
[ "$REMOTE_SUM" = "$SUM" ] || die "上传后校验和不一致（${REMOTE_SUM}）"

echo "== 3/5 安装并切换（失败自动回滚）"
if [ "$MODE" = docker ]; then
  FWD=""
  for v in NEXUS_CONTAINER NEXUS_NETWORK NEXUS_PUBLISH_HTTP NEXUS_IMAGE; do
    val="${!v:-}"
    if [ -n "$val" ]; then FWD="$FWD $v='$val'"; fi
  done
  remote "sudo DOMAIN='$DOMAIN' NEXUS_STAGE_DIR='$STAGE'$FWD bash '$STAGE/remote-docker-install.sh'"
else
  remote "sudo DOMAIN='$DOMAIN' NEXUS_STAGE_DIR='$STAGE' bash '$STAGE/remote-install.sh'"
fi

echo "== 4/5 从外部验证"
if command -v curl >/dev/null 2>&1; then
  curl -fsS "https://$DOMAIN/v2/mesh/health" && echo
  # 出借隧道是靠 HTTPS 上的协议升级建立的：从你这台机器看，升级请求也应当拿到 101。
  U="$(curl -s -o /dev/null -D - -m 5 --http1.1 -H 'Connection: Upgrade' -H 'Upgrade: nexus-tunnel/2' \
        "https://$DOMAIN/v2/mesh/tunnel" 2>/dev/null | head -n 1 | tr -d '\r' || true)"
  echo "   隧道升级: ${U:-<无响应>}"
  case "$U" in *" 101"*) ;; *) echo "   !! 没拿到 101：先排查本机网络 / 代理；服务器侧已经验证过" ;; esac
fi

if [ "$MODE" = docker ]; then
  echo "== 5/5 完成。旧容器停着保留为 <容器名>-prev，确认无误后再删"
else
  echo "== 5/5 完成。回滚材料留在服务器上: /opt/nexus/aetherhub-broker.prev"
fi
