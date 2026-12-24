# 端到端测试

这几个脚本对着**正在运行的应用和真实账号**测，不在 CI 里跑（需要账号、需要开着的应用，Mesh 还需要第二台机器）。
`cargo test` 管的是单元和集成；这里管的是「真的接上了，客户端能不能用」。

| 脚本 | 测什么 |
|---|---|
| `wire.mjs` | 三种线协议（Anthropic Messages / OpenAI Chat / OpenAI Responses）× Kiro 全部模型 × 流式与非流式；工具调用往返、多轮、看图、错误路径；`cache` 组核对 Kiro 缓存预测（haiku 与 gpt-5.6：对话长一轮要报出大部分 cache_read、开头改一字回到基本冷、账本与客户端一致） |
| `clients.mjs` | 四个真实的编码客户端（Claude Code / Codex / Pi / DeepSeek Harness）经本机网关打到 Kiro：问答、读文件、写文件、多步任务、续聊、思考、错误 |
| `mesh.mjs` | 另一台机器当使用方，借本机应用（出借方）的 Kiro：经协调服务器、端到端加密、出借方真去调 Kiro |
| `load.mjs` | 网关在持续并发流式负载下自己的响应：N 路小请求不停地发，同时每 100 ms 探 `/healthz`。复查「状态轮询把工作线程占满」那类问题 |

公共部分在 `lib.mjs`。需要 Node 22。

## 约定（改脚本时请守住）

- **不碰真实配置。** 客户端跑在隔离的 HOME 里，配置由产品自己的 `aetherhub_connect::apply` 写进去
  （`crates/aetherhub-connect/examples/apply_isolated.rs`），不写 `~/.claude`、`~/.codex`……
- **网关口令只从文件读**（`NEXUS_E2E_KEY_FILE`，默认 `/tmp/nx-e2e/gw.key`，权限 600），不进命令行参数，输出一律打码。
  口令在应用的 `secrets` 表里（`gateway/api_key`），自己复制出来。
- **既看客户端的结果，也看网关账本。** 账本只读（`sqlite3 mode=ro`）。防止「客户端自己说成功了，请求其实落到了别的通道」。
- **低并发。** 网关和 Kiro 号池是共享的，别人的批量任务可能正在用。
- 模型名带 `kiro/` 前缀。用户自己在网关里配的路由（比如把 Claude Code 的档位别名指到别的通道）会劫持不带前缀的名字。

## 本机网关：wire 与 clients

```sh
export NEXUS_E2E_KEY_FILE=/tmp/nx-e2e/gw.key       # 里面是网关口令
node scripts/e2e/wire.mjs                          # 全部；--only models|depth|errors|cache；--fast 只测每个系列的代表
node scripts/e2e/clients.mjs --client claude       # claude | codex | pi | dsh；--only basic,files,write,multistep,resume,thinking,errors,cache（cache 只对 claude 有效）
```

`clients.mjs` 的准备（一次性）：

```sh
cargo build -p aetherhub-connect --example apply_isolated
# Pi 和 DeepSeek Harness 装在 $NEXUS_E2E_TOOLS（默认 /tmp/nx-e2e/tools）下，各一个目录，--ignore-scripts：
mkdir -p /tmp/nx-e2e/tools/pi /tmp/nx-e2e/tools/dsh
(cd /tmp/nx-e2e/tools/pi  && npm init -y >/dev/null && npm install --ignore-scripts @earendil-works/pi-coding-agent@1.4.0)
(cd /tmp/nx-e2e/tools/dsh && npm init -y >/dev/null && npm install --ignore-scripts @deepseek-ai/dsh)
```

已知、有意不测的（不是遗漏）：

- `max_tokens` / `stop_sequences` 在 Kiro 通路上被忽略（`wire.mjs` 里标成已知行为）。
- Codex 经系统代理（Clash 之类）访问回环地址会 502，需要 `NO_PROXY`；脚本已经加了，客户端自己跑时要自己加。
- DeepSeek Harness 的 headless 模式没有续聊，`resume` 场景对它跳过。

## Mesh：mesh.mjs

使用方是另一台机器（比如一台云服务器）上的 `mesh_node`——一个只当使用方的最小 Mesh 节点
（`crates/aetherhub-mesh/examples/mesh_node.rs`，用的就是产品的 `MeshService`）。脚本在本机通过 ssh 驱动它。

