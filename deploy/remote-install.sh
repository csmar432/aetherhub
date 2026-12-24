#!/usr/bin/env bash
# ==============================================================================
# 服务器一侧的安装步骤：由 deploy/deploy-broker.sh 上传后以 root 执行，也可单独运行。
# 备份现状 → 安装新二进制 / 单元 / 环境文件 → 重启 → 健康检查 → 失败自动回滚。
#
# Broker 只监听本机 HTTP，前面由 Caddy 终结 HTTPS；配对、密文中继和出借隧道
# （GET /v2/mesh/tunnel 协议升级成长连接）都走这个入口，所以不需要证书，也不需要额外的端口。
#
# 目录和地址都能用环境变量覆盖（默认就是生产值），这样可以在本机沙箱里整套测一遍：
#   scripts/test-deploy.sh
# ==============================================================================
set -u
APP="${NEXUS_APP_DIR:-/opt/nexus}"
ETC="${NEXUS_ETC_DIR:-/etc/nexus}"
UNIT_DIR="${NEXUS_UNIT_DIR:-/etc/systemd/system}"
CADDYFILE="${CADDYFILE:-/etc/caddy/Caddyfile}"
STAGE="${NEXUS_STAGE_DIR:-/tmp/nexus-deploy}"
HEALTH_URL="${HEALTH_URL:-http://127.0.0.1:8790/v2/mesh/health}"
UPGRADE_URL="${UPGRADE_URL:-http://127.0.0.1:8790/v2/mesh/tunnel}"
WAIT_SECS="${HEALTH_WAIT_SECS:-20}"
BIN="$APP/aetherhub-broker"
UNIT="$UNIT_DIR/aetherhub-broker.service"
ENVF="$ETC/broker.env"
mkdir -p "$APP" "$ETC" "$UNIT_DIR"
# 备份现状，回滚用。
[ -f "$BIN" ] && cp -p "$BIN" "$BIN.prev"
[ -f "$UNIT" ] && cp -p "$UNIT" "$UNIT.prev"
[ -f "$ENVF" ] && cp -p "$ENVF" "$ENVF.prev"
rollback() {
  echo "!! 部署失败，回滚到上一个版本" >&2
  if [ -f "$BIN.prev" ]; then cp -p "$BIN.prev" "$BIN"; else rm -f "$BIN"; fi
  if [ -f "$UNIT.prev" ]; then cp -p "$UNIT.prev" "$UNIT"; fi
  if [ -f "$ENVF.prev" ]; then cp -p "$ENVF.prev" "$ENVF"; fi
  systemctl daemon-reload
  systemctl restart aetherhub-broker 2>/dev/null || true
  echo "---- 最近的日志 ----" >&2
  journalctl -u aetherhub-broker -n 25 --no-pager >&2 || true
  exit 1
}
install -m 0755 "$STAGE/aetherhub-broker.new" "$BIN" || rollback
install -m 0644 "$STAGE/aetherhub-broker.service" "$UNIT" || rollback
if [ ! -f "$ENVF" ]; then
  install -m 0600 "$STAGE/broker.env.example" "$ENVF" || rollback
fi
# 旧版把 HTTP 绑在 0.0.0.0；新版默认只绑本机，环境文件里若留着旧值就去掉。
if grep -qs '^NEXUS_HTTP_BIND=0\.0\.0\.0' "$ENVF"; then
  grep -v '^NEXUS_HTTP_BIND=0\.0\.0\.0' "$ENVF" > "$ENVF.tmp" && cat "$ENVF.tmp" > "$ENVF" && rm -f "$ENVF.tmp"
fi
# 旧版的独立隧道端口是明文的。新版出借隧道默认走 HTTP 升级；独立端口必须有证书才肯启动，
# 环境文件里残留着端口却没有证书，会让新版拒绝启动，这里去掉（要用独立端口请连同证书一起配）。
if grep -qs '^AETHERHUB_PORT_TUNNEL=' "$ENVF" && ! grep -qs '^NEXUS_TLS_CERT=' "$ENVF" \
   && ! grep -qs '^NEXUS_ALLOW_PLAINTEXT_TUNNEL=' "$ENVF"; then
  echo "   环境文件里有 AETHERHUB_PORT_TUNNEL 却没有证书：去掉旧的独立隧道端口配置（出借隧道改走 HTTP 升级）"
  grep -v -e '^AETHERHUB_PORT_TUNNEL=' -e '^AETHERHUB_BIND_ADDR=' "$ENVF" > "$ENVF.tmp" && cat "$ENVF.tmp" > "$ENVF" && rm -f "$ENVF.tmp"
fi
systemctl daemon-reload || rollback
systemctl enable aetherhub-broker >/dev/null 2>&1 || true
systemctl restart aetherhub-broker || rollback
OK=0
H=""
i=0
while [ "$i" -lt "$WAIT_SECS" ]; do
  H="$(curl -fsS "$HEALTH_URL" 2>/dev/null || true)"
  if echo "$H" | grep -q '"protocol":2' && echo "$H" | grep -q '"tunnel_upgrade":true'; then OK=1; break; fi
  i=$((i + 1))
  sleep 1
done
[ "$OK" = 1 ] || rollback
# 出借隧道的升级入口真的会回 101（只看响应头，随后主动断开）。
U="$(curl -s -o /dev/null -D - -m 2 -H 'Connection: Upgrade' -H 'Upgrade: nexus-tunnel/2' "$UPGRADE_URL" 2>/dev/null | head -n 1 || true)"
case "$U" in
  *" 101"*) ;;
  *) echo "!! $UPGRADE_URL 没有回 101（实际: ${U:-<空>}）" >&2; rollback ;;
esac
echo "   health: $H"
echo "   出借隧道升级入口: $(echo "$U" | tr -d '\r')"
if ! grep -qs 'flush_interval' "$CADDYFILE" 2>/dev/null; then
  echo "   提示: $CADDYFILE 里没有 flush_interval -1。中继是 SSE 流，建议加上（见 deploy/Caddyfile）。"
fi
rm -rf "$STAGE"
echo "   OK"
