#!/usr/bin/env bash
# 在本机沙箱里把 deploy/remote-install.sh 整套跑一遍（用假 systemctl 拉起真正的 broker），验证：
#   1. 全新安装：生成 0600 的环境文件、健康检查通过、出借隧道的升级入口回 101（不需要证书）
#   2. 升级：环境文件原样保留，旧二进制备份为 .prev
#   3. 旧版环境文件（HTTP 绑 0.0.0.0、残留的明文隧道端口）升级后被清理，新版照样起得来
#   4. 坏版本 / 太旧的版本 / 升级入口不通的版本：自动回滚到上一个能跑的版本，服务恢复
#
# 需要: curl、python3，以及已编译的 broker：
#   cargo build -p aetherhub-mesh --bin aetherhub-broker      （默认用 target/debug/aetherhub-broker）
# 不碰系统目录，也不需要 root。用法: scripts/test-deploy.sh
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
ROOT="$(pwd)"
BROKER="${BROKER_BIN:-$ROOT/target/debug/aetherhub-broker}"
[ -x "$BROKER" ] || { echo "找不到 ${BROKER}（先 cargo build -p aetherhub-mesh --bin aetherhub-broker）" >&2; exit 1; }
SB="$(mktemp -d)"
cleanup() {
  [ -f "$SB/pid" ] && kill "$(cat "$SB/pid")" 2>/dev/null || true
  rm -rf "$SB"
}
trap cleanup EXIT
pick_port() { python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()'; }
HTTP="$(pick_port)"
mkdir -p "$SB/bin"
# 假的 systemctl / journalctl：restart 时按环境文件真的拉起 broker。
cat > "$SB/bin/systemctl" <<FAKE
#!/usr/bin/env bash
case "\$1" in
  restart)
    [ -f "$SB/pid" ] && kill "\$(cat "$SB/pid")" 2>/dev/null || true
    sleep 0.3
    ( set -a; . "$SB/etc/broker.env"; set +a
      nohup "$SB/app/aetherhub-broker" >> "$SB/broker.log" 2>&1 & echo \$! > "$SB/pid" )
    ;;
  *) ;;
