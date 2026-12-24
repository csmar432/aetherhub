# Nexus Mesh 云端协调器 (Broker) 部署指南

> **目标**：在一台公网服务器（例如 AWS EC2）上部署 `aetherhub-broker`，绑定你自己的域名（默认
> `nexus.roviix.com`）。它是一个**盲中继**：只转发端到端加密的密文、保管配对登记，看不到对话内容，
> 也无权替任何人调用出借方的通道。

---

## 一、架构与职责

```text
 节点 A（出借方 / 家中台式机）                          节点 B（使用方 / 出差笔记本）
   • 持有订阅账号与设备私钥                              • 持有设备私钥
   • 主动连出到 Broker（反向长连接）                     • 输入配对码，经 HTTPS 访问 Broker
          │ 443 (HTTPS, GET /v2/mesh/tunnel,                    │ 443 (HTTPS)
          │      Upgrade: nexus-tunnel/2)                       │
          ▼                                                     ▼
 ┌─────────────────────────────────────────────────────────────────────────────────────┐
 │  服务器 nexus.roviix.com                                                            │
 │   • Caddy（80 / 443）：自动签发并续期 Let's Encrypt 证书，HTTPS 反代到 broker 的 8790 │
 │   • aetherhub-broker：只监听 HTTP 8790（对外不可达）                                    │
 │       - 配对解析 / 确认、密文中继                                                   │
 │       - 出借方长连接：GET /v2/mesh/tunnel 协议升级（HTTP 101）后变成双向字节流      │
 └─────────────────────────────────────────────────────────────────────────────────────┘
   B 的请求：B ──(端到端加密)──> Broker ──(端到端加密)──> A；回复原路返回。
```

整个服务**对外只有 443 一个入口**：出借方的长连接和配对、中继走同一个 HTTPS 地址，所以能穿过 HTTP 代理和只放行
80 / 443 的网络，Broker 也不需要证书。隧道的升级请求用 HTTP/1.1，只有 `GET /v2/mesh/tunnel` 这一个路径。

当前版本没有 P2P 直连 / 打洞，所有流量都经 Broker，但 Broker 只能看到密文。

### 信任边界（如实说明）

**Broker 不能做的：**
* 读到提示词、回复、工具调用（请求在使用方设备上用出借方的公钥加密，回复用使用方的公钥加密）；
* 换掉任何一方的公钥（配对时的登记信息带配对码派生的 MAC，Broker 不知道配对码）；
* 让出借方替它调用通道（出借方只执行来自已授权设备公钥的密文请求，明文调用一律不执行）；
* 冒用别人的节点 id 连隧道（握手时要用对应私钥回答一道题）。

**Broker 仍然能做的：**
* 看到元数据：谁在线、设备名、开放了哪些通道和模型、谁在调谁、请求与回复的大小和时间、来源 IP；
* 丢弃、延迟、重放密文：重放会被出借方识别，丢弃 / 截断会让使用方报错而不是当成功；
* 让服务不可用。

**没有的东西：** 前向保密（设备私钥泄露会暴露用它加密过的历史流量）；对 Broker 的可用性保证。

设备私钥保存在客户端本机数据库里，**拿得到那个文件的人就拿得到私钥**（和账号凭证同一个文件）。

---

## 二、服务器与网络

### 2.1 规格
* 实例：`t4g.small`（Graviton，推荐）或 `t3.micro` / `t3.small`。Broker 是 Rust 异步程序，内存约 15~25 MB。
* 系统：Ubuntu 22.04 / 24.04 LTS。绑一个 Elastic IP。
* 二进制是静态链接的 musl 版本，**x86_64 与 aarch64 都有**，部署脚本会按服务器架构自动选。

### 2.2 安全组入站规则

| 协议 | 端口 | 来源 | 说明 |
| :--- | :--- | :--- | :--- |
| TCP | 22 | 你的管理 IP | SSH |
| TCP | 80 | 0.0.0.0/0 | Caddy 签发 / 续期证书 |
| TCP | 443 | 0.0.0.0/0 | HTTPS：配对、密文中继、出借方的反向长连接 |

只需要这三条。`8790` 只给 Caddy 用，**不要**对公网开放（默认也只绑 `127.0.0.1`，容器里只映射给宿主机本机）。
不需要 UDP，也不需要再开别的 TCP 端口。

