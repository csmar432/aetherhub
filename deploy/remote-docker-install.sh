#!/usr/bin/env bash
# ==============================================================================
# 服务器一侧（broker 用 docker 跑的机器）：构建新镜像 → 换容器 → 健康检查 → 失败自动回滚。
# 由 deploy/deploy-broker.sh -m docker 上传后以 root 执行，也可单独运行。
#
# 做法：旧容器先停下并改名为 <名字>-prev（不删），新容器用新镜像、同名启动；
# 任何一步不对，就删掉新容器、把旧容器改回原名并启动。构建发生在动旧容器之前，
# 构建失败不会影响正在跑的服务。
#
# Broker 只监听容器内的 HTTP（宿主机本机回环映射 + docker 网络里的反向代理），配对、密文中继和
# 出借隧道（GET /v2/mesh/tunnel 协议升级成长连接）都走这一个入口：不挂证书，不映射第二个端口。
#
# 目录、名字、网络都能用环境变量覆盖（默认值就是生产用的），这样可以在本机沙箱里整套测一遍：
#   scripts/test-deploy-docker.sh
# ==============================================================================
set -u
DOMAIN="${DOMAIN:?需要 DOMAIN 环境变量}"
DOCKER="${DOCKER:-docker}"
NAME="${NEXUS_CONTAINER:-aetherhub-broker}"
NETWORK="${NEXUS_NETWORK:-production_default}"
STAGE="${NEXUS_STAGE_DIR:-/tmp/nexus-deploy}"
IMAGE_REPO="${NEXUS_IMAGE:-aetherhub-broker}"
PUBLISH_HTTP="${NEXUS_PUBLISH_HTTP:-127.0.0.1:8790:8790}"
WAIT_SECS="${HEALTH_WAIT_SECS:-30}"
SKIP_CADDY_CHECK="${NEXUS_SKIP_CADDY_CHECK:-0}"
PREV="$NAME-prev"
say() { echo "   $*"; }
if [ ! -f "$STAGE/aetherhub-broker" ] || [ ! -f "$STAGE/Dockerfile" ]; then
  echo "!! $STAGE 里缺少 aetherhub-broker 或 Dockerfile" >&2
  exit 2
fi
# ── 1. 构建新镜像（此时旧容器完全不受影响） ──
SUM="$(sha256sum "$STAGE/aetherhub-broker" | cut -c1-12)"
TAG="${NEXUS_TAG:-v2-$SUM}"
NEW_IMAGE="$IMAGE_REPO:$TAG"
say "构建镜像 $NEW_IMAGE"
if ! $DOCKER build -t "$NEW_IMAGE" "$STAGE"; then
  echo "!! 镜像构建失败，旧容器没有动" >&2
  exit 3
fi
# ── 2. 记住旧版本，留作回滚 ──
HAD_OLD=0
if $DOCKER inspect -f '{{.Image}}' "$NAME" >/dev/null 2>&1; then
  HAD_OLD=1
  OLD_IMAGE_ID="$($DOCKER inspect -f '{{.Image}}' "$NAME")"
  $DOCKER tag "$OLD_IMAGE_ID" "$IMAGE_REPO:prev" >/dev/null 2>&1 || true
  say "旧镜像 $OLD_IMAGE_ID 已标记为 $IMAGE_REPO:prev"
fi
rollback() {
  echo "!! 部署失败，回滚" >&2
  $DOCKER logs --tail 25 "$NAME" >&2 2>&1 || true
  $DOCKER rm -f "$NAME" >/dev/null 2>&1 || true
  if [ "$HAD_OLD" = 1 ]; then
    $DOCKER rename "$PREV" "$NAME" >/dev/null 2>&1 || true
    $DOCKER start "$NAME" >/dev/null 2>&1 || true
    echo "!! 已恢复旧容器 ${NAME}（旧镜像 ${OLD_IMAGE_ID}）" >&2
  else
    echo "!! 之前没有旧容器，已删除新容器" >&2
  fi
  exit 1
}
# ── 3. 换容器 ──
if [ "$HAD_OLD" = 1 ]; then
  $DOCKER rm -f "$PREV" >/dev/null 2>&1 || true
  say "停止旧容器并改名为 ${PREV}（保留，随时可回滚）"
  $DOCKER stop "$NAME" >/dev/null || { echo "!! 停不下旧容器" >&2; exit 1; }
  $DOCKER rename "$NAME" "$PREV" || { $DOCKER start "$NAME" >/dev/null 2>&1; exit 1; }
