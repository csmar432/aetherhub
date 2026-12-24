FROM alpine:3.20
RUN apk add --no-cache ca-certificates tzdata curl \
 && adduser -D -H -u 10001 nexus
WORKDIR /app
COPY aetherhub-broker /app/aetherhub-broker
RUN chmod 0755 /app/aetherhub-broker
# 容器里 HTTP 要绑 0.0.0.0（端口只映射给宿主机本机，对外由 Caddy 提供 HTTPS）。
# 出借隧道和配对、中继一样走这个 HTTP 入口（GET /v2/mesh/tunnel 协议升级），所以既不需要证书，
# 也不需要第二个端口，进程用不着 root。
# Caddy 在另一个容器里，直连方不是本机回环，必须声明信任它传来的 X-Forwarded-For，
# 否则所有用户在限流里会被当成同一个来源。
ENV AETHERHUB_PORT_HTTP=8790 \
    NEXUS_HTTP_BIND=0.0.0.0 \
    NEXUS_TRUST_PROXY=1 \
    RUST_LOG=info,aetherhub_mesh=info
USER 10001:10001
EXPOSE 8790
HEALTHCHECK --interval=30s --timeout=5s --retries=3 \
  CMD curl -f http://127.0.0.1:8790/v2/mesh/health || exit 1
ENTRYPOINT ["/app/aetherhub-broker"]
