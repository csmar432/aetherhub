# 变更记录

本文件记录每个版本之间用户能感知到的变化。格式参照
[Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/)，版本号遵循
[语义化版本](https://semver.org/lang/zh-CN/)。

分节用「新增 / 变更 / 修复 / 移除 / 安全」。只影响仓库内部的重构与测试不单列。

## [未发布]

## [0.14.1] — 2026-12-26

### 灵枢 UI 视觉精修与工作流全绿加固

- **曜石灵枢 / 青瓷灵枢全站材质与层级统一**：
  - 品牌菱形核点（`Mark`）随亮/暗双主题 `--accent` 自适应高对比度着色；
  - 统一暗色卡片顶边 `1px` 微发光受光面（`--card-highlight`）与亮色轻柔纸感投影（`--lift-1`）至概览 KPI 状态带、实时通道健康卡、通道卡、子密钥账本、网关选号、模型分配与模型广场，侧栏网关底座运行态新增微青呼吸边框；
  - 全面清理导入审计等组件中写死的暗色十六进制色值，100% 对齐 `tokens.css` 语义变量。
- **核心页面排布重构与降噪**：
  - **接入页（`12` 款本地客户端 + 其他/SDK）**：「扫码接入」与「刷新」统一归口至顶栏网关状态区，客户端选择条重构为内嵌矩阵槽（`.cstrip-dock`）自适应等宽排布，并在页签实时展示已接入客户端计数，彻底消除多行末尾悬空按钮；
  - **账号页（`22` 品牌导航栏 + 号池操作区）**：左侧品牌栏升级为与主侧栏同源的「钛金键帽 + 左侧 `2px` 星轨青指示条」选中态并拓宽至 `208px`；号池顶栏按「入池登录/同步 ｜ 运维巡检（刷新额度 / 每日签到）」竖向发丝线分组，移除空号池下方重复的引导按钮框；「添加供应商」弹窗 `17` 家内置预设升级为规整的快速预设矩阵槽；
  - **分发子密钥与本地备份**：子密钥新建/编辑弹窗重排为对称 `2×2` 限额栅格，列表上方新增 4 格账本概览带（签发数 / 启用数 / 今日 UTC 消耗 / 待结清累计）与额度微进度条；「设置 → 本地备份」顶栏统一为 `.ti-key` 钛金键帽体系。
- **GitHub Actions 四大流水线全绿加固**：
  - `release.yml` macOS 双架构打包升级至高可用 Apple Silicon `macos-latest`（交叉编译 `universal-apple-darwin`），彻底解决旧版 `macos-15-intel` 托管队列枯竭超时；全工作流启用 Node 24 原生运行时消除弃用告警。

## [0.14.0] — 2026-12-25

### 新增渠道、多模态协议与商业级治理（36 路对抗式拓展与完备化）

- **新增两大内置编程协议号池（内置号池扩充至 14 条，全栈共 22 条通道体系）+ 4 大 API 预设**：
  - **阿里云百炼 Coding Plan 号池（`bailian-coding/`）**：原生识别 `sk-sp-...` 编程套餐专用 Key 与 `coding.dashscope.aliyuncs.com` / `coding-intl.dashscope.aliyuncs.com` 国内/国际双区端点，自动注入编程工具 `User-Agent` 门禁头，支持本机 `~/.claude/settings.json` 与 `~/.qwen/` 无损收割（自动排除本机回环防自采）及 `{"env":{...}}` 配置包直导。
  - **OpenCode Zen 号池（`opencode-zen/`）**：支持 `~/.local/share/opencode/auth.json` 本机收割雷达一键同步、**「启用 Zen 免费公共池」**（`public` 零门槛解锁免费编程模型）、`oc_sk_...` 多号接力与隔离无痕 WebView 登录。
  - **新增 4 大 API 批量速导预设**：新增 **Together AI**、**Fireworks AI**、**Perplexity Sonar**（实时联网搜索增强模型 `sonar-pro` / `sonar-reasoning-pro`）与 **腾讯混元**。
- **新增多模态语音与 RAG 重排网关协议**：
  - 原生挂载 `POST /v1/rerank`（及 `/rerank`、`/client/{client}/v1/rerank`）重排透传；
  - 原生挂载 `POST /v1/audio/transcriptions`（二进制安全 Multipart 语音转写 STT 透传，支持非 UTF-8 原始音频流自动提取与改写目标 `model`）与 `POST /v1/audio/speech`（流式二进制语音合成 TTS 透传），全链路纳入 Sub-Key 配额/ACL 与请求日志审计。
- **新增三大主流本地 AI 编程 Agent 一键备份接入（一键接入客户端扩充至 12 款）**：
  - 新增 **Factory Droid CLI**（`~/.factory/settings.json` `customModels` 无损合并）、**Aider CLI**（`~/.aider.conf.yml` YAML 无损合并）与 **Block Goose CLI**（`~/.config/goose/config.yaml` + `.env` 跨平台无损合并），并在「其他客户端」新增 **Continue IDE**（`~/.continue/config.yaml`）一键配置片段。
- **分发子密钥（Sub-Keys）商业级细粒度管控**：
  - 新增 **允许模型白名单（`allowed_models`）**：支持精确匹配与 `*` 通配符（如 `*-free`、`deepseek-*`、`qwen3-*`），覆盖全部对话、多模态、向量、重排、Cursor Agent/Mock RPC 并在 `/v1/models`、`/v1beta/models` 与 Cursor 模型目录自动过滤；
  - 新增 **每日自动重置预算（`daily_quota_micros`）**：按 UTC 自然日零点自动清零当日消耗额度，支持 SQLite v28 无损迁移与实时进度展示。
- **跨设备加密迁移保险箱（`.aetherhub-vault`）**：
  - 「设置 → 高级 → 本地备份」新增 **加密导出 / 解密还原保险箱**，基于 `ring` PBKDF2-HMAC-SHA256（210,000 次迭代）+ AES-256-GCM（`AEHV1` AAD 头部认证 + `Zeroizing` 内存擦除 + `PRAGMA integrity_check` 还原前校验 + `pre-restore` 安全回退快照），可安全通过聊天软件或云盘跨 Mac / Windows / Linux 迁移全量号池与配置。

### 对抗式红队修复与三端 CI 加固

- 修复 `aetherhub-zcode` 单测在 Windows Winsock 下未读完请求头即关闭连接触发 `TCP RST` 的跨平台竞态，清理残余旧版 `Grok Build` 提示文案，并新增第五波全栈本地 Mock 仿真测试（`sim_wave5_bailian_coding_opencode_zen_subkey_model_acl_daily_quota_rerank_and_audio`）。

## [0.13.0] — 2026-12-25

### 新增渠道与核心功能（47 路对抗式拓展与完备化）

- **新增两大高频内置协议号池（内置号池扩充至 12 条，全栈共 20 条通道体系）**：
  - **通义 Qwen Code 号池（`qwen-code/`）**：完整支持 `~/.qwen/oauth_creds.json` 本机收割雷达一键同步、OAuth 2.0 Device Code + PKCE S256 扫码授权登录、自动 `refresh_token` 续期、SSRF 白名单加固的 `resource_url` 动态路由与 `X-DashScope-AuthType: qwen-oauth` 原生请求头。
  - **心流 iFlow 号池（`iflow/`）**：完整支持 `~/.iflow/settings.json` 与 `~/.iflow/oauth_creds.json` 本机收割雷达一键同步、隔离无痕 WebView 登录捕获、`BXAuth` 会话自动换取/刷新短期 API Key（保留伴随 WAF Cookie）、多格式（JSON / Cookie / Netscape / `sk-...`）粘贴导入与每账号独立 `session-id` 隔离。
- **扩充 6 大高性价比 API 批量速导预设**：新增 **xAI Grok**、**Cerebras**（2000+ tok/s 免费极速层）、**Mistral / Codestral**、**无问芯穹 Infini-AI**、**阶跃星辰 StepFun** 与 **本地 LM Studio**，均支持多行一键批量速导。
- **新增网关第 4 种原生入站协议 —— Google Gemini `/v1beta` + `/v1/embeddings` 向量透传**：
  - 原生挂载 `GET /v1beta/models` 与 `POST /v1beta/models/{model}:{generateContent|streamGenerateContent|countTokens}`（同时支持根路径与 `/client/{client}/v1beta/...`），原生兼容 `x-goog-api-key` 请求头与 `?key=` 查询参数鉴权（日志全程脱敏）。
  - 完整双向转换 `systemInstruction`、多模态 `inlineData` 图片、`thinkingConfig` / `thought: true` 思考块、`functionDeclarations` / `functionCall` / `functionResponse` 工具调用与 `?alt=sse` 流式帧，可让任何原生 Gemini SDK 客户端跨任意号池调用 Claude / GPT / 豆包 / Qwen / DeepSeek 等模型。
  - 新增 `POST /v1/embeddings`（及 `/embeddings`、`/client/{client}/v1/embeddings`）鉴权向量透传，纳入 Sub-Key 配额/ACL 管控与请求审计日志。
- **新增两大官方 CLI 本地一键接入（备份安全可回滚）与请求排障增强**：
  - 「接入」页新增 **Gemini CLI**（无损合并 `~/.gemini/settings.json` `gemini-api-key` 认证与 `~/.gemini/.env`）与 **Qwen Code CLI**（无损合并 `~/.qwen/settings.json` 与 `~/.qwen/.env`，绝不触碰上游 `~/.qwen/oauth_creds.json` 凭据），以及「其他客户端」原生 **Google Gemini v1beta** 多语言代码片段。
  - 「概览 → 最近请求」详情抽屉新增一键 **复制排障摘要** 与 **复制脱敏 cURL**（自动掩码邮箱并替换为 `<YOUR_GATEWAY_KEY>` 占位符）。

### 对抗式红队修复与跨平台加固

- 修复 `doubao.rs`、`cursor/src/app.rs`、`webview_login.rs`、`grokbot/credential.rs`、`raccoon.rs` 等模块在 Linux / Windows 下的 `#[cfg]` 分支 `clippy -D warnings` 隐患（`needless_return` 等），补齐无头服务端 `aetherhubd`（`rpc.rs`）内置号池增删改的通道状态刷新与 `qwencode_oauth_*` RPC 对齐，并新增第四波全链路本地 Mock 仿真测试（`sim_wave4_qwen_code_iflow_gemini_v1beta_and_embeddings`）。

## [0.12.2] — 2026-12-25

### 新增与体验升级

- **旧版本升级提醒全链路增强**：
  - 启动检测 + 每 6 小时后台巡检，在顶部清晰展示 `v当前版本 → v最新版本` 与真实 Release 更新说明；
  - 后端 `app_check_latest_release` 按「网关代理 → 系统实时代理（macOS/Windows/环境变量）→ 直连」顺序探测 `release.json` / GitHub Releases API / `HEAD /releases/latest`，国内网络环境亦可稳定提示升级；
  - 「设置 → 关于」手动检查更新在无签名 `latest.json` 时平滑回退到 GitHub Release，社区版/旧版不再误报更新器错误。
- **恢复并强化 Grok Bot 客户端登录注入**：
  - Cursor 顶栏新增独立「**Grok Bot 切号**」子页签，账号抽屉同步提供「**Grok Bot 客户端 → 登录这个号**」一键注入，支持客户端装态探测、识别当前登录号、反向导入及安全重启。
- **模型广场重构（只留可联通来源 + 思考档位折叠 + Cursor 模型识别）**：
  - 隐藏不可用/未就绪通道，只保留真正可联通的模型来源；
  - 统一将同一主模型的 `-low` / `-medium` / `-high` / `-xhigh` / `-thinking` / `-tiered` 等推理思考档位折叠至同一张卡片，可点选档位复制与直接「试一下」，且不误拆 `qwen4-max` 等独立型号；
  - 补齐 `Cursor (Grok Bot)` 通道快照输出，Cursor 账号池模型在模型广场正常识别与展示。

### 32 路对抗式全栈安全与稳定性加固

- **订阅与协议底层**：修复 Grok Bot `cursor-machine-id` 加密落盘、Codex WebSocket >16KiB 压缩截断、Antigravity/Kiro UTF-8 字节切片 panic、Antigravity 冷却时长解析、Kiro 无前缀 token 归位、ChatGPT/Claude/Qoder/ZCode 跨平台边界与代理隔离。
- **10 大内置号池与网关路由**：消除豆包跨会话串聊、Kimi Code 401 并发旧票重放、Raccoon 刷新锁序竞争、CatPaw Cookie 大小写重复与 HTML/错误页污写、SSE 流中错误误判成功、WorkBuddy/CodeArts 跨平台 `#[cfg]` 告警与 `outbound.rs` 账号代理串漏。
- **导入守卫、保活、存储与服务端**：消除跨平台同名导入误覆写（冲突自动去重命名）、损坏 JSON 拆行误导入、每日签到 WAF/HTML 假成功与账本并发丢写、WebView 关闭竞态与 Windows 临时目录清理、SQLite 表迁移外键顺序，以及 `aetherhub-server` Sub-Key 游乐场配额/ACL 与 Mesh 权限校验。
- **CI / 发版与品牌一致**：修复跨平台 `clippy -D warnings` 与 manifest 告警、平滑升级 11 项安全传递依赖、优化 `ci.yml` / `release.yml` / `pages.yml`，全站 `site/` 与设置文案清零旧品牌残留。

## [0.12.1] — 2026-12-25

### 修复与安全加固（8 大内置号池全栈深度扫描）

- **Amazon Quick**：收紧裸模型路由匹配（消除误劫持 `gpt-5` / `deepseek-*` / `gemini-*` / `claude-*`）；移除会撞车的租户兜底身份键、保护独立机器码指纹绑定、401 续期前校验 SQLite 最新凭据，并修复 WebSocket 自定义代理认证百分号解码。
- **Trae IDE**：保护 OAuth/桌面端绑定私钥对应的 `(device_id, machine_id)`，切换客户端出口前持久化 `oauth_client_id` 与 `platform_code`，补齐 `reasoning_effort`、`4011`/`4017`/`3004` 并发短重试、`storage.json` 密钥对导入与 `code=1001` 签到续期处理。
- **Loomy**：完整打通微信扫码新号 `need_phone` 内联手机验证码绑定流程（后端 HMAC-SHA1 接口 + 桌面端 IPC + 前端表单），补齐二维码魔数校验、SSE 流中错误嗅探、任务业务码检查与积分汇总。
- **QuWork**：拒绝 HTTP 2xx HTML/错误页假保活与无身份 `.credentials.yaml` 覆盖已有 SQLite 账号；支持多行 `.credentials.yaml` 单号导入并优先保留共存 `llmToken`/`accessToken`/`refreshToken`。
- **商汤小浣熊（Raccoon）**：强化 Loopback OAuth 非空 CSRF `state` 校验；将前端二维码渲染器升级至 **ISO/IEC 18004 V1–V10**（支持最长 271 字节长链接）；统一完整凭证刷新、`X-Org-Code` 请求头、403 / `200003` 自动续期与 5 档推理等级。
- **华为 CodeArts**：强制刷新时优先采纳 SQLite 并发轮换凭据以消除 `STS5.1806` 双刷吊销；非鉴权 401/403 不再误触发 STS 强刷；支持 `002002009` 自动权益注册重试与 `HuaweiCloudSession.json` 导入。
- **Kimi Code**：修复 `.ai` 域名与 `/coding/v1` 路径截断、设备码入库按渠道格式隔离、401 刷新保护与浮点额度解析，并隐藏无实际接口的签到按钮。
- **美团 CatPaw**：凭证格式统一为 `token::uid`（消除 `----` 批量导入分隔符冲突与凭据误存），修复非增量工具调用参数拼接损坏、任意位置 `X-Passport-Token` 与 `extra_cookies` 保留以及 HTTP 200 HTML/错误页保活误判。
- **全渠道公共基础设施**：WebView 哨兵同时合并 `localStorage` 与 `sessionStorage` 并按优先级递归检索；代理分配器额度解析忽略 `5h`/`24h`/`7d` 时间窗口前缀；仓库正式更名为 [`csmar432/aetherhub`](https://github.com/csmar432/aetherhub) 并同步全部更新与下载链接。

## [0.12.0] — 2026-12-24

### 新增

- **全栈 17 大通道体系 + 自定义三协议 API 号池（OpenAI / Anthropic / Gemini）。**
  - **7 大主流订阅通道**：完整整合 **Cursor**（三组独立会话隔离 + 纯 Rust 原生 `Grok Bot` 反代）、**ChatGPT / Codex**（安全冷切号 + 每账号固定 3-UUID 机器码）、**Antigravity（反重力）**、**Claude**、**Kiro**、**Qoder** 与 **ZCode**。
  - **10 大内置福利 / 编码号池**：原生内置 **WorkBuddy / CodeBuddy / CodeBuddy CLI**（支持国内/国际版切换与可选出口面）、**豆包 & 豆包工作（Doubao / Doubao Work）**、**Trae IDE / SOLO**、**华为云 CodeArts**、**Loomy**、**QuWork**、**商汤小浣熊（SenseTime Raccoon）**、**美团 CatPaw**、**Kimi Code** 与 **Amazon Quick**。
  - **自定义 API 通道升级**：支持 OpenAI、Anthropic 与 Gemini 三协议格式，内置 DeepSeek、硅基流动、OpenRouter、智谱、百炼、火山方舟、Kimi 等高性价比渠道预设与多 Key 接力池。
- **隔离无痕 WebView 登录器 + 全栈官方登录流。**
  - 新增桌面端独立沙箱化无痕 WebView 登录会话（Cookie / 存储完全隔离），杜绝与系统浏览器串号。
  - 完整支持官方 OAuth、本地 Loopback 回调、PKCE + DPoP 认证、微信扫码（WeChat QR）与手机短信验证码（SMS）登录。
- **Clash Verge Rev 多端口节点导入 + S/A/B/C/F 节点分级 + 智能线路分配器。**
  - 支持直接导入 Clash Verge Rev 多端口监听代理节点，一键探测真实出口 IP、归属地、机房特征与延迟并评定 **S / A / B / C / F** 质量等级。
  - 新增 **1:1 账号独享固定线路** 与 **低配额溢出自动调度** 分配策略，每账号独立 HTTP 连接池与 Cookie 罐。
- **实时配额监控 & 每日签到保活账本（Live Quota & Daily Check-in Ledger）。**
  - 统一聚合各通道实时额度、余额与重置周期；新增每日签到与保活任务执行账本，支持自动巡检、明细追踪与失败重试。
- **本地客户端雷达升级（支持 WorkBuddy 5.13+ 加密凭据自动解密）。**
  - 本地客户端扫描器新增 **WorkBuddy 5.13+ `$wbEncrypted:1` AES-256-GCM** 本地加密存储自动解密导入，并与 Cursor、Codex、Antigravity、ZCode 等一键探测统一收敛。
- **统一单 Key 多厂商聚合网关 & 同名模型优先级热路由。**
  - 新增可视化同名模型首选 / 兜底优先级编排与同级融合号池，在尚未向客户端输出字节前遇 429 / 额度耗尽 / 5xx / 超时自动跨通道无缝容灾。

### 变更

- **全面更名为 AetherHub（灵枢网关）并完成底层 crate 与打包体系统一。**
  - 全部工作区 crate、桌面应用（`AetherHub.app` / `com.aetherhub.app`）、无头服务端（`aetherhubd`）、发布产物（`AetherHub_0.12.0_macOS_universal.dmg` / `AetherHub_0.12.0_Windows_x64-setup.exe`）、CI 产物与本机签名脚本统一至 `AetherHub` 品牌。
  - 首次启动保持对旧版 SQLite 数据库、账号库与网关配置的零丢失无损自动继承。
- **WorkBuddy / 编码号池稳定性强化。**
  - 引入 JWT `exp` 只读过期守卫、`11140` 错误单号 24h 冷却隔离、`11158` 模型门控、兼容别名路由与 1200s 长思考请求超时保护。

### 移除

- **移除独立 `aetherhub-grok`（`Grok Build`）通道与过时原型文件。**
  - 精简下线已失效的独立 `aetherhub-grok` / `Grok Build` 模块（Grok / Opus 能力统一由 Cursor 号池内置原生 `Grok Bot` 引擎承载），并清理仓库内未被引用的旧版 HTML 原型与生成脚本。

## [0.10.2] — 2026-12-02

### 新增

- **Cursor → Grok Build 双品牌桌面与终端全链路无缝适配。**
  - **跨平台安装与状态库择优**：macOS / Windows / Linux 自动同时探测 `Grok Build` 与 `Cursor` 安装路径（两套并存时按 `product.json` 版本号择新，防止残留旧包遮蔽新装版本），并按 `state.vscdb` 及其 `-wal` 最新写入时间智能择优用户数据目录。
  - **动态协议热切与零改包接管**：进程识别过滤 `Helper` 子进程且仅向运行中的客户端发退出信号；热切动态读取 `urlProtocol`（兼容 `grok-build://` 与 `cursor://`），`--test-backend-url` 零补丁接管同步生成 `cursor` / `grok-build` 双命令垫片并覆盖 `~/.grok-build/extensions`，Remote-SSH 探针与隧道兼容远端 `~/.grok-build-server`。
- **The X Subscription 与旧版套餐双制式识别及混合号池防误扣分流。**
  - 自动区分新制式 **The X Subscription**（按周共享池 + 第三方模型扣预充值积分）与旧版 Cursor 月度双桶（Auto + API + 按需后付费）；网关混合号池在请求 `claude*` / `gemini*` / `gpt*` 等第三方 API 模型时，优先软亲和路由至仍有包月包含 API 额度的旧版账号（避免无谓消耗 X 订阅预充值余额，且纯 X 号池绝不阻断）。
  - 自动配置在识别到 X 订阅时自动跳过无效的月度按需开关，账号抽屉与账单页同步对齐 `grok.com/dashboard/billing` 预充值计费说明。
- **Grok Build 2.0 终端冲突体检与 `grok-4.7-build-fast` 模型支持。**
  - 「接入」页针对 Grok Build TUI 新增 `XAI_API_KEY`、`GROK_CODE_XAI_API_KEY`、`GROK_OIDC_ISSUER`、`~/.grok/auth.json`（及 `$GROK_HOME/auth.json`）交互登录态与 `config.toml` 顶层 `endpoints.models_base_url` 冲突检测。
  - 网关与 Grok 通道目录及计价表收录低延迟主力编码模型 `grok-4.7-build-fast`（及轻量档费率）。

### 变更

- **SpaceXSI 认证对齐、隐私窗口扩展与协议标头跟进。**
  - 兼容 SpaceXSI / xAI OIDC 签发的 UUID 主体与 `<uuid>::<jwt>` 会话形态，静默换票遇到 SpaceXSI SSO 重定向时立即短路并给出明确诊断；OAuth 登录拉起扩展支持 Brave / Chromium 无痕窗口，回落默认浏览器时醒目提醒防范已登录 X / Grok 账号自动串号。
  - Grok CLI 伪装版本升级至 `2.0.5`，桌面 IDE 伪装版本升级至 `3.32.24`（新增 `NEXUS_CURSOR_IDE_VERSION` 环境变量免发版热覆盖）；Sand / CRSR 页对 `3.32+` 重写版独立 `Agents Window` 给出明确提示与直连引导。
- **实时请求流轻量轮询与停机回看。** 新增 `gateway_recent_usage` 接口并为请求流赋予稳定行 `id`，窗口不可见时自动暂停轮询、切回即刷，网关停机后仍可查阅最近持久化的请求流水。

### 修复

- **会话转换错误精准归因。** 改进 `loginDeepCallbackControl` 对 `FRESH_SIGN_IN_REQUIRED` 与 CSRF 校验失败的分类提示，不再笼统报上游未知错误。

## [0.10.1] — 2026-11-30

### 新增

- **跨生态万能 JSON 凭证导入 / 导出（「JSON 一等公民」）。**
  - 「账号」页右上角与 `aetherhubd` Web 管理台新增全局「**JSON 导入 / 导出**」弹窗，同时 `aetherhubd` CLI 新增顶层 `aetherhubd import <file.json | dir/ | ->` 与 `aetherhubd export [--platform ...] [--format nexus|sub2api] [-o <file>]`。
  - **免选平台自动嗅探**：一次兼容原生 `aetherhub-accounts` 整包、`sub2api-data` 备份包、`CLIProxyAPI` 的 `auth-dir/*.json`（含整个目录批量扫入）、本机 `~/.codex/auth.json`、`~/.claude/.credentials.json`、JSON 数组与多行凭证文本，全平台幂等去重。
  - **导完即用（自动建通道）**：导入成功后自动创建或并入对应平台通道并切好默认就绪通道，支持 `aetherhubd export | ssh user@server "aetherhubd import -"` 一行管道无损上云。
- **ChatGPT 原生端到端加密（`Noise_X`）Mesh 共享隧道与单号并发护栏。**
  - 支持将本机 ChatGPT Plus / Pro / Team 订阅通过 `Upgrade: nexus-tunnel/2` 端到端加密出借给远端电脑或云端 `aetherhubd` 节点（协调服务零知识盲中继，所有上游流量从出借方本机真实住宅 IP 发出，不共享单次轮换的 `refresh_token`）。
  - 完整打通 `/backend-api/codex/responses`、`/responses/compact` 与 `/models`，剥离借用方设备头并按出借账号静态身份归一化 `session_id` / `x-codex-turn-state`，内置单号并发信号量与 429 换号接力保护。
- **`aetherhubd` 极简零重启运维工作流与 `aetherhubd test` 流式自检。**
  - 新增 `aetherhubd test [model] [--prompt <text>]` 一行命令真流式探针，自动探测运行中网关与默认就绪通道，实测输出首字延迟（TTFT）与模型回复。
  - `status`、`import`、`export`、`accounts`、`channels`、`subkeys`、`gateway-key --rotate`、`connect`、`mesh` 在 `aetherhubd serve` 运行中均自动通过本机管理 RPC 0ms 热生效，彻底告别改配置重启进程。

### 变更

- **ChatGPT / Claude / Google Antigravity 2026 前沿官方协议栈对齐。**
  - **ChatGPT (Codex)**：升级对齐 `codex-cli/0.118.0` 请求头、粘性会话路由与最新 GPT-5.4 / GPT-6.2 模型目录，修复混合套餐号池丢失高阶模型目录的问题。
  - **Claude**：升级对齐 `claude-code/2.1.88`、`anthropic-beta` 标头集、动态 `cch=` 校验占位与 `x-app: cli` 指纹，消除异构客户端调用时的降智与风控特征。
  - **Google Antigravity**：全面对齐 `antigravity/1.21.6` 单端点 `cloudcode-pa.googleapis.com` `v1internal` 协议栈，补齐 `sessionId`、工具名禁词消毒、思考签名自愈重试、Prompt 安全拒绝免连坐与 Free / Pro 混合档位分流。
- **守护服务默认回环安全绑定。** `aetherhubd service generate / install` 默认绑定 `127.0.0.1` 防止公网裸奔，需对外直连时通过 `--expose` 显式开启 `0.0.0.0`。

### 修复

- **「扫码接入」二维码标准合规重写与局域网直连闭环。** 重写纯前端 ISO/IEC 18004 QR 编码器（补齐 Version 2–6 必选 `5×5` Alignment Pattern、修正 15-bit BCH 格式信息 MSB→LSB 落位与双分块 RS 交织），修复桌面端生产包误编码 `tauri://localhost` 的问题，自动探测局域网 IPv4 并支持一键开启局域网访问（`0.0.0.0`）。
- **ChatGPT 额度展示与旧版协调服务配对兼容。** 修复 ChatGPT 单窗口订阅在同一账号卡内重复渲染两条 7 天用量条的问题；兼容协调服务器对自定义配对码 TTL 的协商降级。

## [0.10.0] — 2026-11-30

### 新增

- **无头服务端 `aetherhubd` 与内嵌 Web 管理控制台（含移动端扫码与 PWA 适配）。**
  - 单二进制集成统一网关、内嵌静态管理台与 CLI，支持 Docker 部署以及 `aetherhubd service` 一键安装/管理 `systemd` 与 `launchd` 守护服务。
  - 「接入」页新增移动端扫码面板与免依赖纯 SVG 二维码，手机或平板扫码即可在浏览器/PWA 中管理网关与使用游乐场。
- **子密钥（Sub-Keys）分发、通道倍率计费与跑付对账单。**
  - 「通道」页拆分为「路由通道 / 分发密钥」双页签：支持创建多把子密钥并分别限制可用通道、总额度上限与每分钟请求数（RPM）。
  - 路由通道支持配置 `0.01x ~ 100x` 自定义费率倍率，实时折算记入微美元账本；支持用子密钥受限登录 Web 管理台自助查账，出借方支持一键结清归零与导出对账单文本。
- **Cursor 双轨 Connect-RPC 网关与跨平台云端直连。**
  - **原生直通轨（Cursor → Cursor）**：通过 `--test-backend-url` 零补丁接管、`aetherhubd cursor connect` CLI 或跨平台免装直连脚本（兼容 macOS / Windows `%APPDATA%` / Linux）直连本地或远端网关；除对话流外完整覆盖模型目录、`@Codebase` 索引、`⌘K`、FastApply、Tab 补全与 MCP 服务号池换票，自动剥离本机占位或子密钥凭证并统一出借号静态设备指纹。
  - **异构 Composer 轨（外部模型 → Cursor Agent）**：在 Cursor 模型列表中动态广播 Nexus 自选通道模型（含思考强度与上下文档位），经 `AgentService/Run` 与 `RunSSE + BidiAppend` 完整驱动本地终端、文件读写编辑、搜索、IDE Lints 诊断、本地 MCP 工具、Plan 模式与子代理多步循环。
- **全平台出站代理贯通与模型目录更新。** 各上游平台的 OAuth 登录、Token 刷新、额度查询与推理请求统一遵循本地出站代理设置；Google Antigravity 补齐 Gemini 4 Carbon 等新模型支持。

### 变更

- **全站钛白视觉统一、导航顺排与零闪烁切页。** 侧栏顶部内置 `⌘K` 快速命令入口，导航按「概览 → 号源与通道 → 接入与使用」顺排；统一亮/暗双主题钛白键帽材质，并为概览、通道、接入、模型、设置及各账号页引入内存快照缓存（SWR），消除切页闪烁。
- **SQLite WAL 读写池与单飞刷新锁。** 本地数据库改为写连接配合只读连接池并发读取，高并发请求下读操作不再被写锁阻塞；同账号并发触发 Token 刷新时自动合并为单次请求。

### 修复

- **子密钥计费与 RPM 限流去重。** 区分 Cursor 认证透传服务与实际消耗模型额度的推理轮次，`AvailableModels`、代码库同步握手及 `RunSSE` 建流不再重复扣减子密钥配额与 RPM。
- **号池选路计数与跨协议消息清洗。** 修复 `RelayLane` 按首选/排除标签选号时可能遗留幽灵 `inflight` 计数的问题；补强 OpenAI / Anthropic / Cursor 跨协议工具调用与历史消息的无损消毒。

## [0.9.3] — 2026-11-12

### 新增

- **本地网关支持配置可选的出站本地代理（HTTP / HTTPS / SOCKS5 / SOCKS5H）。** 在侧栏左下角「本地网关」设置框里可填本地代理地址并一键测连通；保存后热生效、无需重启网关，回环与局域网地址自动直连。Claude 订阅通道在走本地代理的同时完整保留原生 TLS ClientHello 指纹。
- **零改包的 Cursor 原生协议全双工 Mesh 中继出借与一键接管。**
  - 不修改 `Cursor.app` 任何字节（无需 macOS App 管理权限，Cursor 升级不失效），通过 `--test-backend-url` 配合 `GetServerConfig` / `BootstrapStatsig` 控制面无损重写与 `remoteInferenceRoute=always` 远程守护扩展接管对话流。
  - Mesh 新增 `Upgrade: nexus-rpc/2` 与 `SealedStream` 全双工加密字节流，承载 `agent.v1.AgentService/Run` 双向工具流，Broker 全程零知识盲中继；出借方从本机 Cursor 号池取号并按账号静态身份统一重算 `x-cursor-checksum` 等指纹头，防止多人借用触发多机风控。
- **Mesh 多人出借增强。** 支持连续生成多个待确认配对码分别发给多个人；出借方可在「通道权限」中随时为已授权设备勾选新开的通道，使用方点「同步」即可拉取最新通道与模型目录，无需重新配对。

- **接入页新增 Pi 与 DeepSeek Harness 两个客户端，一键接入、测一下、撤销都和别的客户端一样。**
  两者都走 OpenAI Chat 协议，打网关上各自的口（`/client/pi`、`/client/dsh`），按各自的路由选通道和模型。
  - Pi：`~/.pi/agent/models.json` 加一个 `nexus` 供应商，`settings.json` 把启动默认指过去；Pi 自带的
    供应商和登录态不动。带注释的 models.json 不改（改写会丢注释）。
  - DeepSeek Harness：`~/.dsh/profiles/web/cordis.patch.yml`（`dsh web` 用的 profile）的 `llm-pi-ai` 里
    加一个 `nexus` 自定义供应商，并设为新会话的默认模型；口令写进 `~/.dsh/.credentials.yaml` 的
    `NEXUS_API_KEY`，和 dsh 设置页存钥匙的方式一样。补丁层里的注释、`!!js` 表达式和别的供应商一字不动；
    撤销时凭证文件只删我们那一把，接入后在 dsh 里存的别的钥匙不受影响。
  - `PI_CODING_AGENT_DIR` / `DSH_HOME` 会让写入的配置不生效，接入页会提示。
- **API Key 供应商通道可以经 Mesh 出借。** 以前出借钩子只认七条订阅通道，OpenAI / DeepSeek 这类自己的
  Key 出借时报「本地 Provider 不支持该通道」。

- **Mesh 端到端加密：协调服务器只搬运密文，看不到提示词和回复。**
  - 每台设备首次启动生成一对长期密钥，`node_id` 改为公钥的哈希（不再是随机串）。
  - 配对码从 6 位升到 16 位（约 74 位随机，形如 `NX-ABCD-EFGH-JKMN-PQRT`），**用一次就作废**，10 分钟有效。
    它只在两台设备之间使用，协调服务器只见到由它派生的查找编号，看不到码本身。
  - 出借方用配对码派生的密钥给自己的登记信息（公钥、通道、模型、有效期）签名，使用方验签后把出借方公钥
    钉在本地，协调服务器换不掉钥匙；使用方的公钥同样带配对码签名交给出借方，出借方回一个只有它能算出的
    回执。
  - 之后每个请求用 Noise_X 加密给钉住的公钥，回复用另一次 Noise_X 加密回来，并绑定到对应的请求：
    别的请求的回复挪不过来，重放的请求会被识别，被截断的回复报错而不是当成功。
- **出借隧道经 HTTPS 的 443 端口建立。** 出借方向 `https://<协调服务器>/v2/mesh/tunnel` 发 HTTP 协议升级请求
  （`Upgrade: nexus-tunnel/2`），Broker 回 101 后这条连接就是长连接，和配对、中继共用同一个入口：
  整个服务只需要放行 443，能穿过 HTTP 代理和只开 80/443 的网络，Broker 也不再需要证书和私钥。
  客户端用系统根证书校验，私有 CA 用 `NEXUS_EXTRA_CA_FILE`；升级请求只讲 HTTP/1.1。
  想要独立 TCP 端口的部署者仍可设 `AETHERHUB_PORT_TUNNEL`：Broker 自己终结 TLS（`NEXUS_TLS_CERT` / `NEXUS_TLS_KEY`，
  证书文件更新后自动热加载），出借方在配置里填同一个 `tunnel_port`；没配证书时 Broker 拒绝启动，除非显式设
  `NEXUS_ALLOW_PLAINTEXT_TUNNEL=1`（只给本机调试）。明文 `http://` 的协调服务器地址只允许本机回环。
  连不上时界面给出原因：Broker 版本过旧、被限流、或者中间的代理没放行 Upgrade。
- **出借方能看到并撤销已授权的设备。** 「通道」页新增 Mesh 出借面板：隧道状态（是否 TLS，连不上时给出原因）、
  本机指纹、每台已授权设备的指纹 / 可用通道 / 最近使用，一键「撤销授权」，对方下一个请求立即被拒。
  远端节点卡片显示对端公钥指纹和「端到端加密」标记。

- **Cursor 接入补丁适配 Cursor 3.27.x。** 3.27 起 `applyAuthorization` 是原生 `async` 写法（以前是 TypeScript
  转译出的 generator），补丁块相应用 `await fetch`；两种写法都认，安装 / 撤销往返幂等，注入体过 `node --check`。
  版本闸门放宽到 3.27.x（当前适配 3.27.22）以及 3.21.x / 3.19.x，不在名单里仍然拒装而不是装坏。
  网关以 IDE 身份请求时带的客户端版本同步升到 3.27.22（太旧会被 Cursor 回一个和真实原因毫无关系的错误码）。
- **反重力账号可以「切号」到本机的反重力客户端。** 把该账号的凭证写进系统钥匙串（macOS Keychain / Linux
  secret-tool）和客户端本地状态库（`state.vscdb`），再只重启客户端的 language_server 子进程让新账号生效，
  主窗口保持打开；客户端没在运行就直接拉起。账号页能看到本机客户端当前登录的是哪个号。目前以 macOS 为主：
  Windows 上只写本地状态库，不会重启客户端。
- **反重力导入认得更多形态。** 贴进来的 JSON 可以是数组（取第一项）；贴的是 Kiro（Amazon Q）的凭证时直接提示
  去 Kiro 页导入，而不是报一个看不懂的格式错误。

### 变更

- **Mesh：不做本地抢占，出借方靠每通道的并发上限保护自己的号。** 删掉了"本机一用就让外部请求让路"
  的整套逻辑（它要靠猜"本机此刻在不在用"，判不准）以及从没生效的「自留额度」「仅闲置时共享」设置。
  出借时选的 1 / 2 / 4 / 8 路并发现在**每条通道各自生效**（以前只认一个全局的 4，选 1 路也会被打到 4 路）；
  超出的外部请求被拒，错误码 `CONCURRENCY_LIMIT`。
- **通道改成自己建：选一个平台、挑几个号，就是一条通道。** 同一个平台可以建好几条，各用各的号和前缀
  （客户端里写 `前缀/模型名`），一个号也可以同时进几条。以前每个厂商恒有一条通道，开着的号自动进去。
  - 「新建通道」先选平台，再起名字、定前缀、勾号。平台的第一条默认勾上所有能用的号，前缀就是平台名；
    再建一条时只预勾还没进任何通道的号，前缀默认是 `claude-2` 这样，不占平台名。卡片上可以编辑、删除。
  - 账号抽屉里能直接勾这个号进哪几条通道，账号页会提示还有几个号没进任何通道。新加的号不会自动进通道。
    账号的开关只表示暂停（「加入网关」改叫「启用这个号」），暂停的号留在通道里但不接请求。
  - `claude/`、`codex/`、`xai/` 这类平台名照旧认，落到这个平台排在最前的那条通道。删掉的通道、还没建通道的
    平台，请求直接被拒并说明原因，不会改投另一条要花钱的通道。删掉默认通道后也不会自动换一条，通道页会提示
    另设；手上没有通道时建的那一条自动成为默认通道（默认设成 Mesh 的不动）。
  - **升级不迁移老通道。** 升级后通道页是空的，要重新建；指着老通道的默认通道设置和 Mesh 出借一并清掉，
    出借要在新通道上重新开。接入页里各客户端的路由保留，建了同平台的通道就接着用。
- **模型清单去掉过时项、补上新的。** ChatGPT 补上 `gpt-6.1-sol`、`gpt-6.1-terra`，出图只留 `gpt-image-2`
  （去掉 `gpt-image-1` / `1.5`），不再预置 `o1` / `o3` / `o3-mini`；Claude 目录不再展示 `claude-sonnet-4-6`
  （老客户端发它照常能路由）；接入页的默认模型偏好改以 GPT-6.1 / Claude 5 代打头。
- **Mesh 的说法与实现对上了。** 协调服务器现在是**盲中继**：转发密文、保管配对登记、不替任何人执行请求。
  它仍然能看到的是元数据：谁在线、设备名、开放了哪些通道和模型、谁在调谁、请求大小和时间。
  出借方的账号凭证仍然只留本机。README、`docs/MESH.md`、`docs/CLOUD_DEPLOYMENT.md` 已同步。
- **已授权设备支持动态修改通道权限与在线同步。** 出借方之后新开的通道，可以直接在「通道权限」里勾选放给老设备，对方点「同步」就能立即用上，不用重新配对。

- **界面打磨。** 概览的请求筛选换成标签页；Claude 账号卡片去掉了「所属通道」下拉（自定义逻辑通道已删，
  见「移除」）；其余是文案与样式的整理。
- **体验页（聊天 / 绘图 / 视频 / 资产）换成钛白的样子：大面全白，选中的和能点的小东西是一枚浮起来的键帽，不再铺灰底。**
  - 顶部页签去掉灰槽，「资产画廊」改叫「资产」；macOS 上页签条头顶那条 18px 的空带去掉了。
  - 会话列表只留标题，按天分段（今天 / 昨天 / 7 天内 / 30 天内 / 某月），具体时间在悬停提示里；不再显示末条消息、
    错因和会话数。搜索与新建并成一行；还在生成的会话，行尾一颗呼吸的点。
  - 标题行去掉「N 条 · N 张图」；新会话不写「新对话」标题，空态只剩一枚标和一句话。
  - 输入框聚焦不再描品牌色的圈，去掉「本地网关」状态药丸（没就绪时上方横幅会说）；示例固定一行。
    占位文字、横幅、等首字和出图进度的说明都压成一句或去掉。
  - 代码块和预览卡片改白底，报错卡只留一点红。
  - 打开右侧预览时，窗口不到 1680px 宽就先收起会话列表，对话那一列不再被挤到发送键折行；关掉预览就回来。
- **模型页、通道页换成同一套钛白的样子。** 页签、搜索框、键帽、下拉做成三页共用的一套（`framework.css` 的 `.ti-*`）。
  - 模型卡：模型名在前、来源在下一行（以前「同行好友（张工的ubuntu工作站)/gpt…」把模型名挤成省略号）；
    价格四格去掉灰底和英文名目，单位写成数字后面的 `/M`，不再被截成「$1.25 / …」；只有一个档位时不摆 standard 芯片。
    来源筛选去掉绿点和 ☁️，厂商下拉换成键帽样式，只有一个厂商时不显示。
  - 通道卡：名字和路由前缀分两行；两块灰底指标格改成可点的「账号 / 模型」两格；蓝色的「Mesh 远端」「端到端加密」
    「原生直通」徽记撤掉，加密换成一枚锁、延迟一颗绿点；底栏去掉和指标格重复的「账号」键。
    筛选「Mesh 云端」改叫「远端」、「已共享」改叫「出借中」；操作提示改成浮在底部的小条，不再把整页往下推。
  - 出借、接入 Mesh、新建通道三个对话框和「试一下」抽屉的说明都压成一句；试一下的回字面板去掉灰底和绿边。
- **概览也换成钛白的样子。** 状态带、用量、最近请求三块都是白卡一道发丝线，不再垫灰底、套小方框。
  - 状态带：五张小卡并成一张四格的卡（网关 / 可用通道 / 账号 / 模型），和下面重复的「Token 用量」那格去掉；
    网关格里直接开关，右下角一枚齿轮进网关设置，其余三格点了去对应的页。模型那格写对话、图片各几个，
    不再写「多厂商聚合 · 全协议兼容」。
  - 通道那格改叫「可用通道」，只数此刻能接请求的：本地就绪的通道加上接进来的远端节点。以前的「7 / 9」分母是凑的
    （至少写 9），没有远端节点时还会写一句固定的「8 本地 · 1 Mesh 共享」。
  - 用量：一个 tokens 总数，一条分段条拆成输入 / 缓存读取 / 输出，再一行缓存命中、首字、失败率；去掉「(Cache Read)」
    这类英文注和灰框。走势图的刻度改用正文字，各自压在自己那条线上（以前「0」浮在底线上方）。
    筛了某个模型时只摆账本里按模型真有的数（tokens、请求、失败率），构成和首字不按比例估；图仍画全部模型，旁边注明。
  - 最近请求：标题旁的闪电图标和「实时捕获」「N 笔记录」两枚药丸去掉；表头去掉灰底；状态是一颗点加状态码，
    成功的码压淡，出错的才上色。通道写名字（Cursor），失败原因写成「额度用尽」「被限流」这样的短词，
    不再露 `cursor/*`、`quota` 这类代号；没出 token 的行写「—」，不再摆「0 tok / 入 0 · 出 0」。
    列改成 时间 · 状态 · 模型 · 账号 · Tokens · 耗时，窗口不到 1100px 时先收起账号一列（详情里有）。
  - 请求详情：失败原因写在状态那行，失败的请求不再列一串「—」。以前把失败分类当成「请求模式」显示，成功的请求还会写一个
    并不存在的「chat completions」，已去掉。
  - 什么都还没有时，用量那块只留一句话和「开启网关 / 去接入」，最近请求只剩一行淡字，不再两块都写「还没有请求」。

### 修复

- **配对码生成了却没人能用。** 以前注册配对码放在后台任务里、失败被吞掉，界面照样展示一个永远解析不了的码；
  现在等出借隧道握手成功、Broker 确认登记后才给码，否则直接说明原因。启用共享后马上点生成也不再撞上隧道还在建立的窗口。
- **乱填配对码也"配对成功"。** 以前解析失败会凭空造出一个指向本机的假节点，还顺手塞进 `gpt-4o`、`claude-3-7`
  这类占位模型。现在解析不到就报错，并区分"码不存在或已过期""尝试次数过多""连不上协调服务器"。
- **经 Mesh 用远端节点时 agent 的工具调用丢失。** Broker 以前只转正文，`tool_calls` 被丢、thinking 混进正文，
  Claude Code / Codex 经远端节点用不了工具。现在工具调用、thinking 及其签名原样端到端送达
  （超长的工具参数会自动分片）。
- **Mesh 中途出错或断开被当成"成功"。** 出借方报错、没有收尾就断开的连接，以前都会交回一段截断的正常回复；
  现在报 502 并说明原因。出借方拒绝（未授权 / 通道未开放 / 并发已满）也不再用 401 / 403 回给客户端——
  Claude Code 见到 401 会让人 `/login`，而问题其实是 Mesh 授权，统一成 502 并说明如何处理。
- **出借方重连后永久"离线"。** 笔记本休眠唤醒后常见"新连接先建好、旧连接 45 秒后才超时"，旧连接收尾时
  按节点 id 无条件删除，把已接替它的新连接一起删了。现在每条连接带自己的编号，只删自己。
- **Mesh 的用量和耗时是编造的。** 回路写死 `input 50 / output 150`、首字 20ms / 150ms 并标成"已测量"，
  会污染请求账本和概览；`count_tokens` 恒返回 42，Claude Code 靠它估上下文，会以为上下文永远很小而不压缩。
  现在耗时是真实计时，用量按文本估算并如实标成"估算"，`count_tokens` 交回网关本地估算。
- **网关没就绪时被调用，出借方回了一段假的"已成功连通"文本。** 现在明确报错 `NOT_READY`。
- **出借方的授权判断过宽。** 以前什么规则都没开时会按默认平台名单放行 claude / chatgpt / cursor 的任意模型，
  模型名还接受"后缀相同即可"（开放 `sonnet-5` 的人，`my-sonnet-5` 也放得进来）。现在只认出借方亲手开的通道，
  模型名精确匹配。
- **供应商模型 id 自带斜杠时经 Mesh 出借会被误剥。** 例如 `openai/gpt-oss-120b` 变成 `gpt-oss-120b`；
  现在只剥通道自己的前缀。
- **长时间无输出的推理被误判超时。** 消费端总超时 120 秒、Broker 静默 45 秒就断，推理模型的隐藏推理阶段
  经常超过；改为读空闲超时（消费端 300 秒、Broker 240 秒）。
- **隧道被拒时无限快速重连。** 握手被 Broker 拒绝也按 1 秒重试，刷日志并反复占连接；现在连上不足 30 秒就断，
  不重置退避。
- **出借隧道悄悄断链后，界面一直显示「已连接」，别人却调不到这台设备。** 以前客户端只发心跳、不检查有没有收到
  回应：链路被悄悄丢弃（代理换了出口、路由器丢了连接状态）时，往 socket 里写照样成功，要等操作系统几分钟
  甚至二十几分钟才报错，而 Broker 45 秒收不到心跳就把节点当离线了。现在 60 秒没有收到 Broker 的任何帧
  （健康的链路每 15 秒至少有一个 Pong）就判定链路已死，立刻重连，界面写明原因。
- **「已连接」是真的了。** 以前一开启共享就显示已连接，哪怕隧道根本没连上；现在以握手成功为准。
  未测过的延迟不再显示成"0ms"，也不再按延迟猜"LAN 直连 / 加密隧道"。
- **Mesh 出借窗口里 Cursor 不再被塞写死的老模型清单。** 现在按原生协议中继出借全量官方模型。
- **zcode 的 `zhipu_reset_at_ms` 单测不过**：31 天窗口判定放错了层，挪回调用方。

- **会话里工具调用和结果对不上，这个会话从此再也发不出去。** 每家上游都要求「调用后面紧跟它的结果、结果前面一定有它的
  调用」，缺一边整轮 400，之后每一轮都带着这段历史。现在没有结果的调用（被打断的）补一条报错的结果，找不到调用的
  结果改成一段正文，内容不丢；最后一条就是调用时不补（客户端还没来得及执行）。
- **工具结果里带图（截图 / 读图）时模型看不到图。** Anthropic、OpenAI Chat、Responses 三种格式都把图交给模型了。
- **上游回 200 却不是应答，被当成一段空回答收下。** 中转站的登录页、Cloudflare 质询页、空正文现在按 502 交给上层换一家，
  错误里带上网页标题，账本里看得出是哪一种。
- **Codex 额度用完了，这一轮却换不了号。** 透传时开场帧（`response.created` 等）先扣着，等到第一帧真内容再放出去；
  先等来的是失败就整组丢掉、换下一个号重来，客户端只会看见一个干净的开场。上游先吐一个空 delta 再报错也不再算
  「已经出过字」。
- **智谱 / z.ai 的错误被一律当成上游抖动。** 按 JSON 里的业务码分：额度用完（1113、套餐的 5 小时 / 周限额）换号并按它
  说的重置时刻歇着，限流（1302 / 1303）冷却，过载（1305）不罚号，模型不存在（1211）换个能出这个模型的号；流里报的错同样处理。
- **本机网关回的 404 / 405 / 413 是空 body，SDK 里只剩一句「Unknown error」。** 现在按请求方言回标准错误 JSON；
  `/v1/models` 补上 Anthropic SDK 要的分页字段。
- **上游长时间不出字时，中间的代理把连接掐了。** 流里每 15 秒补一行 SSE 注释保活（不带空行，openai-go 一类解析器
  遇到没有 data 的空事件会报 `unexpected end of JSON input`）。
- **上游不认网关背后的号时回 401。** Claude Code 见到 401 会让人 `/login`，游乐场会以为本地网关换了口令；现在统一回 502
  并说清是网关那边的号登录失效，401 只留给网关自己的口令检查。措辞里带 `x-api-key` 的错误对 Claude Code 换成
  「API key」，它不再把供应商的钥匙问题说成「Not logged in」。
- **上下文超长没被识别。** 补上智谱 / z.ai、Kimi、xAI 以及更多中文说法，网关才会按「上下文超长」处理。
- **Gemini 网页版长回答被 120 秒总时限掐断，汉字还会乱码。** 改成「两片之间最多等 120 秒」，换票、开页这类一次性
  请求 30 秒；流按字节攒、按整行解码，一个汉字的三个字节被拆在两片里不再变成乱码。
- **Kiro 导入凭证读不出身份。** 导入的 JSON 里带了邮箱（`email` / `mail` / `user` / `account`）就拿它兜底；社交登录的判定
  不再区分大小写和空白；额度查询遇到 401 / 403 / `AccessDeniedException` 时先刷新一次 token 再重试。
- **Kiro 偶尔回一个「空回答」，Claude Code 空转一轮、批量任务记一次失败。** 上游回 200、流正常收尾，
  却没有正文、思考和工具调用（用量里输出为 0）；实测 `kiro-claude-sonnet-5-thinking` 三五成的请求是这样，
  其余模型没见到。现在网关发现空回答就重发（含第一次最多 5 次，下游看不出），连着 5 次都是空的才报错（HTTP 529，见下面
  那条），不再交一个看起来成功的空结果。出借给 Mesh 的请求走同一条路，一并受益。
- **经 Mesh 用别人出借的模型时，贴的图悄悄丢了。** 使用方发给出借方的请求体只带文字，Claude Code 里贴的截图、
  读图工具返回的图到不了出借方的模型，它对着空气作答，也没有任何报错。现在图跟着各自的消息 / 工具结果一起发。
- **应用长时间 CPU 100%、网关越来越卡，甚至请求 504。** 界面每 5 秒读一次网关状态，每读一次都把全部通道的
  HTTP 客户端重建一遍（约 26 个）；macOS 上每个客户端建立时要同步读一遍系统根证书（100–300 毫秒），
  占着异步工作线程不放，连 `/healthz` 都得不到调度，请求跟着排队。现在状态、模型清单读缓存的只读视图，
  各通道的 HTTP 客户端全进程共用。实测空闲时 CPU 中位数从 100% 降到 0.9%，`/healthz` 最慢从 6 秒降到 0.7 秒。
- **gpt-5.6 系列的回答后面多出一个「...」。** 这几个模型在答案之后会补一个推理事件，正文只是占位的省略号。
  没开思考时它被接在答案后面（「50...」）；开着思考时成了答案后面多出来的一个思考块，Claude Code 的无界面模式
  （`claude -p`）取最后一条，结果就是空串。占位没有信息，现在不再往客户端发；真实的推理文字里的省略号照旧保留。
- **Kiro 的提示词缓存一次都没命中过，每个请求都按全价算。** 网关给每个请求的第一条消息开头写了一行精确到秒的当前时间，
  而 Kiro 的缓存按消息整条匹配（实测：同一条消息里改一行，这条和后面所有的缓存都失效，缓存可以保留约 5 分钟）。
  于是同一个会话里每次请求的开头都不一样，账本里 Kiro haiku 的缓存命中只有 0.5%。现在只写日期（UTC，一天变一次），
  同一个请求不管什么时候构造都一字不差，同一个会话的每一轮才接得上上一轮的缓存。
  拿一个真实的 9 轮 Claude Code 会话原样重放到 Kiro 上量：总额度消耗 0.342 → 0.221（少 35%），
  缓存热起来之后每个请求便宜约 43%，延迟也低一截；模型能看到的信息不变（今天的日期还在，Claude Code 自己的环境信息里也有）。
- **Kiro 某个模型整个回空时，客户端不再收到一个像是网关坏了的 502。** 2026-11-01 下午 `claude-opus-5.5` 在两个 POWER 号上
  都只回空内容（opus-5、opus-4.8、sonnet 都正常），网关重发五次后放弃。现在按官方的「过载」回 HTTP 529 + `Retry-After`
  （流式也一样，第一个字之前就用真实状态回），Claude Code 和各家 SDK 现成就会退避重试；不记成限流冷却，偶发的空回答
  不会把整个号对这个模型封一分钟。
- **出借出去的请求不进请求账本，出借方看不到别人用了多少。** 别的设备借你的号跑的请求花的是你自己的号的额度，
  却从不经过本机网关的入口，「概览」里一行都没有，号的额度莫名其妙往下掉。现在每次出借都记一行（成功、失败都记，
  换号重试的每次尝试各一行），`dialect` 记成 `mesh`，按通道、按账号的合计里都算得上，「最近请求」里也认得出来。
- **Kiro 账本里的缓存命中率是编出来的，真正在发生的命中反而看不见。** Kiro 不报缓存（流里没有 token 用量，
  只有上下文占比和这次花的 credits），旧代码把「系统提示词 + 工具」那一段按字数估成缓存：多轮请求一律记为命中、
  第一轮记为写缓存，所以 gpt-5.6 一类模型显示 80–90%，而 Claude 系列真有的命中在账本里对不上号。
  现在按直接对上游量出来的规则预测（拿每次请求花的 credits 当尺子，haiku-4.5、sonnet-4.5 / 5、opus-4.8 / 5 / 5.5、gpt-5.6 都量过）：
  - Claude：上游只在两种边界上存、读缓存，整个请求的末尾（下一轮把它整个当前缀）和第一条消息之后；
    读的时候，边界之后到请求末尾的「尾部」得够短，超过一个限度就一点也读不到，限度每个型号不一样：
    haiku-4.5 / sonnet-4.5 约 1600 token，sonnet-5 / opus-5 / opus-4.8 约 3000，opus-5.5 约 10000。
    所以对话长一轮、新来的工具结果只有几十个 token 时，上一轮的整个前缀命中（价格是冷请求的 0.4~0.6）；
    新来的结果有几千个 token（读了个大文件）时，多数型号这一轮一点缓存都读不到，下一轮结果又小了才重新接上。
    缓存键里有工具声明，工具一变整条都不命中；空闲约 5 分钟失效，命中一次续一次；账号、模型各算各的，会话号不影响。
  - gpt-5.6：普通的前缀缓存，尾部再长也读到前缀，约便宜 90%，缓存活得久得多（空闲 25 分钟还命中）；
    但按会话号路由，会话号一换就一点也命不中
    （网关给同一个会话每一轮算同一个会话号，所以正常使用不受影响）。
  - 其余模型没量过，不预测，缓存读取写 0。
  前缀有多少 token，对话长一轮时取上一轮上游报的总输入（不靠字符数估：中文一个字符约一个 token，英文代码四五个
  字符才一个，估出来的尾部会差好几倍），其余情况才按字符数摊。命中记为缓存读取，输入总数不变，至少留 1 个 token
  不命中；写缓存不再编。
  上游真的报了缓存数时一概不动。这是预测，不是上游报的数：应用重启后记忆是空的，头一个请求按冷算，
  所以重启后的一小段时间是低估。
- **Kiro 的 gpt-5.6 输入 token 一直少报了 3.6 倍。** Kiro 只告诉网关「上下文用了百分之几」，要乘上窗口才得出 token 数，
  gpt-5.6 一直按 OpenAI 公开的 272k 输入上限乘；而上游 `ListAvailableModels` 给的是 986,000，拿真请求标定
  （同一个号发 8k 和 48k 个 `hello`，两次百分比之差对应 40k token）也是 986,000。所以账本里和返回给客户端的
  gpt-5.6 输入 token 只有实际的 28%。现在改成 986,000；Claude 各型号的窗口（200k / 1M）同样标定过，是对的。
  已经记下的历史行不会回头改。
- **号池里混着免费号时，要 Opus / Sonnet 5 / gpt-5.6 的请求在第一个免费号上就失败了。** Kiro 的免费号只开放 Auto、
  Sonnet 4.5、Haiku 4.5 和几个非 Claude 模型，其余的模型名上游回 400 `INVALID_MODEL_ID`；网关把它当成请求本身的
  问题，不换号，所以号池里明明有开着试用或付费套餐的号，也轮不到它。现在按「这个号出不了这个模型」处理：
  只把（这个号 × 这个模型）冷却六小时，换下一个号重来（和 Cursor 通道里套餐不含模型的处理一样）；
  这个号的 Haiku / Sonnet 4.5 照常用。每个号都不行时，客户端拿到的仍是 400 和上游的原话。
- **概览里 Cursor、Antigravity、ChatGPT 通道的缓存命中率显示偏低，今日 token 总数还多算了一份缓存。** 账本里
  「输入」一列有的通道记含缓存的总输入（这三家是 OpenAI 口径），有的只记没命中缓存的部分（Kiro、智谱），而概览按
  「输入 + 缓存读 + 输出」加总、按「缓存读 / (缓存读 + 输入)」算命中率，默认的是后一种口径。含缓存的那几家缓存被
  算了两遍：Antigravity 的 44 个请求命中率显示 41%，真实是 70%。现在写账本之前统一换成没命中的那部分
  （口径没声明的原样写，不猜）。已经记下的历史行不回头改，所以这几个通道的旧数字仍然偏低。
### 安全

- **Mesh 流量对协调服务器不可读。** 见「新增」。以前 Broker 在内存里解析明文请求、再转给出借方，运营者
  和能拿下这台机器的人都能看到所有对话；现在它只有密文，也换不掉任何一方的公钥。
- **协调服务器无权调用出借方的通道。** 出借方不再执行 Broker 发来的明文调用或出站连接请求，只执行经授权设备
  公钥认证的密文请求。授权按设备公钥，出借方随时可以撤销。以前任何拿到 Broker 令牌的人、以及 Broker 自己，
  都能让出借方替他调用订阅。
- **冒用别人的 `node_id` 连不上隧道。** 握手时 Broker 出一道题，出借方必须用 `node_id` 对应的私钥回答；
  `node_id` 必须是公钥的哈希。以前知道某个出借节点的 id 就能顶掉它的连接。
- **Broker 部署支持 docker，且带自动回滚。** `deploy/deploy-broker.sh -m docker` 在服务器上构建新镜像，旧容器
  停下并保留为 `<名字>-prev`，新容器依次通过容器内健康检查、经反向代理的 HTTPS 与隧道升级检查才算成功，
  任何一步失败都恢复旧容器。容器以非 root、只读根文件系统、去掉全部 Linux 能力运行；systemd 部署同样改为临时的
  非特权用户。`scripts/test-deploy.sh` 与 `scripts/test-deploy-docker.sh` 在本机沙箱里演练这些流程；
  `cargo run -p aetherhub-mesh --example broker_smoke -- <地址>` 对真实 Broker 做不依赖账号的端到端验收。
- **Broker 部署默认收紧。** HTTP 默认只绑 `127.0.0.1`（由 Caddy 反代）；`X-Forwarded-For` 只在直连方是本机
  反代时才信（否则外部能伪造它逃过频控）；中继有单次请求大小上限、每节点并发上限和每来源频控；
  旧的明文接口一律回 426 并说明原因，绝不静默降级。
- 删除了 `/market` 与会返回编造节点的接口，`/health` 不再声称 `zero_knowledge`。

> **升级须知**
> 1. **先升级 Broker**，再升级客户端。新客户端连旧 Broker 会明确提示「协调服务器版本过旧」；旧客户端连新
>    Broker 会收到 426 与升级说明。Broker 只需要放行 443（不再需要 8791 和证书），部署步骤见
>    `docs/CLOUD_DEPLOYMENT.md`；已有环境文件里残留的 `NEXUS_HTTP_BIND=0.0.0.0` 与没有证书的 `AETHERHUB_PORT_TUNNEL`
>    会被部署脚本清理。
> 2. **所有旧配对作废，需要重做一次。** 旧配对没有设备公钥，请求无法加密给它们；升级后这些条目会被移除。
> 3. 升级后每台设备的 `node_id` 会变成公钥的哈希，出借方需要重新生成配对码、使用方重新输入。
> 4. 设备私钥保存在本机数据库里（和账号凭证同一个文件、同样的保护），不会进入日志或界面。

### 移除

- 删掉从未接入界面的 Mesh 页（`MeshPage`，里面还有写死的"今日借用 12 次"）和"自定义逻辑通道"
  （只存在浏览器本地存储里、网关从不读取的假功能），以及相应的「市场」接口与命令。
- Kiro 下线了 `claude-sonnet-4`（2026-11-01 实测上游回 `INVALID_MODEL_ID`），模型表里去掉 `kiro-claude-sonnet-4`；
  `claude-sonnet-4`、`claude-3-sonnet` 这些旧写法改指向 `claude-sonnet-4.5`，和 3.x 的别名一个做法。
  出借方和使用方各自保存着配对 / 出借时的模型清单，里面可能还留着旧名字，调用它会落到 sonnet-4.5。

## [0.9.2] — 2026-10-29

### 安全

- **网页不能再借道本机网关调用 Cursor。** `/cursor/*` 以前把任何来源都回成「允许跨域」，浏览器里
  随便一个网页都能带着本机 Cursor 账号的 token、或花网关里的付费通道发请求。现在只放行 Cursor
  自己、Nexus 界面和不带来源的本机进程；陌生来源和浏览器标了跨站的请求一律 403。
- **Cursor 接管不再绕过用户确认执行命令。** 命令在 Cursor 里失败、或被用户拒绝后，网关以前会在
  自己进程里用 `sh -c` 再跑一遍；子代理的命令也直接在网关里执行。两者都已去掉：命令只经 Cursor 执行，
  子代理只能读和搜。`file_search` 的参数加了 shell 转义，路径也一律写成 `./…`：既拼不出第二条
  命令，也不会被 GNU `find` 当成 `-delete` 这类选项。
- **TLS 相关依赖升到补丁版**：`rustls` 0.23.46、`rustls-webpki` 0.103.16、`webpki-root-certs`
  1.0.11、`quinn-proto` 0.11.19、`zstd-sys` 2.1.2，修掉证书校验可能接受已不受信的中间证书、
  调试输出泄露会话密钥等公告（RUSTSEC-2026-0382 / 0383 / 0346 / 0340 / 0410）。

### 修复

- **错误回给客户端的方式与官方一致，Claude Code / Codex 能正确退避和压缩上下文。** 流式请求在
  出第一个字之前遇到短时限流、上游过载或请求错误，现在回真实的 429 / 529 / 400（限流带
  `Retry-After`），而不是 200 加流内错误；长时间等待、鉴权和配置问题仍在流内报，避免客户端重试风暴。
  Codex 的上下文超长照旧在流内以 `response.failed` 报，那是它找 `context_length_exceeded` 的地方。
  Anthropic 方言补齐 `overloaded_error`、`billing_error`、`timeout_error`，上下文超长以
  `prompt is too long` 开头；OpenAI 方言的错误 `code` 改成字符串，Codex 不再解析失败。
- **号池里的号都只是在冷却时，回 429 和最早恢复的时间，不再是 503。** 上游给的 `Retry-After`、
  `retry-after-ms` 和 Anthropic 限流重置头会被读出来，冷却多久按上游说的来。Anthropic 529 过载不再
  算成号的问题去冷却换号。
- **上游流 5 分钟没有任何数据就断开报错**，不再一直挂着。
- **Codex 并行工具调用桥接到其他通道时不再被上游拒绝**：同一轮的多个 `function_call` 合成一条
  助手消息。ChatGPT 上游在流中途失败时把原始 `response.failed` 交给 Codex；流没有正常收尾也按错误
  处理，不再当成完整回答。
- **Antigravity**：403 按号的问题处理，400 / 422 不再怪到号上；流内错误、`MALFORMED_FUNCTION_CALL`
  和空回复如实报错；最后一帧没换行也不丢；输出 token 计入思考部分；工具结果缺函数名时按调用补上。
  换票遇到网络抖动或 5xx 不再要求重新登录，旧 token 没过期就接着用。
- **Kiro**：`</thinking>` 后只跟一个换行、或空行里只有空格，也能正确收束思考，回答不再整段算成
  思考；异常帧保留类型和原文；上下文超长按超长报，Claude Code 会自动压缩；限流、配额、过期、
  无权限分别归类；查 profile 失败后 10 分钟内不再每个请求都重试。
- **Claude**：换票只有明确被拒（400 / 401 / `invalid_grant`）才要求重新登录，临时失败在宽限期内
  沿用旧 token；OAuth 模式保留 Anthropic 服务端工具（如 web search）且不改名；`cache_control`
  断点超过 4 个时裁到 4 个，不再被 400；Console API Key 模式请求 1M 上下文时带上对应 beta。
  `count_tokens` 失败时回落到本地估算。
- **Cursor 接管**：按片段编辑先经 Cursor 读回工作区里的真文件，只替换唯一一处；以前读不到就把片段
  当整份文件写回去，一次编辑抹掉整个文件。命令失败时 stdout 也交给模型（测试、编译的报错多在
  stdout）。Windows 上的文件名搜索改用 Cursor 的目录树，不再调用 `find`。Cursor 走 HTTP/1.1
  （RunSSE）时按路径直接建立下行通道，不再靠解析首帧来猜，猜错的请求会被转给官方。没带请求号的
  并发会话各用各的，不再串轮。会话缓存有了上限（64 段、24 小时），请求体上限 64 MB。
- **ChatGPT 通道桥接给 Claude Code 时，上下文不再被算成两倍。** ChatGPT（Responses）上游报的
  `input_tokens` 已含缓存读；网关此前没给用量标口径，翻成 Anthropic 时把缓存又加了一遍，Claude Code
  按三项相加判断上下文占用，于是没到一半就自动压缩。现在 Anthropic 口径只报未命中缓存的部分
  （与 Cursor / Antigravity 通道一致），OpenAI 口径仍报含缓存的总数。
- **客户端中途断开时，上游这一轮立刻停下，不再空耗订阅额度。** 以前在 Claude Code / Codex 里按下
  Esc、或连接被掐断后，转发任务仍会把上游这一轮跑完（最长可达半小时），既吃掉 5 小时 / 周的额度窗口，
  重试还会和它叠在一起。现在客户端一断开就丢弃转发、关闭上游连接；`/v1/*` 的流式通道和 Cursor
  接管（在 Cursor 里点 Stop）都适用。断开时正在进行的换票不受影响，新 token 照样换完并存下。
- **几处客户端可控输入不再触发崩溃。** 带非 ASCII 字符的模型名（ChatGPT/Codex 通道）或
  `metadata.user_id`（Kiro 通道）在旧代码里会按字节切在多字节字符中间导致 panic、把流掐断；
  现在按字符边界安全处理。

### 变更

- **接入页、网关页和 Cursor 接管的文案更克制。** 去掉「双轨路由 / 算力 / 零协议损耗」这类说法，
  改成直说结果。Mesh 出借页不再写「20% 自用保护」：这条规则没有实现过；现在写的是实际生效的
  「本机在用网关时暂停出借」。
- 状态还没读到时，Cursor 接管用的端口回落值从 15721 改为网关默认的 8787。

## [0.9.1] — 2026-10-23

### 修复

- **修复 Mesh 共享节点接入与路由穿透问题**：
  - 修复「接入」页在校验 Mesh 远端节点模型时遗漏上下文、误判为裸模型回退至 Cursor 墓碑通道的问题，彻底解除接入配置保存按钮的死锁。
  - 优化网关层核心解析逻辑（`ChannelRegistry::resolve`）：针对明确指向 Mesh 节点的模型请求优先放行直通，避免被全局默认通道停用熔断误杀。
  - 全面支持 Mesh 节点设备名在空格与连字符 (`-`) 形式下的双向兼容与前缀识别，其他接入用户无需手动拼接 `mesh/` 根前缀即可一键接入并连通测试。

### 新增

- **全面支持 Google 反重力 (Google Antigravity / AGY) 生产级接入。**
  - **全链路账号管理**：支持 Google OAuth 2.0 PKCE 浏览器一键授权（本地 51121 端口回跳）、完整 URL 回贴降级、以 `1//` 开头的原生 Refresh Token 导入、第三方 JSON 配置解析以及本机已登录环境 (`~/.gemini/antigravity`) 自动扫描。
  - **凭证安全与并发防踩踏**：内置 Single-Flight 异步续期互斥锁 (`refresh_lock`) 与提前 5 分钟换票机制，杜绝并发请求导致的 Google 400 `invalid_grant` 废号问题；凭证加密落盘 SQLite `secrets` 表，IPC 边界零明文外泄。
  - **网关通道与模型家族映射**：接入 `antigravity` 网关通道与 `agy/`、`google/` 前缀别名，支持 `gemini-3.1-pro`、`gemini-3.8-flash`、`gemini-2.5-pro`、`claude-3-7-sonnet` 等模型。
  - **确定性缓存保持**：实现基于首轮对话哈希的确定性 Session ID 派生 (`derive_session_id`)，强力保护 Google 服务端 Prompt Caching / KV-Cache 命中率，大幅优化首字延迟与额度消耗。
  - **完整协议中转**：支持多轮对话上下文、顶层 `systemInstruction`、双向工具调用 (Function Calling / Tool Use / JSON 智能反序列化)、原生 `thought: true` 与流式 `<thinking>` XML 标签状态机双重剥离。
  - **GCP 租户自动探测与额度接力**：自动调用 `loadCodeAssist` 探测绑定的 GCP Project ID 与套餐 Tier；并在触发 HTTP 429 配额耗尽时严格遵循「额度接力，不是负载均衡」自动无感切号。
  - **精雕桌面端卡片体验**：桌面端上线专属 Google Antigravity 账号管理网格卡片 (`AntigravityAccountCard`)，清晰展示 GCP 项目 ID、Token 有效倒计时、模型特性胶囊与一键健康/配额刷新。

## [0.9.0] — 2026-10-01

### 变更

- **Cursor 标准对话中转暂时停用，不再拿整池账号反复撞无法承载标准请求的 Stream。** 2026-10-01
  对 16 个 session、4 个 `crsr_` 兑换票和 fresh `grok_bot` 做了真实矩阵，并重跑私有版最后成功的
  H1/H2 极简探针：外部无状态请求都在首帧前被拒，`RunInference` 也明确未给账号开放。官方
  `sendPrompt + SSE` 对新鲜唯一短语确实返回成功，user/reply 也共用同一 requestId；进一步取证却确认
  当前 agent 全是 `harness=temporal`，消息直接 signal 到云端 `grokBotTurnWorkflow`，没有进入 pod host
  的 `InferenceService/Stream`。显式请求创建临时 BOX agent 也被服务强制成 Temporal，探针随后成功删除。
  因此官方 Agent 成功不能再当作本地 Stream 成功证据，更不能冒充 OpenAI / Anthropic 标准接口。
  生产网关把 Cursor 保留成可寻址的墓碑通道：旧默认设置和 `cursor/…` 路由不迁移、不静默改投别家；
  非流式请求在取号前返回 HTTP 503，流式请求以 HTTP 200 建立 SSE 后返回 `code=503` 的方言错误帧
  并完整终结。对话模型从目录隐藏，号池也不会再被错误标成逐号失效。账号管理、切号和 CRSR 不受影响；
  底层协议与真机探针保留。

- **Cursor/Sand 探针跟上当前 0.65 runtime 与 3.21.13 wire schema。** 客户端版本不再停在 0.44；
  `InferenceStreamRequest` 补齐 parent/root request、subagent、compaction、turn unit、originating flow、
  routing reason 等 tags 13–21，core message 补齐 summary/clear/fallback tags 13–15。

- **Cursor 低层协议保留上游思考凭据并在工具循环里回传。** 以前完成结果里只有正文哈希占位，
  客户端带回来的思考块也不往上游送；现在流内及时给出的真签名和加密思考会转给客户端，完成时
  才补到的凭据留在完成结果里。客户端带回来的再按 Cursor 官方客户端的做法放进
  `reasoning_parts`。只回放当前这一轮、只回放带签名或密文的，换模型、换通道之后的旧签名
  不会被送上去。生产 Cursor 标准聊天仍由本版本的墓碑通道拦截，这套低层实现留给复测恢复。

### 修复

- **Cursor 墓碑默认通道不再被同名 API Key 供应商抢占。** 默认仍保存为 Cursor 时，裸模型也先命中
  平台级墓碑；只有显式 `provider/…` 才会绕开它，避免上下文静默外送和意外计费。短路仍发生在取号前。
- **Sand Direct 升到 0.65 后不再被旧凭证文件里的 `clientVersion=0.44.0` 拉回旧身份。** 当前注入块固定
  使用与自身版本一致的 0.65 headers；旧 0.44 Box/Direct 完整块仍可原位迁移并被任一模式卸载。
- **Claude Code 走 Cursor 通道时上下文占用不再被算成两倍。** Cursor 报的输入 token 已经含缓存读写，
  原样写进 Anthropic 的 `input_tokens` 后，Claude Code 再加一遍缓存，上下文没到一半就自动压缩。
  现在 Anthropic 方言只报没命中缓存的那部分；OpenAI 两种方言照旧报总数。账本记的数不变。
- **工具结果里的图片走 Cursor 通道时不再被丢掉。** 截图、读图这类工具返回的图按官方客户端的形状
  放进 `experimental_content`，跟着各自的结果走，正文照旧带上。
- **Kiro 通道终于真的出字。** 2026-10-01 用本机 KIRO POWER 订阅对真上游逐条打下来：Amazon Q 把
  eventstream 响应标成 `content-type: application/json`，而网关按 content-type 分流，于是整条流被
  当成 JSON 正文解析——上游一切正常、HTTP 200、不报任何错，客户端一个字都收不到。现在改成看响应体
  的头几个字节（帧以 4 字节大端总长开头，JSON 以 `{` / `[` 开头），content-type 只当提示。顺带修掉
  另一个会吞掉短回答的问题：整段响应落在第一截里时，原来先拉下一截再解析，于是那一截被整段漏掉。
- **Kiro 的工具约束不再只靠模型自觉。** `tool_choice` 仍用提示词转达（Amazon Q 没有这个字段），
  但提示现在贴在当轮消息末尾，不再埋在四千多 token 之前；也不再写成会触发上游隐藏指令防护的
  `[INSTRUCTION: …]`。返回端另有硬边界：`none` 不会从正文 `<invoke>` 恢复调用，指定工具时
  其它工具会被拦截，`required` 只回文本会明确报上游违约且不罚账号。
- **Kiro 的模型清单不再有点下去必报错的选项。** 表里的名字这次是逐个对真上游打过的，上游回
  `INVALID_MODEL_ID` 的三个（`claude-sonnet-4.8`、`claude-fable-5`、`claude-opus-4.1`）去掉了，
  剩下 13 个全部确认可用。上下文窗口和思考能力判定里相应的条目一并清掉。
- **同一个 Kiro 号不会再在号池里占两格。** 旧版把社交登录记在所有 Google / GitHub 号共用的
  `profileArn` 上。用账号管理器切号时 refresh token 会被轮换，于是再导入同一个号时既认不回旧行
  （token 对不上）、旧行又还是可用状态（不该顶掉），结果另起一行：同一个号两格，旧那格带着一把
  过期凭证、邮箱和套餐全空。现在导入前会先拿旧行自己的凭证问一次额度接口、把它改记到真实用户
  名下；若该用户的 canonical 行已经存在，就只迁移用量与缺失的 profile、保留 canonical 凭证并删除
  旧行，同一个人最终只占一格。
- **Kiro 账号页不再在后台偷偷续期。** 打开页面只读本地快照；套餐与额度改为点卡片刷新按钮时
  主动查询，并明确提示 token 临期时可能同时续期。这样从 Kiro Account Manager 切进来的社交号
  不会因为浏览账号页就被 Nexus 轮换 refresh token、把官方 Kiro IDE 的登录态挤掉。
- **Kiro 的 reasoning 档位与环境信息收紧。** OpenAI Chat 的 `reasoning_effort` 和 Responses 的
  `reasoning.effort` 保留原始 low / medium / high / xhigh，`none` 能显式关闭；不再把 high 先换成
  固定 16k、又误降成 medium。出站 `envState` 不再上传 Nexus 进程的绝对 cwd（那既不是调用客户端
  的目录，还会泄露用户名和项目路径），没有可信客户端目录时只发 `.`。
- **Kiro 图片超限不再拿 400 硬撞上游。** 大 GIF 取静态首帧压成 JPEG；解码失败、或压到 256px
  仍超过字段预算的图改成明确的省略说明。小图和可正常压缩的 PNG/JPEG/WebP 行为不变。
- **未签名 Preview 不再混进稳定自动更新。** 两个平台代码签名不齐时，GitHub Release 明确标成
  prerelease、`latest=false`，打包器不生成 `latest.json`；只有签名正式版才成为 Latest 并进入
  应用内更新。预览安装包与 updater 归档仍保留，供手工下载和排障。

### 新增

- **Kiro 有了真上游探针。** `cargo run -p aetherhub-gateway --example kiro_matrix`：`status` 看账号与
  token 有效期、`usage` 看套餐和额度、`profiles` 看企业 profile、`models` 把模型表逐个打一遍、
  `import` 复现「库里已有共用 ARN 旧行」再导入、`raw` 直接看上游回的字节、`matrix` 走网关真正的
  出站路径逐条判 PASS / FAIL / LIMIT（上游不支持的单独标出来，不混进失败）。单元测试只能证明
  我们发出去的 JSON 是我们以为的样子，证明不了上游认不认——这半边以前是空的，Kiro 不出字才会
  藏到现在。和 Cursor 的 `live_matrix` 一样要 `AETHERHUB_GATEWAY_PROBE=1`，默认不碰 refresh token。

## [0.8.0] — 2026-09-27

### 新增

- **每个客户端各有一条自己的路由。** 接入页给 Claude Code / Codex CLI / OpenCode / Grok CLI 分别选通道和模型，
  配置里写的是这个客户端专属的地址 `http://127.0.0.1:8787/client/{客户端}`。之后在接入页改通道、改模型，
  下一条请求就按新的走——不用再改配置文件，也不用重启客户端。以前配置里写的是裸模型名，一律落到全局默认通道，
  给一个客户端换通道就得动全部。
- **Claude Code 的 Sonnet / Opus / Haiku / Fable 四档能分别指到不同模型，可以跨通道**，比如主力走
  `cursor/claude-sonnet-5`、Haiku 走便宜的供应商。可选 1M 上下文。
- **供应商：用 API Key 接入，是网关里的一条通道 `provider/`。** DeepSeek、Kimi、智谱、OpenRouter、硅基流动、
  通义千问、Anthropic、OpenAI 有预设，其他 OpenAI / Anthropic 兼容的地址也能填。每家一张模型清单
  （最多 300 个）：从对方 `/models` 拉下来勾，或者手动加。同一个模型几家都有时按列表顺序接力——钥匙被拒、
  余额不足、限流、连不上，下一条请求自动换下一家，冷却到点再回来。每家能单独停用、测一下、看冷却状态、
  「优先用它」。贴进来的地址带着 `/chat/completions`、`/v1/messages` 这类后缀时自动去掉；OpenAI 格式
  没写版本段会补 `/v1`。
- **协议相同就原样透传。** 客户端讲的方言和供应商一致时（例如 Claude Code 对 Anthropic 兼容的供应商），
  请求体只换模型名，`cache_control`、`thinking`、`anthropic-beta` 这些不再在中转时丢掉；方言不同才互转。
- **Qoder 通道（`qoder/`、`qoder-cn/`）。** 账号页新增 Qoder 页签，一行一个 PAT 批量导入，国际版 / 国内版
  各走各的网关。
- **网关页「最近请求」。** 最近 300 次尝试：哪个客户端、要的模型、实际落到哪条通道哪个号、token、首字与总耗时，
  失败的点开看上游原话。口令不对（401）、请求体坏了、号池空或全在冷却这类没拿到号的请求也在里面。
  只存在内存里，重启清空。
- **接入页「测一下」。** 按这个客户端自己的地址发一条真请求，回报走了哪条通道、哪个号、用了多久。
- **接入页查环境变量冲突。** shell 里设了 `ANTHROPIC_BASE_URL`、`ANTHROPIC_AUTH_TOKEN`、`CLAUDE_CONFIG_DIR`、
  `CODEX_HOME`、`OPENCODE_CONFIG`、`GROK_HOME` 这类会盖过配置文件的变量时，直接说是哪个文件设的、会造成什么后果。

### 变更

- **Kiro 通道按 Amazon Q 的协议代理。** 请求翻成 `conversationState`（system 单独成一轮、图片、
  采样、嵌套工具 schema、对不齐的工具调用会丢掉，历史里用过但本轮没声明的工具补占位）。
  相邻的同角色消息会合成一条。流里的 `<thinking>` 拆成思考块，并带上正文的签名，Claude Code 才肯收下。
  正文里的 `[Called …]` 会拆成工具调用；没写完、或 Write / Bash / Edit 缺了必填字段的调用不下发。
  社交登录才带 `profileArn`。账号页可以导入 sub2api 的 `accounts` 导出。开着的号自动进队：
  401 / 403 换下一个号，429 只对这个模型绕行。
- **Claude 订阅通道按官方 Claude Code 的指纹出站。** OAuth / setup-token 补齐计费头、身份句、
  按请求拼的 `anthropic-beta`、TitleCase 工具名（含历史里的 `tool_use`）和 `metadata.user_id`。
  认不出的第三方工具不带去上游。计费指纹按最终发出去的第一条用户消息、用 UTF-16 下标计算。
  OpenCode、SDK 走订阅号时用量记在套餐额度里。真实 Claude Code 自己已经带齐的，只换认证和账号身份。
  `count_tokens` 落到这条通道时按同一份请求体问 `api.anthropic.com`，不再拿本地估算当上下文预算。
- **从本机导入 Claude Code 时会读 macOS 钥匙串。** 凭证文件里没有 token 时，再读登录钥匙串的
  「Claude Code-credentials」。文件里已经有登录态就不去碰钥匙串。
- **Claude 推理请求补上会话号和单次请求号。** `X-Claude-Code-Session-Id` 与 `metadata.user_id` 里的 session 是同一个；每次请求另带 `x-client-request-id`。`count_tokens` 不再带 `X-Stainless-Timeout`。换票成功后会再查一次 CLI 角色，查不到不影响登录。
- **Claude 打到 `api.anthropic.com` 时换一套 TLS 握手。** 对齐 Claude Code 的 Node/OpenSSL
  ClientHello（密码套件、曲线、签名算法，只协商 HTTP/1.1，关掉 GREASE）。换票和读资料不带 ALPN。
  请求头按 Claude Code 的大小写和顺序写。中转供应商、Cursor、Codex 这些通道仍用原来的客户端。
- **第三方请求的 system 补上 Claude Code 的静态段。** 计费头、身份句、然后是官方 intro / system /
  doing tasks / tone / output efficiency 拼成的第三块，不带 cache_control。调用方自己的说明挪到
  最前面的对话里。Fable 仍只发前两块。换票、读资料、读额度按 axios 的头发。
- **Claude 授权登录改成和 Claude Code 一样收回调。** 浏览器同意后跳到 `localhost:54545/callback`，
  Nexus 在这个口上听，不用再把地址栏贴回来。54545 被占时仍可以手贴。换票的请求体字段顺序和
  Claude Code 打到 `platform.claude.com` 的一致。
- **接入页改成先看客户端。** 顶上一排客户端卡片，每张写着它现在指向哪里（Nexus / 官方 / 旧版接入 / 没配置）、
  走的哪个模型；口令或端口和网关对不上时标出来，一键修复。
- **一键接入会先把网关开起来，并设成随 Nexus 启动。** 以前网关没开时接入，客户端写好了却连不上。
- **Claude Code 接入不再写 `ANTHROPIC_MODEL`。** 四档写成固定的别名（`claude-sonnet-4-6` 等），
  `/model` 菜单里显示的是真实模型名，切档照常能用。同时把 `~/.claude.json` 的 `hasCompletedOnboarding` 置上，
  第一次打开不会卡在官方登录引导。
- **Codex CLI 第一次接入默认走 ChatGPT 通道，Grok CLI 默认走 Grok 通道**（有号的话）。

## [0.7.6] — 2026-09-23

### 修复

- **ChatGPT 桌面端走本地网关一直 `response.failed`。** 新版 Codex 每个请求都带 `X-OpenAI-Internal-Codex-Responses-Lite`，这个模式要求 `parallel_tool_calls` 必须是 `false`；网关以前在没有工具时把这个字段整个删掉，上游按默认 `true` 处理，回 400。现在客户端显式给的 `false` 原样转发。
- **ChatGPT 桌面端选了 `ultra` 档位就 400。** 推理接口只认到 `max`，网关把 `ultra` 收到 `max` 再发。
- **ChatGPT 桌面端带的 `personality` 字段上游不认。** 转发前去掉，不再整段对话 400。

## [0.7.5] — 2026-09-22

### 修复

- **ChatGPT 桌面端连本地网关拉不到模型。** `/v1/models` 以前只回 OpenAI 的 `{ "object": "list", "data": [...] }`。ChatGPT / Codex 的模型管理器要顶层 `models`（每条是 `slug`），缺了就报 `missing field models`，连接在发对话之前断开。现在同一份响应里两条都给：OpenAI 客户端继续读 `data`，ChatGPT 桌面端读 `models`。不用重新登录 ChatGPT，Nexus 里已有的订阅号照旧出站。

## [0.7.4] — 2026-09-22

### 新增

- **账单页能看官方逐次调用明细。** 本账期 / 近 7 天 / 今天，带模型、类型、tokens 和费用，可翻页。

### 变更

- **复制说明把订阅重置和 Bot 周额拆开。** 订阅侧写「重置时间 09/30 20:05」，不再用「月额」；Bot 单独一项「Bot 重置时间」。
- **凭证页用 JWT type 原名标这一行是什么票。** access 行直接叫 `session` / `web` / `api_key_token`；拼出来的 cookie 行叫 `WorkosCursorSessionToken`，旁边一枚 type 徽章。
- **凭证页说明 FlyCursor 该贴哪一串。** access token 框要 `eyJ` 开头、且 `type=session` 的裸 JWT；
  `user_xxx::…` 是网站 cookie，整段贴进去或再点「获取 accessToken」会 404 / 401。
  `type=web` 先换成桌面 session 再复制。有 refresh 的号以前不展示裸 JWT，显示 cookie 之后多一个
  「复制 access token」。
- **切号会入池这件事不再藏着。** 账号还不在切号池里时，抽屉上的主键写「加入切号池并切号」而不是「切号」；
  进了池随时可在「所在池」那一行或切号页移出。
- **删除账号连带移出切号池。** 以前删了账号，池里会留一个「已不在账号中」的孤儿档，得再去切号页删一遍。
  只靠「收录当前登录」进池、从没进过账号库的档不受影响。

### 修复

- **Windows 上切号又一次被误判成只读：「Cursor 登着号，却读不到 cursorAuth/accessToken…」。**
  自检此前拿「有身份键却缺 token」推断 Cursor 改了键名，而这假定登出会把 `cachedEmail` /
  `cachedScopedProfile` 一并清干净——那取决于 Cursor 那一版 `logout` 清了什么，同一个假设已经连着
  误判两次。`cachedUserId` 在 3.21 里已经不再读写、登出也不清，升级后的登出机器上它会单独留下，
  不能再拿来当「登着号」的证据。
  判据收成实证里更窄的一种：陌生的 `cursorAuth/*` 键**名字里带 token，或者值是一把 JWT**。
  3.21 本来就有的 BYOK 钥匙、`teamId`、`stripeCustomerId`、`cachedTeam`、引导日期不算改名，
  没 token 的机器照常放行。真被拦住时，提示里列出那几把键和 Cursor 版本。
- **热切确认在 Windows 上看不见刚写进 WAL 的 token。** 读 `state.vscdb` 以前用只读打开。WAL 的
  `-shm` 在 Windows 上往往要写权限才映射得了，映射失败就只剩上次 checkpoint：身份键在主库、
  token 在 WAL，读出来又像「登着号却没有 token」，轮询也等不到深链写进去的新 token。
  现在读写打开再钉 `query_only`，看得见最新的提交，改不了任何一行。
- **切号会清掉上一个号的 `cachedTeam`。** 3.21 把团队名缓存在这把键里，深链登录不碰它，
  不清的话菜单里还是上一个号的团队。
- 登录态的值按 BLOB 存也能读出来。`value` 列声明的就是 `BLOB`，此前只认 text，一旦 Cursor 改用
  字节写入，整次读取都会失败，而读失败在自检里会被当成「没登录」——那会让我们往一台登着号的机器上写。
- 切号被降级只读时，错误正文和下方提示不再把「切号已降级为只读」说两遍。
- **macOS 上所有「确认？」的按钮都是哑的。** 「移出切号池」「移出网关」「删除备份」「还原备份」「换口令」、
  开了同步机器码时的冷切确认……点了没反应、也不报错。原因是 Tauri 在 mac 的 WKWebView 里没接 JS 对话框，
  `window.confirm` 不弹窗直接回 `false`，每个守在它后面的动作第一行就退出了（Windows 的 WebView2 会弹
  系统框，所以只在 mac 上现形）。全部换成应用内确认框。

## [0.7.3] — 2026-09-21

### 修复

- **Windows 上热切必失败：「打开 Cursor 深链失败 (exit code: 1)」。** 登录深链的 query 里有 `&`，
  之前经 `cmd /C start` 打开，`&` 被 cmd 当成命令分隔符——Cursor 只收到一条没带 token 的深链，
  后半截 `accessToken=…` / `refreshToken=…` 被当成两条不存在的命令执行。与 token 是 web 还是
  session 型无关，Windows 用户此前一次也没切成过。现在直接调 `ShellExecuteW`，URL 不再经过 shell
  解析；协议未注册 / 被安全软件拦截时报错也分开说。

## [0.7.2] — 2026-09-20

### 修复

- **按需「不封顶」写成了 Spending 页的 Fixed $0。** 仪表盘把 No Limit 编码成 `hardLimit=2147483647`
  （i32 最大值）；省略这个字段时 Connect 默认成 0，上游当成 $0 上限。已经配过的号再跑一遍配置即可改过来。
- 批量导入勾「顺手配置」的步骤文案仍写成「先换 session 再铸 Key」——实际顺序早就改了，文案跟上。

## [0.7.1] — 2026-09-20

### 新增

- **入库自动配置多了一步「开数据保留策略」**：打开 Fable 5 的数据保留同意（仪表盘 Privacy 那格，
  走 `set-user-no-zdr-model-consent`）。幂等，重复配置也没副作用。默认勾选。
- 凭证页与自动配置里区分 `type=web` 与 `type=session` 两种 access token；web-only 号单给一个
  「换一把桌面 session」的动作。

### 变更

- **自动配置的次序调整：铸 `crsr_` Key 提到换 session 之前。** 趁手上这把 token（哪怕是会死的
  web token）还活着先把保命的 API Key 铸出来，之后任何一步把 token 弄掉了，查花费、进网关都还有
  退路。整条流水线现在是：铸 Key → 换 session → 开按需 → 开数据保留 → 刷用量。

## [0.7.0] — 2026-09-19

### 新增

- **ZCode 通道**（智谱 GLM 编码套餐），第五条上游。目录前缀 `zcode/`，请求里也认 `glm/`；
  出站讲 Anthropic Messages，客户端发 OpenAI 也照样翻过去。
- **ZCode 账号从官方客户端导入，不用再授权一次。** 在 ZCode 客户端里登录过就行，Nexus 读它留
  在 `~/.zcode/v2/credentials.json` 的凭证（AES-256-GCM）。添加前会先探一下那个文件在不在、
  里面有几个号，探不到就说清楚原因而不是让你点了才知道。也可以自己贴一把
  `{apiKeyId}.{apiKeySecret}`。
  - 凭证的密钥绑本机用户名与主目录，**从别的机器拷过来解不开**；官方客户端那边设过
    `ZCODE_CREDENTIAL_SECRET` 的话，这里要设同一个值。
  - 一份凭证里的个人版 / 团队版拆成互相独立的号——它们额度是分开的，混成一条会在错的地方判
    「耗尽」。
  - 没有刷新这回事：ZCode 的 API Key 是永久的，JWT 过期只能回官方客户端重登一次。
- 账号页导入面板现在可以先报告「本机客户端里有什么」，探不到凭证时直接禁掉导入按钮。

### 已知限制

- **体验套餐（start-plan）能导入、不能转发。** 它的网关要求**每个请求**带一枚阿里云验证码票据，
  本地网关还没有求解器。这类号在转发时会收到一句说明这件事的错误，而不是一串看不懂的 403。
  编码套餐（coding-plan）不受影响。

### 迁移

- v17 `zcode_accounts`（ZCode 账号的元信息；凭证本身进 `SecretStore`）

## [0.6.6] — 2026-09-18

### 修复

- **账号页右上角「隐藏邮箱」现在会打码卡片上的邮箱。** 视图层以前用完整邮箱盖掉打码后的展示名，点了等于没点。
- **刷新用量只刷眼前这批。** 筛子 / 搜索下不再扫全库；切到「已归档」也能刷。

## [0.6.5] — 2026-09-16

### 修复

- **Windows 上切号被误判成只读。** 那台机器只是登出了 Cursor，库里还留着
  `stripeMembershipType` 这类非身份键，于是被当成「登着号却缺 token」= 键名漂移，
  切号整块锁死。判据改成身份键（`cachedEmail` / `cachedUserId` / `cachedScopedProfile`），
  没人登着就照常放行写入。
- **安装目录「未检测到」但填了也没用。** 卸载后留下的空壳目录以前算「探到了」，
  手填一级填错也照单全收 —— 界面说一切正常，启动 Cursor 和打补丁到用的时候才失败。
  现在只认里面真有 Cursor（`product.json` 或 `Cursor.exe`）的目录，填了没生效会说
  「这个目录里没有 Cursor」。

### 变更

- **改 Cursor 目录不用再重启客户端。** 保存后切号、Sand、CRSR、网关一起指到新路径；
  切号或补丁正在跑时会拒绝（等它结束再改）。
- **那两行路径现在能浏览、能重新探测。** 系统文件夹选择器选完即生效；点进 `User` /
  `globalStorage`、指到 `Cursor.exe` 都会自动收到真正那一层；标题右边照实说
  「已找到 · 3.19.13」还是没找到。
- 账号页筛子上的数字改成「点下去会剩几个」——交叉计数，自己那一维跳过。

### 安全

- `rustls` 升到 0.23.45（RUSTSEC-2026-0285）。

## [0.6.4] — 2026-09-16

### 修复

- **装 Sand / CRSR 不再「允许了、重启又没权限」。** GitHub 的 macOS 包以前整个 bundle 没签名，
  系统的「App 管理」授权存不住。现在没配 Apple 证书时改为 ad-hoc 签名：允许一次，重启仍然有效
  （换到新版本要再点一次允许）。本机 `build-dmg.sh` 打的证书签名包不受影响。
- **卸补丁时报「改不动 Cursor 安装」其实是 App 管理没放行。** 换过签名的安装包后，设置里那条
  「已允许」会撒谎。现在权限页会当场探一次能不能写；失败时直接说去系统设置打开 App 管理。

## [0.6.3] — 2026-09-16

### 修复

- **修一个会毁号的回归。** 上一版放开切号时用「JWT 活着就能切」当判据，但只有 `type=session` 的桌面
  会话才能写进 Cursor;`type=web`(从网站 / cookie 拿到的那种 `WorkosCursorSessionToken`)写进去后
  Cursor 一续期就收到服务端 `shouldLogout`、走登出流程把这个号踢掉,而这类没密码、接不了码的号掉了就
  找不回来(2026-09-16 真机复现)。现在按 `type` 收紧:session 型仅会话号直接切;web 型不再直接写 Cursor。

### 新增

- **web-only 号也能一键切号,不用碰 crsr。** 账号里点「切号」直接切进去：后台若发现是网站 web token，
  会先用这把还活着的会话走一次 Cursor 官方 `loginDeepControl`，换出真正的桌面 session + refresh
  （无需密码、无需验证码，也不会顶掉原会话），号顺带从「仅会话(到期就废)」升级成长期号。用户多等
  几秒即可，没有第二步、没有切号池中转。

### 迁移

- v16 `accounts.access_token_type`(access JWT 的 `type`:session / web / …;启动时对 v16 之前的老行
  backfill 补上)。

## [0.6.2] — 2026-09-16

### 修复

- **本机构建也能校验应用内更新。** 更新器用的 minisign 公钥写进了 `tauri.conf.json`（公钥本来就该公开）。
  以前只在 GitHub Actions 打包时注入，本机 `build-dmg.sh` 打出来的包 `pubkey` 是空的：界面能发现新版本，
  点更新却过不了签名校验。从这一版起，本机装的包和 Release 装的包走同一把公钥。
- 更新提示上的「已签名」改成「来源已校验」。它只表示更新器用 minisign 核对过包，不是 Apple / Windows
  代码签名——GitHub 上的安装包目前仍未做那一层。

### 变更

- **只有 session token 的号可以切号了。** 0.5.1 把它们挡在切号本外，理由是「Cursor 拿假 refresh 续期
  必然 401 掉登录」。这个前提被推翻了：Cursor 自己续期成功后就是把新 token 同时写进 `accessToken` /
  `refreshToken` 两格，它的 `/oauth/token` 接受会话 JWT 当 `refresh_token`（实测 200、不 rotate、旧的
  照活）。现在的判据是「这把 JWT 此刻活着没」：活着就能切，切号仍是纯写盘、不发任何网络请求。
  当年那批号掉登录，是导入进来的 token 在服务端本来就废了，不切也一样用不了。
- **账号抽屉里的「切号」对仅会话号直接可点、就地热切**，不再置灰指路去别处。到期的会说清「过期了，
  粘一份新的」。
- 撤掉「两格相同即拒切」（`refresh_is_placeholder`）那道闸：两格相同正是 Cursor 续期后的盘上稳态，
  它拦下的是所有登录满 7 天、被 Cursor 续过一次的正常号。切号池里「无 refresh」的灰标随之消失。

## [0.6.1] — 2026-09-16

### 新增

- **批量查找。** 搜索框旁多了一个按钮：粘一份邮箱清单（一行一个、逗号隔开、`邮箱----密码` 那种
  导出清单、甚至一段 JSON 都行，只认邮箱），列表就只剩这几个号，按清单的顺序排，归档的也找出来
  并标上「已归档」。结果栏写清楚清单几个、找到几个、几个没找到 —— 没找到的能展开看、一键复制。
  接着「全选这些」进多选，复制 / 归档 / 刷新一步到位；也可以勾「找到后顺手刷新用量」。
  往搜索框里直接粘一份清单（两个以上邮箱）会自动转到批量查找。

### 变更

- **多选复制改成弹窗。** 先选凭证格式（仅邮箱 / 邮箱----密码 / ----Refresh / ----Session / JSON），
  再勾要附带的说明：API 剩余、按需用量、积分、重置时间（到分钟）。说明**另起一行**跟在每个号后面，
  不进 `----` 拼接 —— 第一行始终是脚本能切开的那一行；JSON 里落进 `info` 字段。
  弹窗里有预览（真用量、假凭证），上次选的格式与说明会记住。
- **复制 Session 给的是 `user_xxx::<jwt>`**（`WorkosCursorSessionToken` 的值），不再是裸 access JWT ——
  裸 JWT 贴到别处登不进 cursor.com。复制前会把过期、但有 refresh 的号先换一把新会话。

### 修复

- 批量导入里的「已有分组」和接入页的语言切换，在 0.6.0 的视觉重做里丢了样式，现在是一排可开关的胶囊。

## [0.6.0] — 2026-09-16

### 新增

- **账号可以归档。** 账号页多了「选择」：勾几个号 → 归档，它们就从列表里消失，也不再参与
  批量刷新、不进网关候选；凭证一个字节不动，「已归档」视图里随时取回。多选里也能一次刷新几个号。
  抽屉底部也有「归档 / 取回」，单个号不用先进多选。
- **分组。** 单个添加、批量导入时都能把号归进一个分组（选已有的或现打一个）；账号页工具栏多了
  「分组」筛子，卡片上带着分组标签。
- **小眼睛。** 账号页右上角一个开关，一键把整页邮箱切成打码 / 明文，偏好记在本地。
- **多选复制。** 勾几个号，按需要的格式一次复制到剪贴板：仅邮箱、邮箱----密码、邮箱----Refresh、
  邮箱----Session、结构化 JSON。
- **积分明细。** 抽屉用量页的「积分」现在列出每一笔 Cursor 赠送的 credit grant：叫什么
  （如 "Power user grant"）、还剩多少、什么时候到期（`get-client-visible-credit-grants`）。

### 变更

- **视觉系统重做。** 深色主题换成更冷、更沉的「曜石深空」底色，层级靠极细的边线与内高光而不是
  厚阴影；控制栏收成一条（状态分段 + 搜索 + 筛子 + 排序），卡片留白更多、层级更少。
- **账号卡片回到三条用量线**（Auto / API / Bot），下面一行是月额与 Bot 各自几天后重置、按需
  已用 / 上限（没开就写「按需未开启」）、有积分时的「积分」徽章。卡片上不再出现 `$20 / $20`
  这类账单金额，免费加量也不外露——那是账单页的事。

- **账号页的分布条改按「此刻能不能用」分段**：可用 / 仅会话 / 仅 API Key / 掉登录 / 已失效，
  图例就是筛子。以前那条按额度分，凭证问题被折进「告警 / 已满」，一个 access 早就过期、但没刷过
  的号还顶着旧用量待在「正常」里排除不掉。额度（充足 / 告警 / 已满 / 未查）改成工具栏里的一个筛子，
  两维各自筛。「凭证」下拉撤掉——它回答的问题现在由分布条回答。
- **卡片、筛子、抽屉说同一个词。** 「能不能用」由 Rust 侧的 `availability` 一次算出，前端不再
  各自拼：以前会出现卡上写「待登录」、筛子归「仅会话」的打架。文案统一为「掉登录」。
- **添加时间改为新→旧**，同一秒导入的一批按导入顺序排（以前同秒内按随机 id，看着是乱的）。
- **抽屉「订阅额度」的口径修正。** 「已用」现在只算从订阅额度里扣的（`breakdown.included`），
  免费加量（`breakdown.bonus`，Cursor 与模型厂商补贴的额外用量）单独一行，按需另有一节。
  以前把两者的总和对着额度摆，一个 Pro 号会显示成「已用 $88.68 / 额度 $20 / 剩余 $0 · 超出的走按需」，
  可它按需是 $0——超出的是白送的。账单页的「超支」同理改成「按需」。
- **「积分」只指 credit grant。** 免费加量不再叫「赠送已花」；没有积分的号不再显示一节
  「这个号没有…」占位。`credit-grant-*` 这类 membershipType 归到 Free 档。
- **本地网关只剩一件事：拿号池的号、对本机客户端讲 OpenAI / Anthropic 方言。** 设置里去掉了
  「额度通道」（CLI / IDE / Sand 三选一）和第二个端口；地址栏只剩一个服务地址。以前 `sand` 那一档
  实际是「换成 Grok Bot 凭证、旁路整个号池」，和 Sand 补丁同名却不是一回事，选了它号池里加的号
  会被悄悄绕开。老库里这两项设置留着不读，行为回到默认。
- **Sand 与 CRSR 两页并成「Cursor 面板」。** 一个问题三个答案——Agent 面板由谁付账：原生（不改）/
  CRSR（账号的 `crsr_` API Key）/ Sand（Grok Bot 额度）。盘上装着哪一档一眼可见，选哪一档只看
  那一档。旧地址 `#sand` / `#crsr` 各落到自己那一档。
- **Sand 的 Grok Bot 鉴权只剩「Box Relay / 直连」两档。** 「关」在今天的服务端上必定 401（`sand`
  头配 Cursor 自己的会话 JWT），以前靠网关透传口换 token 才成立；现在界面不提供、安装命令拒绝。
- **远程主机的出网方式只剩「经本机代理 / 远程自己出网」**，默认代理。老配置里选了「经本机网关」
  的主机读成「远程自己出网」；远程盘上残留的改道由卡片点名并在重新安装时剥掉。

### 移除

- **网关透传口**（`cursor-agent -e … --agent-endpoint …` 那条路）、**IDE 面板拦截**（Sand 页的
  用量卡与上下文改写哨兵）、**网关侧的 Grok Bot 开关**、Sand 的**「推理经本机网关」**开关。
  这几样共用同一条 h2c 口，两条客户链路（cursor-agent、Sand 改道）都没有端到端验收过，却让网关
  长出三个叫「Sand」的东西（补丁 / 请求头 / 凭证）。接入页不再有 cursor-agent 工具卡。
  环境变量 `NEXUS_PASSTHROUGH_DUMP_DIR`、`SAND_INFERENCE_ENDPOINT` 随之失效。
  老机器盘上若还有「推理经本机网关」写的改道，Sand 那一档会以红横幅点名，重新安装即剥掉。

### 迁移

- v15 `accounts.archived_at`
- 网关账本里面板拦截写过的 `ide-agent` 行在启动时清掉（不是 schema 迁移，是一次 `DELETE`）。

## [0.5.1] — 2026-09-15

**建议尽快升级。** 本版修的是一个会**永久弄丢账号**的 bug：只有 session token 的号一旦被切进
Cursor，下一次续期就会掉登录，而这类号没密码、接不了验证码，掉了就再也拿不回来。

### 新增

- **给账号铸一把长期 `crsr_` API Key。** 抽屉的凭证页多了「铸一把 crsr_ Key」：只拿这个号
  手上那把 access 去换，不需要密码、不需要验证码、不需要重新登录，默认 90 天。对只有一把
  session token 的号，这是它唯一的保命动作——铸完之后查用量、进网关、走 CRSR 通道就都不再
  挂在一个会过期的凭证上，所以界面上对这类号会加重成主按钮。铸出来的 key **换不回切号能力**：
  它兑出来的是 `api_key_token`，登不进 Cursor。

### 修复

- **只有 session token 的号不再能加进切号本**，此前加进去会把号弄丢。Cursor 的登录态要成对
  token 并且会自己续期，这类号凑不出这一对，原先的做法是拿 access 复制一份去占 refresh 那一格；
  Cursor 用这个假 refresh 续期必然失败并掉登录，而它们没密码、接不了验证码，掉了就再也找不回来。
  现在切号入口对这类号直接置灰并说明替代路径（铸 `crsr_`、或走网关 / CRSR 通道）。
  **网关不受影响**：它只是借一把会话发请求，不写任何登录态，仅会话的号在有效期内照常参与接力。
- **切号本里此前存下的这类档案也不再能切过去。** 堵住入口救不了已经收录的——它们的指纹是
  `accessToken` 与 `refreshToken` 两格完全相同。现在列表里会标成「无 refresh」并置灰，切号时
  还有一道硬闸在碰 Cursor 任何状态**之前**就拒绝，失败时本机 Cursor 的登录态一个字节都不会动。

## [0.5.0] — 2026-09-15

**首个公开发布版本。** 0.1.0–0.4.0 都是开源之前的内部版本，摘要保留在下面，但**没有任何一个
有对应的公开 Release**——仓库此前只推过代码骨架。本版的功能基线见 0.4.0 那一节，这里只列它之后
的变化。

### 新增

- **CRSR 通道**（可选，进阶）。第二条 Cursor 补丁通道，和 Sand 并列：只把 Agent 面板请求的
  `Authorization` 换成账号 `crsr_` User API Key 兑出来的短期票据，**不改 client-type、不改 URL、
  不改路由**，面板走的还是原生 `agent.v1.AgentService/Run`。票据续期由注入块自己完成，关掉
  Nexus 也不会在写代码写到一半时 401。和 Sand 占同一挂点、互相拒绝同时安装，备份目录分开。
  决策记录见 [`docs/CRSR.md`](./docs/CRSR.md)。
- **账号的订阅账单。** 抽屉里新增账单页：标价、券与持续方式、下次应付、历史发票。
  它和用量是两本账、两张卡，不叠成一个数。ChatGPT 账号同样能看到订阅档位与到期日。
- **ChatGPT 账号页对齐 Cursor**：同一副卡片扫 + 右侧抽屉看；卡上不再放开关和删除。
- **粘贴导入认更多格式**：`crsr_` API Key、`auth.json`、Codex session JSON（数组 / 多行 /
  `credentials` 包一层）、`access----refresh`、单个 refresh token，可以一次贴多个。
- Grok Bot 通道在经网关安装时自动开启，并补上 Grok Bot 的 sand Stream 规则。

### 变更

- **模型目录的主键改成 `{通道}/{模型}`**（`cursor/claude-opus-5`），**默认通道由用户指定**，
  不再写死 Cursor。带前缀强制走那条通道；裸名走默认通道。
  早先「无前缀时按『声明拥有该模型且此刻有号』反推归属」那条规则去掉了——它猜错的时候没法
  解释：同一个模型名在两条通道上都有时，请求落到哪条取决于哪条恰好还有号。
  写进客户端配置文件的仍然是短名（Codex 等客户端会按白名单校验，带前缀直接 400）。
- Sand 规则表跟进 Cursor 版本；ChatGPT 用量多读 `/wham/usage` 的附加桶与点数。

### 修复

- 非 macOS 平台上 `aetherhub-grokbot` 的未使用导入与常量过不了 `clippy -D warnings`。
- 视频测试里的锁作用域过宽。
- Sand 的 Grok 认证 marker 与 Python 参考实现对齐；中继端到端测试只在 Unix 上跑。

### 迁移

- v11 `accounts.billing_json`（Cursor 个人订阅的 Stripe 账单快照）
- v12 `chatgpt_accounts.user_id` / `organization_id` / `organization_title`
- v13 `chatgpt_accounts.billing_json`
- v14 `accounts.has_api_key`

### 安全

- 补 `.gitleaks.toml`：默认规则抓不到 `crsr_` User API Key（本项目自己处理的那种凭证），
  现在有一条专门的规则；同时逐条放行已知的合成测试夹具，让「扫描红了」重新成为一件值得看的事。

---

## [0.4.0] — 2026-09-11（内部）

功能基线在这一版成型。它**没有公开 Release**——见 0.5.0。

### 新增

- **本地网关。** `127.0.0.1` 上一个端口同时讲四种方言：OpenAI Chat Completions、
  Anthropic Messages（含 `count_tokens`）、OpenAI Responses、OpenAI Images。入站统一解析成
  一份中间表示再桥接到上游，流式 SSE 原样支持。默认端口 `8787`，默认关闭。
- **四个上游平台**：Cursor、ChatGPT 订阅号（Codex 后端）、Grok Build、Kiro。通道是一等实体，
  按前缀与「此刻有没有号」选路；`/v1/models` 按上游能力自动汇总，也支持生图与生视频。
- **额度接力。** 一直用当前号，额度到线才切下一个。限流只冷却「该号 × 该模型」，
  quota / billing 才整号标耗尽。
- **账号池。** 四个平台的账号统一管理：OAuth 走系统浏览器登录、粘 refresh token 批量导入、
  查订阅档与额度与重置时间。凭证存在权限收紧（`0700` / `0600`）的本地 SQLite 里。
- **Cursor 切号。** 直接写 Cursor 自己的登录态库，不逆向、不 patch、升级不失效。默认热切
  （不打断 IDE 里进行中的任务），一号一套专属机器码，切前自动备份、可还原。
- **一键接入。** 直接改 Claude Code、Codex CLI、OpenCode、Grok CLI 的配置文件，只动我们那几个
  键，改前备份、一键还原。
- **游乐场。** 应用内的多轮对话 / 生图 / 生视频工作台，走的是和客户端完全相同的地址与链路。
- **Sand 补丁（可选）。** 把 Cursor IDE 的 Agent 面板改道到本地网关；支持通过 SSH 装在远程
  开发机上，隧道走 ssh 会话里的多路复用中继。锚点精确匹配 Cursor 3.19.13，版本不等一律拒装。
- **请求账本与本地用量。** 每次请求记账号 / 模型 / token / 耗时 / 通道，概览页按时间窗看。
- **透传口。** 另开一个 h2c 口把 `cursor-agent` 的原生 Connect 流量换身份头后原样转发。
- **签名发布链。** `v*` 标签触发双平台构建、签名与公证、校验和与 updater 清单，
  发到 GitHub Releases；配齐证书时应用内自动更新可用。

### 安全

- 秘密一条也不进系统钥匙串，`keyring` 依赖下线。这是一个**明确的取舍**：库文件就是凭证文件，
  靠 `0700` / `0600` 与「一用户一机器」的假设保护。完整理由见
  [`docs/ARCHITECTURE.md`](./docs/ARCHITECTURE.md) §9.1。
- 凭证默认打码；「显示明文」是显式动作并记活动日志。日志里邮箱走 `Email::masked()`，
  token 只打前后几位。

### 已知取舍

发 issue 之前请先读 [`docs/ARCHITECTURE.md`](./docs/ARCHITECTURE.md) §11——凭证明文、网关对
同机进程开放、导出文件含明文凭证等都是有意为之，并已在文档里说明理由。

---

以下是开源之前的内部版本，只作为背景保留。

## [0.3.0] — 2026-09-08（内部）

- 账号页按平台分 Cursor / ChatGPT 两组；「IDE 面板拦截」从网关页搬到 Sand 页。
- 远程隧道从 `ssh -R` 换成 ssh 会话里的多路复用中继——`-R` 会被企业网关静默吞掉，
  不报错但工作区里根本没有监听。
- 远程重装认得盘上已装的端点；关掉改道时不再原地装回去。
- 本机签名构建脚本；打包时同时保留 `.app` 与 `.dmg`（Tauri 打完 dmg 会清掉 app）。

## [0.2.1] — 2026-09-07（内部）

- Sand 远程出网多一条「经本机代理」的路；隧道可以挂在 Cursor 自己那条 ssh 连接上
  （ssh config `RemoteForward`），与常驻转发二选一。

## [0.2.0] — 2026-09-06（内部）

- 概览首屏改成状态带；账单按时间窗看、加节奏统计。
- 账号按档位筛选、切号排序、artifact 收进右侧预览区。
- `h2` 0.4.15 → 0.4.19，消掉 RUSTSEC-2026-0258（空 DATA 帧无上限）。

## [0.1.0] — 2026-09-04（内部，Preview）

- 第一个能装的包：切号、账号池、本地网关、游乐场、接入向导、Sand 补丁的首个完整形态。

[未发布]: https://github.com/roviix/nexus/compare/v0.10.0...HEAD
[0.10.0]: https://github.com/roviix/nexus/releases/tag/v0.10.0
[0.9.3]: https://github.com/roviix/nexus/releases/tag/v0.9.3
[0.9.2]: https://github.com/roviix/nexus/releases/tag/v0.9.2
[0.9.1]: https://github.com/roviix/nexus/releases/tag/v0.9.1
[0.9.0]: https://github.com/roviix/nexus/releases/tag/v0.9.0
[0.8.0]: https://github.com/roviix/nexus/releases/tag/v0.8.0
[0.7.6]: https://github.com/roviix/nexus/releases/tag/v0.7.6
[0.7.5]: https://github.com/roviix/nexus/releases/tag/v0.7.5
[0.7.4]: https://github.com/roviix/nexus/releases/tag/v0.7.4
[0.7.3]: https://github.com/roviix/nexus/releases/tag/v0.7.3
[0.7.2]: https://github.com/roviix/nexus/releases/tag/v0.7.2
[0.7.1]: https://github.com/roviix/nexus/releases/tag/v0.7.1
[0.7.0]: https://github.com/roviix/nexus/releases/tag/v0.7.0
[0.6.6]: https://github.com/roviix/nexus/releases/tag/v0.6.6
[0.6.5]: https://github.com/roviix/nexus/releases/tag/v0.6.5
[0.6.4]: https://github.com/roviix/nexus/releases/tag/v0.6.4
[0.6.3]: https://github.com/roviix/nexus/releases/tag/v0.6.3
[0.6.2]: https://github.com/roviix/nexus/releases/tag/v0.6.2
[0.6.1]: https://github.com/roviix/nexus/releases/tag/v0.6.1
[0.6.0]: https://github.com/roviix/nexus/releases/tag/v0.6.0
[0.5.1]: https://github.com/roviix/nexus/releases/tag/v0.5.1
[0.5.0]: https://github.com/roviix/nexus/releases/tag/v0.5.0