fi
say "启动新容器 $NAME"
$DOCKER run -d --name "$NAME" --restart unless-stopped --network "$NETWORK" \
  -p "$PUBLISH_HTTP" \
  --read-only --cap-drop ALL --security-opt no-new-privileges --memory 256m --pids-limit 256 \
  "$NEW_IMAGE" >/dev/null || rollback
# ── 4. 健康检查 ──
OK=0
H=""
i=0
while [ "$i" -lt "$WAIT_SECS" ]; do
  H="$($DOCKER exec "$NAME" curl -fsS http://127.0.0.1:8790/v2/mesh/health 2>/dev/null || true)"
  if echo "$H" | grep -q '"protocol":2' && echo "$H" | grep -q '"tunnel_upgrade":true'; then OK=1; break; fi
  i=$((i + 1))
  sleep 1
done
[ "$OK" = 1 ] || rollback
say "容器内健康检查: $H"
# 出借隧道的升级入口真的会回 101（只看响应头，随后主动断开）。
upgrade_status() {  # $@ = curl 的额外参数（含 URL）
  curl -s -o /dev/null -D - -m 5 --http1.1 -H 'Connection: Upgrade' -H 'Upgrade: nexus-tunnel/2' "$@" 2>/dev/null \
    | head -n 1 | tr -d '\r'
}
U="$($DOCKER exec "$NAME" curl -s -o /dev/null -D - -m 2 -H 'Connection: Upgrade' -H 'Upgrade: nexus-tunnel/2' \
      http://127.0.0.1:8790/v2/mesh/tunnel 2>/dev/null | head -n 1 | tr -d '\r' || true)"
case "$U" in
  *" 101"*) say "容器内的隧道升级入口: $U" ;;
  *) echo "!! 容器内 /v2/mesh/tunnel 没有回 101（实际: ${U:-<空>}）" >&2; rollback ;;
esac
# 前面的反向代理（Caddy）通过容器名找得到新容器，而且放行协议升级：从本机走一遍 HTTPS。
# 隧道是靠 Upgrade 建立的，反向代理不放行就等于新版本没法用，所以这一步失败也回滚。
if [ "$SKIP_CADDY_CHECK" != 1 ]; then
  C="$(curl -fsS -m 10 --resolve "$DOMAIN:443:127.0.0.1" "https://$DOMAIN/v2/mesh/health" 2>/dev/null || true)"
  if ! echo "$C" | grep -q '"protocol":2'; then
    echo "!! 经反向代理访问 https://$DOMAIN/v2/mesh/health 没拿到新版 Broker 的回应: ${C:-<空>}" >&2
    rollback
  fi
  say "经反向代理的 HTTPS 访问正常"
  CU="$(upgrade_status --resolve "$DOMAIN:443:127.0.0.1" "https://$DOMAIN/v2/mesh/tunnel")"
  case "$CU" in
    *" 101"*) say "经反向代理的隧道升级正常: $CU" ;;
    *)
      echo "!! 经反向代理的隧道升级没有拿到 101（实际: ${CU:-<空>}）。反向代理需要放行 Upgrade 请求头" >&2
      rollback
      ;;
  esac
fi
# 容器自带的 Docker 健康检查也要转绿（最多再等一会儿）。
i=0
while [ "$i" -lt 40 ]; do
  S="$($DOCKER inspect -f '{{if .State.Health}}{{.State.Health.Status}}{{else}}none{{end}}' "$NAME" 2>/dev/null || echo none)"
  { [ "$S" = healthy ] || [ "$S" = none ]; } && break
  i=$((i + 1)); sleep 1
done
say "容器健康状态: ${S:-?}"
[ "${S:-}" = unhealthy ] && rollback
# 成功了才把 latest 指到新镜像（回滚用的是容器本身，不依赖镜像标签）。
$DOCKER tag "$NEW_IMAGE" "$IMAGE_REPO:latest" >/dev/null 2>&1 || true
rm -rf "$STAGE"
if [ "$HAD_OLD" = 1 ]; then
  echo "   OK。旧容器保留为 ${PREV}（已停止），确认无误后可删: docker rm $PREV"
else
  echo "   OK。"
fi