### 2.3 DNS
给域名加一条 **A 记录**指向服务器的公网 IP，建议「仅 DNS」（关闭 Cloudflare 橙云代理）：出借隧道用的是自定义的
`Upgrade: nexus-tunnel/2`，CDN 类代理不一定会转发 `websocket` 以外的升级协议，本文的部署脚本验证的也是「直连 Caddy」这条路径。

---

## 三、部署

### 方案 A：全新服务器（一次性准备）

```bash
# 1) 在你自己的电脑上编译 Linux 二进制（需要 zig 与 cargo-zigbuild，见 scripts/build-broker.sh 顶部）
scripts/build-broker.sh            # 产物在 dist/broker/

# 2) 把仓库的 deploy/ 目录和对应架构的二进制传上去，在服务器上执行
scp -r deploy dist/broker/aetherhub-broker-aarch64-unknown-linux-musl ubuntu@<服务器>:~/
ssh ubuntu@<服务器> 'sudo bash deploy/setup-ec2.sh nexus.roviix.com ~/aetherhub-broker-aarch64-unknown-linux-musl'
```
脚本会：装 Caddy → 写 Caddyfile → 写 systemd 单元与 `/etc/nexus/broker.env` → 安装并启动 broker → 做健康检查，
再经 Caddy 的 HTTPS 验证出借隧道的协议升级会回 `101`（第一次访问会触发证书签发，最多等 90 秒；需要 DNS 已指向本机、80 / 443 已放行）。
broker 以临时的非特权用户运行（`DynamicUser`，无任何能力），不读任何证书文件。

### 方案 B：升级已有服务器（推荐的日常方式，带自动回滚）

```bash
scripts/build-broker.sh
deploy/deploy-broker.sh -i ~/.ssh/<你的密钥>.pem ubuntu@<服务器>
```
流程：探测服务器架构 → 上传并校验 sha256 → 备份旧二进制 / 单元 / 环境文件 → 安装 → 重启 →
检查 `/v2/mesh/health`（`protocol` 为 2 且 `tunnel_upgrade` 为 true）→ 检查 `/v2/mesh/tunnel` 的升级请求回 `101` →
**任何一步失败自动回滚到上一个版本**。旧版本留在 `/opt/nexus/aetherhub-broker.prev`。
升级时会顺手清理旧版环境文件里的遗留项：`NEXUS_HTTP_BIND=0.0.0.0`，以及没有证书的 `AETHERHUB_PORT_TUNNEL`（新版不会再
启动一个没有 TLS 的独立端口）。

对生产动手之前，可以先在本机沙箱里把安装 / 升级 / 旧环境文件 / 坏版本与太旧版本的回滚这几种情况演练一遍（不碰系统目录、不需要 root）：
`cargo build -p aetherhub-mesh --bin aetherhub-broker && scripts/test-deploy.sh`。

### 方案 C：broker 跑在 Docker 里，前面是另一个 Caddy 容器

```bash
scripts/build-broker.sh
deploy/deploy-broker.sh -m docker -i ~/.ssh/<你的密钥>.pem ubuntu@<服务器>
```
在服务器上构建新镜像，旧容器先停下并改名为 `aetherhub-broker-prev`（不删），新容器同名启动，随后依次检查：容器内的
`/v2/mesh/health`、容器内 `/v2/mesh/tunnel` 的升级请求回 `101`、经 Caddy 的 HTTPS 健康检查、**经 Caddy 的升级请求回 `101`**、
容器自带的健康检查。任何一步失败都会删掉新容器、把旧容器改回原名并启动。容器以非 root 用户、只读根文件系统、去掉全部
Linux 能力运行，不挂证书，也不映射隧道端口。可用环境变量 `NEXUS_CONTAINER` / `NEXUS_NETWORK` / `NEXUS_PUBLISH_HTTP` /
`NEXUS_IMAGE` 适配你的容器名和 docker 网络；Caddy 通过容器名反代到 `aetherhub-broker:8790`。
沙箱演练：`scripts/test-deploy-docker.sh`（用假 docker 验证切换顺序与各种失败的回滚）。

