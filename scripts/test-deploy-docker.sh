#!/usr/bin/env bash
# 在本机沙箱里把 deploy/remote-docker-install.sh 的流程控制整套跑一遍，用假的 docker / curl：
#   1. 正常切换：构建 → 旧容器停下改名 → 新容器带着加固参数启动（不挂证书、不映射隧道端口）→ 各项检查通过
#   2. 新容器不健康 → 自动回滚，旧容器原样恢复
#   3. 镜像构建失败 → 旧容器完全没动
#   4. docker run 失败 / 反向代理没通 / 反向代理不放行协议升级 / 容器里没有升级入口 → 都回滚
#   5. 暂存目录缺文件 → 什么都不改
# 它验证的是“操作顺序和回滚逻辑”，不是 docker 本身；真实切换时脚本自己也会逐项检查。
# 不需要 docker、不需要 root。用法: scripts/test-deploy-docker.sh
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
SB="$(mktemp -d)"
trap 'rm -rf "$SB"' EXIT
mkdir -p "$SB/bin"
export FAKE_ST="$SB/st"
# ── 假 docker：用目录模拟容器状态 ──
cat > "$SB/bin/docker" <<'FAKE'
#!/usr/bin/env bash
ST="$FAKE_ST"; mkdir -p "$ST/containers"
echo "docker $*" >> "$ST/log"
cmd="${1:-}"; shift || true
case "$cmd" in
  build)
    [ "${FAKE_BUILD_FAIL:-0}" = 1 ] && { echo "build failed" >&2; exit 1; }
    ;;
  inspect)
    fmt=""; if [ "${1:-}" = "-f" ]; then fmt="$2"; shift 2; fi
    [ -d "$ST/containers/$1" ] || exit 1
    case "$fmt" in
      *.Image*) cat "$ST/containers/$1/image" ;;
      *Health*) cat "$ST/containers/$1/health" 2>/dev/null || echo healthy ;;
      *) echo "{}" ;;
    esac
    ;;
  tag) : ;;
  stop) [ -d "$ST/containers/$1" ] && echo stopped > "$ST/containers/$1/status" ;;
  start) [ -d "$ST/containers/$1" ] || exit 1; echo running > "$ST/containers/$1/status" ;;
  rename) mv "$ST/containers/$1" "$ST/containers/$2" ;;
  rm)
    while [ "${1:-}" = "-f" ]; do shift; done
    rm -rf "$ST/containers/$1"
    ;;
  run)
    [ "${FAKE_RUN_FAIL:-0}" = 1 ] && { echo "run failed" >&2; exit 1; }
    echo "$*" > "$ST/run-args"
    name=""; args=("$@")
    for ((i = 0; i < ${#args[@]}; i++)); do [ "${args[$i]}" = "--name" ] && name="${args[$((i + 1))]}"; done
    img="${args[$((${#args[@]} - 1))]}"
    mkdir -p "$ST/containers/$name"; echo "$img" > "$ST/containers/$name/image"; echo running > "$ST/containers/$name/status"
    ;;
  exec)
    name="$1"; shift
    [ "$(cat "$ST/containers/$name/status" 2>/dev/null)" = running ] || exit 1
    img="$(cat "$ST/containers/$name/image")"
    url="${*: -1}"
    case "$img" in
      *bad*) exit 1 ;;
    esac
    case "$url" in
      */v2/mesh/tunnel)
        # 容器里的升级入口：只有 noupgrade 镜像（路由不存在）回 404，其余回 101。
        case "$img" in
          *noupgrade*) echo "HTTP/1.1 404 Not Found" ;;
          *) echo "HTTP/1.1 101 Switching Protocols" ;;
        esac
        ;;
      *)
        case "$img" in
          *old*) echo '{"status":"ok","service":"aetherhub-broker","version":"1.0.0","zero_knowledge":true}' ;;
          *) echo '{"status":"ok","service":"aetherhub-broker","protocol":2,"tunnel_upgrade":true,"tunnel_tls":false}' ;;
        esac
        ;;
    esac
    ;;
  logs) echo "(假日志) broker 启动失败" ;;
  *) : ;;
esac
exit 0
FAKE
# ── 假 curl：宿主机上经反向代理（Caddy）访问 ──
cat > "$SB/bin/curl" <<'FAKE'
#!/usr/bin/env bash
url="${*: -1}"
case "$url" in
  */v2/mesh/tunnel)
    if [ "${FAKE_CADDY_NOUPGRADE:-0}" = 1 ]; then echo "HTTP/1.1 400 Bad Request"; else echo "HTTP/1.1 101 Switching Protocols"; fi
    ;;
  *)
    if [ "${FAKE_CADDY_BAD:-0}" = 1 ]; then echo '{"status":"ok","version":"1.0.0"}'; else echo '{"status":"ok","protocol":2,"tunnel_upgrade":true}'; fi
    ;;