### 准备

1. 交叉编译并放到那台机器上（目录权限 700）：

   ```sh
   cargo zigbuild --release -p aetherhub-mesh --example mesh_node --target x86_64-unknown-linux-musl
   scp target/x86_64-unknown-linux-musl/release/examples/mesh_node  USER@HOST:aetherhub-mesh-test/
   ```

2. 出借方（本机应用）：打开 Mesh、角色选出借方、给 kiro 通道点「出借」，点「生成配对码」。
3. **配对，并核对指纹**（配对码只管一次，用完即废）：

   ```sh
   ssh USER@HOST 'cd aetherhub-mesh-test && ./mesh_node --state node.json pair NX-XXXX-XXXX-XXXX-XXXX'
   ```

   配对成功会打印出借方的指纹。**不要只信那台机器上打印的东西**：用出借方的公钥在本机独立算一遍，和应用里显示的比：

   ```sh
   cargo run -q -p aetherhub-mesh --example mesh_node -- --state /tmp/fp.json fingerprint <出借方公钥的十六进制>
   ```

   三处（使用方打印的、本机算的、出借方应用里显示的）一致才算数。

### 运行

```sh
export NEXUS_E2E_MESH_HOST=USER@HOST
node scripts/e2e/mesh.mjs                    # basic, models, depth, limits, security, errors, ledger, soak
node scripts/e2e/mesh.mjs --fast             # 模型覆盖只测每个系列的代表
node scripts/e2e/mesh.mjs --only recover     # 出借方应用重启期间跑：量隧道多久自己恢复
node scripts/e2e/mesh.mjs --only revoked     # 出借方在应用里点了「撤销授权」之后跑：必须被拒
node scripts/e2e/mesh.mjs --cleanup          # 删掉本脚本在那台机器上建的临时身份
```

只会在那台机器的 `~/aetherhub-mesh-test/`（`NEXUS_E2E_MESH_DIR` 可改）里读写：`mesh_node`、`node.json`，以及
`security` 场景临时建的 `stranger.json`（没被授权的陌生身份）和 `ghost.json`（指向不存在的出借方）。
`NEXUS_E2E_MESH_USED_CODE` 可选：给一个已经用过的配对码，「配对码」场景会多验一次「用过的码配不上」。

### 覆盖

| 组 | 场景 |
|---|---|
| basic | 已配对且在线；一问一答；长回复是流式到达（增量帧个数，不看耗时）；中日文、emoji、组合字符一字不差 |
| models | 出借方开放的**每个**模型各一次（清单取自 `mesh_node models`，不在脚本里写死） |
| depth | 工具调用与往返；Anthropic 写法的请求体；思考模型；system + 多轮；看图；工具结果里带图；6 万字请求体（跨过 48 KB 分片）；600 行长输出 |
| limits | 并发上限（超出被立即拒绝、其余正常）；被拒的不占名额；没开放的通道 → `CHANNEL_DENIED`；没开放的模型 → `FORBIDDEN` 且不去调上游；`kiro/…` 前缀 |
| security | 没被授权的设备 → `UNAUTHORIZED`；指向不存在的出借方 → 明确报错不挂起；超过 32 MB 的请求体在使用方本地就拒绝；乱写 / 没发过 / 用过的配对码 |
| errors | 请求体不合法；图片数据损坏。都要求「明确报错、不挂起」 |
| ledger | 出借的请求在出借方的账本里有没有记录（只记录观察，不算通过或失败） |
| soak | 持续小负载（并发 2，等于出借方上限），看成功率和延迟分位 |
| recover | 出借方重启后隧道自己恢复；记录中断时长和使用方看到的报错 |
| revoked | 撤销授权后再调用必须被拒 |

没有在线上验的：重放（`REPLAY`）、时钟偏差（`CLOCK_SKEW`）、密文被改动 / 截断。这些在
`crates/aetherhub-mesh` 的单元测试里用可控的时钟和被篡改的密文覆盖（`a_captured_request_cannot_be_replayed` 等），
在真实网络上伪造它们要么需要改系统时钟，要么需要站在协调服务器的位置上。
