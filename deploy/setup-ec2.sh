#!/usr/bin/env bash
# ==============================================================================
# Nexus Mesh Broker · 新服务器一次性准备脚本（AWS EC2 / 任意 Ubuntu 服务器）
# 适用系统: Ubuntu 22.04 / 24.04 LTS (x86_64 / arm64)
#
# 做的事：装 Caddy（自动 HTTPS）→ 写 systemd 单元与环境文件 →
#         （如果给了二进制）放入并启动，最后做健康检查，再从 HTTPS 入口验证出借隧道的协议升级。
#
# 对外只需要 22 / 80 / 443：配对、密文中继和出借隧道（GET /v2/mesh/tunnel 协议升级成长连接）
# 都走 Caddy 的 443，Broker 自己不对公网监听任何端口，也不需要证书。
#
# 用法:  sudo bash deploy/setup-ec2.sh <域名> [aetherhub-broker 二进制路径]
# 已经装好、只想升级 broker：用 deploy/deploy-broker.sh（带自动回滚）。
# ==============================================================================
set -euo pipefail
DOMAIN="${1:-nexus.roviix.com}"
BIN_SRC="${2:-}"
APP_DIR="/opt/nexus"
ENV_DIR="/etc/nexus"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
if [ "$EUID" -ne 0 ]; then
  echo "请使用 root 权限运行: sudo bash $0 ${DOMAIN}" >&2
  exit 1
fi
echo "== 域名: ${DOMAIN}"
echo "== 1/5 安装依赖与 Caddy（自动申请并续期 Let's Encrypt 证书）"
apt-get update -y
apt-get install -y debian-keyring debian-archive-keyring apt-transport-https curl gnupg
if ! command -v caddy >/dev/null 2>&1; then
  curl -1sLf 'https://dl.cloudsmith.io/public/caddy/stable/gpg.key' | gpg --dearmor -o /usr/share/keyrings/caddy-stable-archive-keyring.gpg
  curl -1sLf 'https://dl.cloudsmith.io/public/caddy/stable/debian.deb.txt' | tee /etc/apt/sources.list.d/caddy-stable.list
  apt-get update -y
  apt-get install -y caddy
fi
echo "== 2/5 写 Caddyfile（HTTPS 反代到本机 8790）"
mkdir -p "${APP_DIR}" "${ENV_DIR}" /var/log/caddy
chown caddy:caddy /var/log/caddy 2>/dev/null || true
cat > /etc/caddy/Caddyfile <<CADDY
${DOMAIN} {
    # 中继是 SSE 流式响应，必须立刻转发；响应体是不可压缩的密文，所以不开 encode。
    # 出借隧道（GET /v2/mesh/tunnel）是协议升级，Caddy 的 reverse_proxy 会原样转发，不用额外配置。
    reverse_proxy 127.0.0.1:8790 {
        flush_interval -1
        header_up X-Forwarded-For {remote_host}
        header_up X-Forwarded-Proto {scheme}
    }
    log {
        output file /var/log/caddy/nexus.log
        format json
    }
}
CADDY
systemctl enable caddy >/dev/null 2>&1 || true
systemctl restart caddy
echo "== 3/5 写 systemd 单元与环境文件"
install -m 0644 "${SCRIPT_DIR}/aetherhub-broker.service" /etc/systemd/system/aetherhub-broker.service
if [ ! -f "${ENV_DIR}/broker.env" ]; then
  install -m 0600 "${SCRIPT_DIR}/broker.env.example" "${ENV_DIR}/broker.env"
  echo "   已生成 ${ENV_DIR}/broker.env"
else
  echo "   ${ENV_DIR}/broker.env 已存在，保持不变"
fi
systemctl daemon-reload
echo "== 4/5 放入并启动 aetherhub-broker"
if [ -n "${BIN_SRC}" ]; then
  install -m 0755 "${BIN_SRC}" "${APP_DIR}/aetherhub-broker"
fi
if [ -x "${APP_DIR}/aetherhub-broker" ]; then
  systemctl enable aetherhub-broker >/dev/null 2>&1 || true
  systemctl restart aetherhub-broker
else
  echo "   ${APP_DIR}/aetherhub-broker 还不存在。把二进制放进去后执行:"
  echo "     sudo systemctl enable --now aetherhub-broker"
fi
echo "== 5/5 健康检查"
if [ -x "${APP_DIR}/aetherhub-broker" ]; then
  OK=0
  for i in $(seq 1 15); do
    H="$(curl -fsS "http://127.0.0.1:8790/v2/mesh/health" 2>/dev/null || true)"
    if echo "$H" | grep -q '"tunnel_upgrade":true'; then OK=1; break; fi
    sleep 1
  done
  if [ "${OK}" != 1 ]; then
    echo "!! 健康检查没通过，最近的日志:" >&2
    journalctl -u aetherhub-broker -n 30 --no-pager >&2 || true
    exit 1
  fi
  echo "   OK：HTTP 正常，出借隧道的升级入口可用"
  # 经 Caddy 的 HTTPS：第一次访问会触发证书签发（需要 DNS 已指向本机，且 80 / 443 已放行），最多等 90 秒。
  HTTPS_OK=0
  for i in $(seq 1 45); do
    C="$(curl -fsS -m 5 "https://${DOMAIN}/v2/mesh/health" 2>/dev/null || true)"
    if echo "$C" | grep -q '"tunnel_upgrade":true'; then HTTPS_OK=1; break; fi
    sleep 2
  done
  if [ "${HTTPS_OK}" = 1 ]; then
    U="$(curl -s -o /dev/null -D - -m 5 --http1.1 -H 'Connection: Upgrade' -H 'Upgrade: nexus-tunnel/2' \
          "https://${DOMAIN}/v2/mesh/tunnel" 2>/dev/null | head -n 1 | tr -d '\r' || true)"
    echo "   HTTPS 正常；隧道升级: ${U:-<无响应>}"
  else
    echo "!! 90 秒内 https://${DOMAIN}/ 还没有通。请确认 ${DOMAIN} 的 A 记录指向本机、80 / 443 端口已放行，" >&2
    echo "   然后看 caddy 的日志: journalctl -u caddy -n 30 --no-pager" >&2
  fi
fi
cat <<DONE
完成。请确认 AWS 安全组放行:
  - TCP 22   管理
  - TCP 80   Caddy 证书验证
  - TCP 443  HTTPS（配对、密文中继、出借隧道）
  （8790 只给本机 Caddy 用，不要对公网开放；不需要别的端口，也不需要 UDP）
验证（在你自己的电脑上）:
  curl -fsS https://${DOMAIN}/v2/mesh/health
  curl -s -o /dev/null -D - -m 3 --http1.1 -H 'Connection: Upgrade' -H 'Upgrade: nexus-tunnel/2' https://${DOMAIN}/v2/mesh/tunnel | head -n 1
  # 第二条应当是: HTTP/1.1 101 Switching Protocols
DONE