esac
exit 0
FAKE
cat > "$SB/bin/journalctl" <<FAKE
#!/usr/bin/env bash
tail -n 25 "$SB/broker.log" 2>/dev/null || true
FAKE
chmod +x "$SB/bin/systemctl" "$SB/bin/journalctl"
stage() {  # $1 = 要当作“新版本”的二进制
  rm -rf "$SB/stage"; mkdir -p "$SB/stage"
  cp "$1" "$SB/stage/aetherhub-broker.new"
  cp deploy/aetherhub-broker.service "$SB/stage/"
  sed -e "s/8790/$HTTP/" deploy/broker.env.example > "$SB/stage/broker.env.example"
}
install_run() {
  PATH="$SB/bin:$PATH" NEXUS_APP_DIR="$SB/app" NEXUS_ETC_DIR="$SB/etc" \
    NEXUS_UNIT_DIR="$SB/units" CADDYFILE="$SB/Caddyfile" NEXUS_STAGE_DIR="$SB/stage" \
    HEALTH_URL="http://127.0.0.1:$HTTP/v2/mesh/health" UPGRADE_URL="http://127.0.0.1:$HTTP/v2/mesh/tunnel" \
    HEALTH_WAIT_SECS=15 \
    bash deploy/remote-install.sh
}
healthy() {
  curl -fsS "http://127.0.0.1:$HTTP/v2/mesh/health" 2>/dev/null | grep -q '"tunnel_upgrade":true'
}
ok()   { echo "  ✓ $*"; }
fail() { echo "  ✗ $*" >&2; [ -f "$SB/broker.log" ] && tail -n 15 "$SB/broker.log" >&2; exit 1; }
echo "== 1. 全新安装"
stage "$BROKER"
install_run > "$SB/out1.log" 2>&1 || { cat "$SB/out1.log" >&2; fail "全新安装应当成功"; }
healthy || fail "安装后应当健康"
grep -q "101" "$SB/out1.log" || fail "安装应当验证过隧道升级入口回 101"
grep -q "^AETHERHUB_PORT_HTTP=$HTTP\$" "$SB/etc/broker.env" || fail "环境文件应当来自模板"
! grep -q '^NEXUS_TLS_CERT=' "$SB/etc/broker.env" || fail "默认不需要证书，环境文件里不该有 NEXUS_TLS_CERT"
! grep -q '^AETHERHUB_PORT_TUNNEL=' "$SB/etc/broker.env" || fail "默认不开独立隧道端口"
[ "$(stat -f %Lp "$SB/etc/broker.env" 2>/dev/null || stat -c %a "$SB/etc/broker.env")" = "600" ] || fail "环境文件权限应当是 0600"
[ ! -f "$SB/app/aetherhub-broker.prev" ] || fail "第一次安装没有旧版本可备份"
ok "装好了，不需要证书，环境文件 0600，隧道升级入口回 101"
echo "== 2. 升级（环境文件保留，旧版本备份）"
echo "# 运维手加的一行" >> "$SB/etc/broker.env"
cp "$SB/etc/broker.env" "$SB/env.before"
stage "$BROKER"
install_run > "$SB/out2.log" 2>&1 || { cat "$SB/out2.log" >&2; fail "升级应当成功"; }
healthy || fail "升级后应当健康"
cmp -s "$SB/etc/broker.env" "$SB/env.before" || fail "升级不能改动已有的环境文件"
[ -f "$SB/app/aetherhub-broker.prev" ] || fail "应当备份旧二进制"
ok "升级成功，环境文件原样保留，旧版本在 aetherhub-broker.prev"
echo "== 3. 旧版环境文件 → 清理遗留项后照样起得来"
cat > "$SB/etc/broker.env" <<EOF
AETHERHUB_PORT_HTTP=$HTTP
AETHERHUB_PORT_TUNNEL=$(pick_port)
NEXUS_HTTP_BIND=0.0.0.0
AETHERHUB_BIND_ADDR=0.0.0.0
NEXUS_BROKER_SECRET=keep-me
EOF
stage "$BROKER"
install_run > "$SB/out3.log" 2>&1 || { cat "$SB/out3.log" >&2; fail "带旧环境文件的升级应当成功"; }
healthy || fail "清理后应当健康"
! grep -q '^AETHERHUB_PORT_TUNNEL=' "$SB/etc/broker.env" || fail "没有证书的旧隧道端口配置应当被去掉"
! grep -q '^AETHERHUB_BIND_ADDR=' "$SB/etc/broker.env" || fail "AETHERHUB_BIND_ADDR 应当一并去掉"
! grep -q '^NEXUS_HTTP_BIND=0.0.0.0' "$SB/etc/broker.env" || fail "HTTP 绑 0.0.0.0 应当去掉"
grep -q '^NEXUS_BROKER_SECRET=keep-me$' "$SB/etc/broker.env" || fail "其它配置（部署口令）必须原样保留"
ok "旧的明文隧道端口与 0.0.0.0 绑定被清理，部署口令保留，新版起得来"
echo "== 4. 坏版本 / 太旧 / 升级入口不通 → 自动回滚"
cp "$SB/app/aetherhub-broker" "$SB/good.bin"
printf '#!/bin/sh\nexit 1\n' > "$SB/bad.bin"; chmod +x "$SB/bad.bin"
# 能起来、但不是我们要的东西的假 broker：按 STUB_MODE 决定哪里不对。
cat > "$SB/stub.py" <<'PY'
import json, os, sys
from http.server import BaseHTTPRequestHandler, HTTPServer
mode = os.environ["STUB_MODE"]
class H(BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_GET(self):
        if self.path.endswith("/health"):
            body = {"status": "ok", "protocol": 2}
            if mode == "no_upgrade_route":
                body["tunnel_upgrade"] = True   # 自称支持，但路由并不存在
            elif mode == "old":
                body = {"status": "ok", "version": "1.0.0"}
            data = json.dumps(body, separators=(",", ":")).encode()
            self.send_response(200); self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(data))); self.end_headers(); self.wfile.write(data)
        else:
            self.send_response(404); self.send_header("content-length", "0"); self.end_headers()
HTTPServer(("127.0.0.1", int(os.environ["AETHERHUB_PORT_HTTP"])), H).serve_forever()
PY
for mode in bad old no_upgrade_route; do
  case "$mode" in
    bad) cp "$SB/bad.bin" "$SB/candidate.bin" ;;
    *)   printf '#!/bin/sh\nSTUB_MODE=%s exec python3 %s\n' "$mode" "$SB/stub.py" > "$SB/candidate.bin"; chmod +x "$SB/candidate.bin" ;;
  esac
  stage "$SB/candidate.bin"
  if install_run > "$SB/out4.log" 2>&1; then cat "$SB/out4.log" >&2; fail "$mode: 不该部署成功"; fi
  grep -q "回滚" "$SB/out4.log" || fail "$mode: 应当提示已回滚"
  cmp -s "$SB/app/aetherhub-broker" "$SB/good.bin" || fail "$mode: 二进制应当恢复成上一个能跑的版本"
  sleep 1
  healthy || fail "$mode: 回滚后服务应当恢复"
  ok "$mode → 已拒绝并回滚，服务恢复"
done
echo "全部通过"