esac
FAKE
cat > "$SB/bin/sha256sum" <<'FAKE'
#!/usr/bin/env bash
shasum -a 256 "$@"
FAKE
chmod +x "$SB/bin/"*
reset() {
  rm -rf "$FAKE_ST" "$SB/stage"; mkdir -p "$FAKE_ST/containers/aetherhub-broker" "$SB/stage"
  echo "sha256:old-v1" > "$FAKE_ST/containers/aetherhub-broker/image"
  echo running > "$FAKE_ST/containers/aetherhub-broker/status"
  echo fake-binary > "$SB/stage/aetherhub-broker"; cp deploy/Dockerfile "$SB/stage/"
  unset FAKE_BUILD_FAIL FAKE_RUN_FAIL FAKE_CADDY_BAD FAKE_CADDY_NOUPGRADE
}
run_install() {  # $1 = 镜像标签
  PATH="$SB/bin:$PATH" DOMAIN=nexus.roviix.com NEXUS_STAGE_DIR="$SB/stage" \
    NEXUS_TAG="$1" HEALTH_WAIT_SECS=2 bash deploy/remote-docker-install.sh
}
state() { cat "$FAKE_ST/containers/$1/$2" 2>/dev/null || echo "-"; }
ok()   { echo "  ✓ $*"; }
fail() { echo "  ✗ $*" >&2; echo "---- docker 调用 ----" >&2; cat "$FAKE_ST/log" >&2 2>/dev/null; exit 1; }
called() { [ -f "$FAKE_ST/log" ] && grep -q -- "$1" "$FAKE_ST/log"; }
echo "== 1. 正常切换"
reset
run_install v2-good > "$SB/o1.log" 2>&1 || { cat "$SB/o1.log" >&2; fail "应当成功"; }
[ "$(state aetherhub-broker image)" = "aetherhub-broker:v2-good" ] || fail "新容器应当用新镜像"
[ "$(state aetherhub-broker status)" = running ] || fail "新容器应当在跑"
[ "$(state aetherhub-broker-prev image)" = "sha256:old-v1" ] || fail "旧容器应当保留为 -prev"
[ "$(state aetherhub-broker-prev status)" = stopped ] || fail "旧容器应当是停着的"
ARGS="$(cat "$FAKE_ST/run-args")"
for want in "--network production_default" "-p 127.0.0.1:8790:8790" \
            "--read-only" "--cap-drop ALL" "no-new-privileges" "--restart unless-stopped"; do
  case "$ARGS" in *"$want"*) ;; *) fail "docker run 缺少参数: $want" ;; esac
done
for unwanted in "8791" "/tls" "NEXUS_TLS_CERT" "NEXUS_TLS_KEY" "AETHERHUB_PORT_TUNNEL"; do
  case "$ARGS" in *"$unwanted"*) fail "docker run 不该带有: $unwanted（隧道走 HTTP 升级，不需要证书和第二个端口）" ;; esac
done
called "tag aetherhub-broker:v2-good aetherhub-broker:latest" || fail "成功后应当把 latest 指到新镜像"
grep -q "经反向代理的隧道升级正常" "$SB/o1.log" || fail "应当验证过经反向代理的隧道升级"
# 顺序:先构建,后动旧容器。
B=$(grep -n "^docker build" "$FAKE_ST/log" | head -1 | cut -d: -f1); S=$(grep -n "^docker stop" "$FAKE_ST/log" | head -1 | cut -d: -f1)
[ "$B" -lt "$S" ] || fail "必须先构建、后停旧容器"
ok "构建在前、切换在后;新容器带加固参数、不挂证书、不映射隧道端口;旧容器停着保留;latest 已更新"
echo "== 2. 新容器不健康 / 太旧 → 回滚"
for img in v2-bad v2-old; do
  reset
  if run_install "$img" > "$SB/o2.log" 2>&1; then fail "$img 不该部署成功"; fi
  grep -q "回滚" "$SB/o2.log" || fail "$img: 应当提示回滚"
  [ "$(state aetherhub-broker image)" = "sha256:old-v1" ] || fail "$img: 应当恢复旧容器"
  [ "$(state aetherhub-broker status)" = running ] || fail "$img: 旧容器应当重新在跑"
  [ ! -d "$FAKE_ST/containers/aetherhub-broker-prev" ] || fail "$img: 回滚后不该留下 -prev"
  ok "$img → 删掉新容器、旧容器改回原名并启动"
done
echo "== 3. 镜像构建失败 → 旧容器没动"
reset; export FAKE_BUILD_FAIL=1
set +e; run_install v2-good > "$SB/o3.log" 2>&1; code=$?; set -e
[ "$code" = 3 ] || fail "构建失败应当以 3 退出(实际 $code)"
called "^docker stop" && fail "构建失败时不该碰旧容器" || true
[ "$(state aetherhub-broker status)" = running ] || fail "旧容器应当一直在跑"
ok "构建失败 → 退出码 3,旧容器全程没被停过"
echo "== 4. 其它失败也回滚"
for scenario in FAKE_RUN_FAIL FAKE_CADDY_BAD FAKE_CADDY_NOUPGRADE; do
  reset; export "$scenario=1"
  if run_install v2-good > "$SB/o4.log" 2>&1; then fail "$scenario 时不该成功"; fi
  [ "$(state aetherhub-broker image)" = "sha256:old-v1" ] || fail "$scenario: 应当恢复旧容器"
  [ "$(state aetherhub-broker status)" = running ] || fail "$scenario: 旧容器应当重新在跑"
  ok "$scenario → 已回滚"
done
# 容器里根本没有升级入口(路由不存在)：也不能算部署成功。
reset
if run_install v2-noupgrade > "$SB/o4.log" 2>&1; then fail "没有升级入口的版本不该部署成功"; fi
grep -q "没有回 101" "$SB/o4.log" || fail "应当说明升级入口没回 101"
[ "$(state aetherhub-broker image)" = "sha256:old-v1" ] || fail "容器里没有升级入口: 应当恢复旧容器"
ok "容器里没有升级入口 → 已回滚"
echo "== 5. 暂存目录缺文件 → 什么都不改"
reset; rm -f "$SB/stage/Dockerfile"
set +e; run_install v2-good > "$SB/o5.log" 2>&1; code=$?; set -e
[ "$code" = 2 ] || fail "缺文件应当以 2 退出(实际 $code)"
called "^docker" && fail "缺文件时不该调用 docker" || true
ok "缺文件 → 退出码 2,没有调用 docker"
echo "全部通过"