### 方案 D：Docker Compose（连 Caddy 一起起）

```bash
cp dist/broker/aetherhub-broker-<架构> ./aetherhub-broker           # 放在仓库根目录，Dockerfile 会 COPY 它（别提交它）
DOMAIN=nexus.example.com docker compose -f deploy/docker-compose.yml up -d
```
`deploy/Caddyfile` 的域名和上游地址取自环境变量（compose 里已经设好：上游是容器名 `aetherhub-broker:8790`）。

---

## 四、配置（环境变量）

systemd 部署写在 `/etc/nexus/broker.env`（权限 0600），模板见 `deploy/broker.env.example`。

| 变量 | 默认 | 说明 |
| :--- | :--- | :--- |
| `AETHERHUB_PORT_HTTP` | 8790 | HTTP 端口（配对、中继、出借隧道的升级入口都在这里） |
| `NEXUS_HTTP_BIND` | `127.0.0.1` | HTTP 绑定地址。容器里要 `0.0.0.0`，并只把端口映射给宿主机本机 |
| `NEXUS_BROKER_SECRET` | 无 | 部署口令：设了就要求出借方握手时带上（客户端的 `auth_token`） |
| `NEXUS_TRUST_PROXY` | 否 | 设为 `1` 则无条件信任 `X-Forwarded-For`（Caddy 在另一个容器里时**必须**开，否则所有用户在限流里被当成同一个来源）。默认只在直连方是本机回环时才信 |

**可选：独立的隧道端口。** 默认不开，一般不需要。只有想让出借方绕开 HTTP 代理、直连一个 TCP 端口时才配：

| 变量 | 默认 | 说明 |
| :--- | :--- | :--- |
| `AETHERHUB_PORT_TUNNEL` | 无 | 设了才监听这个端口；不设就只有 HTTP 升级这一个入口 |
| `AETHERHUB_BIND_ADDR` | `0.0.0.0` | 独立端口的绑定地址 |
| `NEXUS_TLS_CERT` / `NEXUS_TLS_KEY` | 无 | 独立端口的 TLS 证书与私钥（PEM）。**必须同时设置**；文件更新后约 60 秒内自动热加载 |
| `NEXUS_ALLOW_PLAINTEXT_TUNNEL` | 否 | 设为 `1` 才允许独立端口不配证书、以明文运行。**只用于本机调试**，生产不要设 |

开独立端口还要：安全组放行该端口；让 broker 能读证书（Debian / Ubuntu 的 Caddy 把证书放在
`/var/lib/caddy/.local/share/caddy/certificates/acme-v02.api.letsencrypt.org-directory/<域名>/<域名>.crt|.key`，属主
caddy、权限 0600，所以要按 `aetherhub-broker.service` 里的说明加一个 drop-in 提升权限）；出借方在设置里填同一个端口
（配置项 `tunnel_port`）。开了端口却没配证书、或配了证书却没开端口，broker 都会直接退出并说明原因，不会静默降级。

客户端一侧的环境变量：`NEXUS_EXTRA_CA_FILE=/path/to/ca.pem`，额外信任一张私有 CA（自建 Broker 用私有 CA 签发证书时），
对 HTTPS 入口和独立端口都生效。

---

## 五、验证

在你自己的电脑上：

```bash
# 1) 健康检查（经 Caddy 的 HTTPS）
curl -fsS https://nexus.roviix.com/v2/mesh/health
# {"online_providers":0,"protocol":2,"service":"aetherhub-broker","status":"ok","tunnel_tls":false,"tunnel_upgrade":true,…}

# 2) 出借隧道的协议升级能穿过 Caddy（只看响应头，3 秒后自动断开）
curl -s -o /dev/null -D - -m 3 --http1.1 -H 'Connection: Upgrade' -H 'Upgrade: nexus-tunnel/2' \
  https://nexus.roviix.com/v2/mesh/tunnel | head -n 1
# HTTP/1.1 101 Switching Protocols

# 3) 旧的明文接口应当回 426 并说明原因
curl -s -X POST https://nexus.roviix.com/v1/mesh/pair/register -H 'content-type: application/json' -d '{}'
```

`tunnel_tls` 只表示「独立隧道端口是否走 TLS」，没开独立端口时恒为 `false`，不代表隧道没加密：走 HTTPS 入口的隧道由 Caddy 的 TLS 保护。

还有一个更完整的端到端验收：不需要任何真实账号，会临时生成一对出借 / 使用设备，跑完握手、配对、流式调用、撤销授权，
全部通过才以 0 退出：

```bash
cargo run -p aetherhub-mesh --example broker_smoke -- https://nexus.roviix.com
# 想顺便确认前面的代理没有空闲超时：让隧道先空闲挂 75 秒（Broker 自己 45 秒收不到心跳就会断开）
NEXUS_SMOKE_HOLD_SECS=75 cargo run -p aetherhub-mesh --example broker_smoke -- https://nexus.roviix.com
```

最终验证用两个真实的 Nexus 客户端：一台在「通道 → 出借」生成配对码，另一台「接入 Mesh」输入，配对成功后调一次远端模型。
界面里「Mesh 出借」面板应显示「已连接 · TLS 加密」。

---

## 六、从旧版（明文协议）升级

1. **先升级 Broker，再升级客户端。** 新客户端连旧 Broker 会提示「协调服务器版本过旧」（旧 Broker 没有
   `/v2/mesh/tunnel`）；旧客户端连新 Broker 会收到 426 与升级说明。两者都是明确的报错，不会静默降级。
2. **所有旧配对作废**，需要重做一次：旧配对没有设备公钥，请求无法加密给它们（新客户端启动时会把这些条目移除）。
3. 升级后每台设备的 `node_id` 变成公钥的哈希，出借方重新生成配对码、使用方重新输入。
4. 以后 **Broker 重启不会让已配对的设备失效**：配对关系保存在两端设备上，Broker 里只有 10 分钟有效的配对登记。
   Broker 重启时正在等待输入的配对码会失效，重新生成即可。

回滚：`deploy-broker.sh` 失败时自动回滚；手动回滚是把 `/opt/nexus/aetherhub-broker.prev` 拷回
`/opt/nexus/aetherhub-broker` 并 `systemctl restart aetherhub-broker`。回到旧版 Broker 意味着回到明文协议，新客户端将无法使用 Mesh。

---

## 七、排障

| 现象 | 原因与处理 |
| :--- | :--- |
| 界面显示「未连接」，原因里有「连不上协调服务器」 | 原因在冒号后面：证书不被信任或不覆盖该域名、DNS 没解析、被防火墙挡了。用 `curl -v https://<域名>/v2/mesh/health` 看 |
| 「协调服务器要求协议升级，但中间的代理或网络没有放行 Upgrade 请求头」 | 出借方和 Broker 之间有个代理把 `Connection` / `Upgrade` 头吞了（公司网络、某些 CDN）。换个网络，或让部署者开独立隧道端口 |
| 「协调服务器版本过旧」 | Broker 还是旧版，按「方案 B / C」升级 |
| 「客户端版本过旧」（Broker 的拒绝） | 客户端是旧版，升级 Nexus |
| 「两台设备的系统时间相差超过 10 分钟」 | 请求带时间戳防重放，两台设备校准系统时间 |
| 「出借方拒绝了这次调用：…」 | 该设备未被授权 / 已被撤销 / 通道或模型没开放 / 并发已满，原因在冒号后面 |
| 配对时「配对码不存在或已过期」 | 码输错、超过 10 分钟、已被用过，或出借隧道此刻不在线。码只能用一次 |
| broker 起不来，日志里提到 `AETHERHUB_PORT_TUNNEL` / `NEXUS_TLS_CERT` | 独立隧道端口的配置不完整：开了端口要配证书（本机调试才用 `NEXUS_ALLOW_PLAINTEXT_TUNNEL=1`），配了证书要开端口；不需要独立端口就把这几项都去掉 |
| 部署脚本在「经反向代理的隧道升级」这一步回滚 | 前面的反向代理没有放行 `Upgrade`。Caddy 的 `reverse_proxy` 默认放行；检查有没有别的层（CDN、WAF、nginx 没配 `proxy_http_version 1.1` 与 `Upgrade` 头）在中间 |

日志：`journalctl -u aetherhub-broker -f`。日志里有节点 id、来源 IP、设备名，**没有**对话内容（Broker 也拿不到）。
