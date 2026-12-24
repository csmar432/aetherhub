# Nexus · 架构与设计取舍

这份文档解释 Nexus **为什么长成现在这样**。功能清单在 [README](../README.md)，Sand 补丁的
完整决策记录在 [SAND.md](./SAND.md)，这里只放读代码之前该先知道的那些事：分层为什么这么切、
哪些约束是编译期强制的、凭证为什么明文躺在本地库里、以及哪些取舍是有意为之。

代码注释里引用的 `§x.y` 指的是本文的小节号。

---

## 1. 这是什么

### 1.1 一页纸

Nexus 在 `127.0.0.1` 上起一个网关，用用户**自己的** Cursor / ChatGPT / Grok / Kiro / ZCode 订阅账号做上游，
对外说 OpenAI 与 Anthropic 的标准方言。任何讲这两种方言的客户端都可以直接指过来，不需要再申请 API key。
围绕这条主线还有三件配套的事：管理这些账号（登录、看额度、存凭证）、把 Cursor IDE 的登录态在多个号
之间切换、以及一个应用内的对话工作台用来验证链路是否通。

整个应用是单进程的：Tauri v2 主进程里既跑 Rust 逻辑也挂系统 WebView，没有 sidecar。所有能力
（SQLite、HTTP、进程控制、SSH）都是纯 Rust，这是「不做浏览器自动化」这个决定的直接好处——
否则要拖一个 Node/Playwright 进程一起发布。

**没有服务端。** 没有账户体系、没有遥测、没有云端同步。数据、凭证、账本、备份全在用户自己的
机器上。换机器走本地文件导出导入，不走网络。

### 1.2 边界：不做什么

- **不改 Cursor 的字节**——除了 `aetherhub-sand` 与 `aetherhub-crsr`。网关、切号、账号池对 Cursor 本体
  只读不写，Cursor 升级它们照样能用。这两条补丁通道是这条规则仅有的、有意的例外，它们改的是
  Cursor 的**代码**而不是**数据**，所以必须追着 Cursor 版本跑（见 §7.3 / §7.4 与
  [SAND.md](./SAND.md) / [CRSR.md](./CRSR.md)）。
- **不做浏览器自动化**。取 token 走 OAuth：浏览器是用户自己的，应用只做纯 HTTP 轮询（D5）。
- **不做负载均衡**。一个用户一台机器，任何时刻一个号就够（§6.3）。
- **不在主窗口加载远程内容**。需要开网页的地方一律交给系统浏览器。
- **不做 Linux**。不是不能，是 Tauri 在 Linux 上绑 WebKitGTK，双平台 CI 已经够重了。
  CI 里的 Linux job 只跑 lint 与测试，不出包。

`aetherhub-gateway` 与 `aetherhub-sand` 都是对更早一版「不做本地网关 / 不做 sand 补丁」的**有意反转**，
两个 crate 的模块注释里各写了一遍理由；`aetherhub-crsr` 沿用 Sand 那次反转的结论。反转的前提是
它们能被整体拆卸（§3.4）。

---

## 2. 关键决策

### D1 · 桌面框架：Tauri v2

Rust core + 系统 WebView + React/TS 前端。Tauri 是 Rust 桌面栈里打包、签名、更新、深链最成熟的
一个：DMG / NSIS 都有官方 bundler，updater 插件带签名校验。安装包比 Electron 小一大截，
对一个常驻工具很重要。

**代价（接受）**：两个平台的 WebView 不一样（macOS WebKit / Windows WebView2），所以双平台 CI 是
硬要求；Rust 编译慢；Tauri 自身的 bug 率高于 Electron，靠锁版本管住。

纯 Rust GUI（Dioxus / egui / iced / Slint）被否决的原因是打包与平台集成仍然偏 DIY——等于承担了
平台风险却没拿到工具链。

### D2 · 前端：React + TypeScript + Vite

静态 SPA，没有 SSR、没有路由库（`shell/nav.ts` 里一个 hash 路由就够）。设计 token 抽在
`packages/design-tokens`，是一份 CSS 变量。

`apps/desktop/ui-preview/` 把 `@tauri-apps/*` 换成本目录的假实现，不起 Rust 也能在浏览器里跑真页面：

```bash
cd apps/desktop && npm run preview:ui   # http://127.0.0.1:1500/?route=overview
```

这不只是方便，它是前端改动的验收手段——UI 层的行为改动至少要在这里过一遍。

### D3 · 本地存储：SQLite 存数据，也存秘密

`rusqlite` 带 `bundled`，不依赖系统 sqlite 版本。业务表里没有明文凭证，只有 `ref`；秘密全在
`secrets` 表里。为什么不走 OS 钥匙串，见 §9.1——那是一个被推翻过的决定，理由值得完整读一遍。

迁移用 `rusqlite_migration`，版本号单调递增，**只加不改**。

### D4 · Cursor 集成：写它自己的登录态，不逆向不 patch

切号 = 写 `state.vscdb` 里的 `cursorAuth/*` 键 + `storage.json` 里的 `telemetry.*` 机器码。
这是 Cursor **自己**的登录态，官方登录就往这写。

**为什么这是长期主干**：不逆向协议、不改二进制，Cursor 升级不失效。这是全仓库唯一"装完一直能用"
的机制，所以它不能依赖任何会随版本漂移的东西。

### D5 · 取 token：OAuth 深链 + 轮询

`loginDeepControl?challenge=&uuid=` 加 `api2.cursor.sh/auth/poll`：应用生成 PKCE 挑战、用系统
浏览器打开登录页、然后在后台纯 HTTP 轮询结果。浏览器是用户真人真浏览器，天然绕开机器人识别，
Rust 侧只要一个 `reqwest`。

自动填表（Playwright 之类）被否决：脆弱、要拖一个 Node 运行时、而且正面撞机器人防护。

### R1 · 切号与账号池互不依赖

`aetherhub-switcher` 不 `use aetherhub_accounts`，反之亦然。**这条约束由 Cargo 依赖图强制执行**，
不是靠自觉——两个 crate 的 `Cargo.toml` 里各写了一行注释说明这件事。

理由是产品层面的：切号本是「我要登进 IDE 的那几个号」，账号池是「我托管了凭证的所有号」，
它们是两个概念，合并会让「删掉一个账号」这种操作的语义变得没法解释。两者之间唯一的数据通路是
`accounts_add_to_switch_book` 命令里那一次显式拷贝，走的是 UI 层。

---

## 3. 架构

### 3.1 分层

```
┌──────────────────────────────────────────────────────────────────┐
│  apps/desktop/src            React + TS 前端                      │
├──────────────────────────────────────────────────────────────────┤
│  apps/desktop/src-tauri      IPC 边界：命令、事件、capabilities    │
├──────────┬──────────┬──────────┬──────────┬──────────┬───────────┤
│ switcher │ accounts │ chatgpt  │ gateway  │ playground│  connect  │  业务 crate
│          │          │ grok kiro│  grokbot │           │           │  （互不依赖）
│          │          │   zcode  │          │           │           │
│          │          │          │sand crsr │           │           │
├──────────┴────┬─────┴──────────┴──────────┴──────────┴───────────┤
│ aetherhub-cursor  │  aetherhub-store（SQLite：数据 + 秘密 + 迁移）         │  基础能力
├───────────────┴──────────────────────────────────────────────────┤
│  aetherhub-core   领域类型 / 错误 / id / 时间 / 机器码（无 IO）         │
└──────────────────────────────────────────────────────────────────┘
```

**依赖只能向下。** 业务 crate 之间原则上零依赖；例外都是显式的、单向的，且写在 `Cargo.toml` 的
注释里（比如 `aetherhub-gateway` 要从 `aetherhub-accounts` / `aetherhub-chatgpt` 取号，`aetherhub-playground`
借 `aetherhub_gateway::playground` 解 SSE 而不是写第二份解析器）。

### 3.2 crate 职责

| crate | 管什么 |
|---|---|
| `aetherhub-core` | `Email`、`AccountId`、`MachineProfile`、`AppError`、`Clock`、`Secret`。纯类型，无 IO。 |
| `aetherhub-store` | SQLite 连接池、迁移、`SecretStore`、活动日志、设置、整库备份。 |
| `aetherhub-cursor` | 定位 Cursor 安装、读写 `state.vscdb` 与 `storage.json`、退出与启动进程。 |
| `aetherhub-switcher` | 切号本、auth 备份、切号编排（热切 / 冷切）。 |
| `aetherhub-accounts` | Cursor 账号池：OAuth、刷 token、拉用量、导入导出。 |
| `aetherhub-chatgpt` | ChatGPT 订阅号：登录、刷 token、Codex 后端协议。 |
| `aetherhub-kiro` | Kiro（AWS）平台的账号、OAuth、协议与额度。 |
| `aetherhub-zcode` | ZCode（智谱 GLM 编码套餐）账号。没有 OAuth 也没有刷新——凭证从官方客户端的加密 JSON 导入，失效就重新导。 |
| `aetherhub-qoder` | Qoder 账号与聊天协议：PAT 换短命 job token，COSY 签名直连国际版 / 国内版网关，不经过 `qodercli`。 |
| `aetherhub-grokbot` | Grok Bot 额度凭证的获取与维护。 |
| `aetherhub-gateway` | 本地网关：方言口、通道注册表、额度接力、供应商通道、按客户端路由、账本与最近请求。 |
| `aetherhub-playground` | 游乐场的线程 / 消息 / 图片 / 视频存储与编排。 |
| `aetherhub-connect` | 一键接入：改 Claude Code / Codex / OpenCode / Grok CLI 的配置文件。 |
| `aetherhub-sand` | Sand 补丁引擎（本机 + 远程 SSH）。 |
| `aetherhub-crsr` | CRSR 补丁：原生 Agent 面板改用 `crsr_` API Key 兑的票据。复用 sand 的安装器骨架。 |

### 3.3 IPC 约定

- 命令命名 `<模块>_<动作>`：`switcher_switch_to`、`accounts_start_oauth`、`gateway_channel_set_current`。
- **全部返回 `Result<T, AppError>`。** `AppError` 带三段：`code` 机器可读（前端按它分支）、
  `message` 直接显示给人、`hint` 说下一步该做什么。`hint` 不是装饰——错误发生的那一刻是我们最
  清楚该怎么办的时候，把它写进结构里比让界面去猜要好。`ErrorCode` **只增不改**，改一个既有变体
  的名字等于悄悄改了前端的判断条件。
- 长任务（切号、OAuth 轮询、批量刷用量、装补丁）用 **Tauri events** 推进度，不让前端轮询。
- **秘密永不经过 IPC 进前端**，除非用户显式点「显示明文」——那一次会记进活动日志。
- **命令不能阻塞 UI 线程。** Tauri 的同步命令跑在主线程上，一个几百毫秒的 SQLite 事务就能让
  窗口卡住。凡是会做 IO 的命令都要 `async` 或者 `spawn_blocking`，包括自定义协议处理器
  （曾经有一条图片协议的路藏在这里，表现是滚动资产页时整个窗口冻住）。

### 3.4 可拆卸的边界

`aetherhub-gateway`、`aetherhub-sand` 与 `aetherhub-crsr` 是要跟着第三方协议 / bundle 变化的模块，也就是
**会定期坏掉**的那几个。它们因此被要求：

1. 只向下依赖，不改任何现有 crate（`aetherhub-crsr` → `aetherhub-sand` 是一条显式的单向复用）；
2. 默认关闭，用户不开就完全不起作用；
3. 坏了只影响自己——网关挂了，切号与账号池照常；补丁失配了，拒装而不是装坏。

这条约束是那几次「有意反转」的前提。放宽它之前先想清楚坏掉的那天怎么办。

### 3.5 Tauri 安全配置

- `capabilities/` 只给主窗口本应用的命令加 `core:event`。**不给** fs / http 通用能力，
  网络全在 Rust 侧；开系统浏览器也不给前端（需要它的只有 OAuth，从 Rust 侧发起）。
- CSP 严格，`default-src 'self'`。主窗口不加载任何远程 URL。
- 更新包走 minisign 签名校验，公钥内置在 `tauri.conf.json` 里。

---

## 4. Cursor 切号

### 4.1 热切与冷切

**默认热切**：Cursor 在跑、且不换机器码时，把登录态交给 Cursor 自己吃进内存，不退出、
不打断进行中的任务。

```
热切（默认）  备份当前 auth → 深链 cursor://cursorAuth?route=login&… → 轮询确认 accessToken 已变 → 补写展示键
冷切（兜底）  备份 → 退出 Cursor 并等进程消失 → [单事务] 清旧 auth + 写新 auth → [可选] 写机器码 → 启动
```

什么时候冷切：① Cursor 没在跑（只能写盘再启动）；② 用户打开了「切换时同时切机器码」——机器码
启动时读一次就缓存，热切换不了。

几条不显然的细节：

- **备份只备 auth 键。** `state.vscdb` 里有会话历史，能到几十 GB，整文件备份不现实。备份的值
  进 `secrets` 表，索引进 `auth_backups`，只留最近 N 份。
- **热切之后要补写展示键。** 深链那条路只写 token 和订阅档，**不碰** `cachedEmail` /
  `cachedSignUpType` / `cachedScopedProfile`；而 Cursor 读邮箱的函数是「缓存有就直接返回、
  不问服务端」，这几把键只在 logout 时才清。结果是 token 已经换了号、菜单里还是旧号的名字，
  **而且不会自愈**。修法：确认 token 落盘后，按目标号把 `aetherhub_cursor::DISPLAY_KEYS` 写一遍，
  目标号没有的键要**删掉**（Cursor 命中 miss 会自己重拉）。Cursor 在跑时写这几把键是安全的，
  它内存里没有副本。
- **清旧与写新在同一个事务里**（冷切）。任何时刻进程被杀，库要么是切换前、要么是切换后，
  不存在「已清未写」的未登录态。
- **一机一码是默认。** 本机机器码不随切号改动——同机换号把账号漂到多套指纹上会触发
  `too many computers`。「切换时同时切机器码」留作高级选项。真机的原始机器码在第一次动手前
  就存下来了，**永不覆盖**，随时可还原。
- **收「有 refresh」或「会话 JWT 还活着」的号。** 仅会话的号把同一把 JWT 写进两格——这正是
  Cursor 自己续期之后的盘上稳态，不是权宜。判据是 `can_write_cursor_login()`，来龙去脉见 §5.1。
- **只由用户点击触发。** 进程内没有任何自动路径会调用切号。

### 4.2 Cursor 的本地状态

| 项 | 位置 |
|---|---|
| 登录态库 | macOS `~/Library/Application Support/Cursor/User/globalStorage/state.vscdb`；Windows `%APPDATA%\Cursor\…`。SQLite，WAL |
| 表结构 | `ItemTable(key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB)`，值是 text |
| auth 键 | `cursorAuth/accessToken`、`refreshToken`、`cachedEmail`、`cachedSignUpType`、`stripeMembershipType`、`stripeSubscriptionStatus`、`stripeMembershipAuthId`、`cachedScopedProfile`、`cachedTeam`、`cachedUserId`、`onboardingDate`（写入白名单） |
| 机器码 | `User/globalStorage/storage.json` 里的 `telemetry.machineId` / `macMachineId` / `devDeviceId` / `sqmId`，外加 `<Cursor>/machineid` 文件 |
| 版本 | `Cursor.app/Contents/Resources/app/product.json` |

**键名漂移是这条路唯一真实的风险。** 启动时做一次 dry-run 自检（预期的键都读得到吗），
不通过就把切号降级成只读并明说原因，而不是等到写坏了再报错。

排障时这几个环境变量很有用：`CURSOR_USER_DIR`、`CURSOR_STATE_DB`（指到副本上可以安全地试切号）、
`CURSOR_APP_PATH`。

---

## 5. 账号池

### 5.1 托管什么

**门槛是邮箱 + 一样能证明身份的东西**：refresh token、Cursor 密码、还活着的 session token、
或者一把 `crsr_` API Key。只有 session token 的号（token 导入、没密码）在有效期内是真能查用量、
真能进网关的，扔掉太浪费；但它能干什么要分清楚，见下面三条判据。

状态只反映**能不能用**：`active` / `needs_login` / `dead`。「这个号是哪来的、给谁了」是备注，
不是状态——把它们混在一起，界面就没法回答「现在有几个号能用」这种最常问的问题。

界面上那个「此刻能不能用」的答案叫 **`availability`**，由 `Account::availability()` 在读库时算好、
随账号一起序列化：`long_lived`（有 refresh）/ `session`（只靠一把还活着的 session token）/
`api_key`（只有 `crsr_`）/ `logged_out`（上游拒了、过期了、或只有密码）/ `dead`。它把 `status`
和 access 的到期时刻折成一个词，**前端不再各自拼**——以前卡片看 status、筛子看 refresh + 到期，
同一个号能得到两个说法。上游的判决（`needs_login`）优先于本地那把还没到期的 JWT。

账号还可以**归档**（`archived_at`）：从列表、批量刷新、网关候选里消失，凭证一个字节不动，
「已归档」视图里能取回。这是「先收起来」，不是删除。额度状态（用了多少）是另一维，
和可用性各自筛，互不遮蔽。

**三条判据。** 它们不是同义词：

| 判据 | 条件 | 谁在用 |
|---|---|---|
| `can_query_usage()` | refresh \| 活着的 access \| `crsr_` | 刷用量、凭证页 |
| `has_usable_session()` | 非 dead 且（refresh \| 活着的 access） | 网关号池、Grok Bot 换额度 |
| `can_write_cursor_login()` | 非 dead 且（refresh \| 活着的 access） | 切号本、写 Cursor 登录态 |

后两条今天是同一个条件，仍然分成两个名字：它们回答的是两个问题（「能借一把会话发请求吗」和
「能把登录态写进 Cursor 吗」），将来任一边收紧不该牵连另一边。

**`can_write_cursor_login` 曾经更严，是一次被推翻的校正。** 0.5.1 把它收成「必须有 refresh」，
理由是：Cursor 的登录态要成对 token 并且会自己续期，仅会话的号只能拿 access 去占
`cursorAuth/refreshToken` 那一格，「Cursor 拿这个假 refresh 续期必然 401，然后掉登录」；当时确有
一批 token 导入、没密码、接不了验证码的号在切号后掉了登录，找不回来。2026-09-16 对着 Cursor 3.19.13
的 bundle 和真上游把这条链路核了一遍，前提不成立：

- Cursor 自己续期成功后就是把新的 access **同时写进两格**（`storeAccessRefreshToken(c.access_token,
  c.access_token)`）。本机现登着的号盘上两格一字不差。「两格相同」是 Cursor 的稳态，不是缺陷。
- `POST api2.cursor.sh/oauth/token`（`grant_type=refresh_token`）的 `refresh_token` 参数接受会话 JWT
  本身：实测回 200 + 新的 60 天 `type: session` JWT，**不 rotate**——半小时后拿同一把旧 JWT 再换一次
  仍然 200，旧的照活到自己的 `exp`。不存在「续期把旧的废了、新的没接住」的窗口。
- Cursor 在 token 剩余寿命 < 53 天（`Ylr = 1272h`，即签发满 7 天）时于每次 `getAccessToken()` 里主动
  续期；续期失败只在服务端回 `shouldLogout: true` 时才登出，网络错误 / 非 200 只打日志、旧 token 照用。

于是一度放开成「**JWT 活着就能切**」。但很快被第三次校正——**token 的 `type` 决定生死**。access JWT 有
`type` claim：`session`（PKCE / 深链登录拿到的桌面会话）和 `web`（网站 / cookie 里的 `WorkosCursorSessionToken`）。
两者都能读 api2、都能查用量，但只有 `session` 能写进 Cursor。`web` 写进去后 Cursor 一续期就收到
`shouldLogout: true`、走登出流程终止这个 WorkOS 会话，号就掉了（2026-09-16 真机：joshua / jessica，两把
web token）。注意杀号的是 Cursor 的**登出动作**，不是续期本身——单独打 `/oauth/token` 不作废 web token
（jessica 调完照样读 200）。所以：

- **`type=session` 仅会话号**：JWT 活着就直接切,同写两格,和 FlyCursor / cursor-free-vip 一直做的一样。
- **`type=web` 仅会话号**:**绝不直接写**。切号入口先用它还活着的网站会话走一次官方 `loginDeepControl`
  换出桌面 session + refresh（`convert::web_to_session`,无密码、无验证码,且**不作废原 web 会话**——真机
  验证:换完原 token 还能读 api2,换出的 refresh 能反复续期),号顺带升级成长期号,再照常切。转换是切号
  入口按需触发的一次网络往返,不是自动路径。
- 判据落在 `access_token_type` 列上(v16 迁移;老行启动 backfill),前端不用解密就知道要不要转换。

切号写盘那一步本身仍**不做任何网络请求**:不探活、不续期,纯写盘;死 token 写进去顶多让 Cursor 显示掉
登录,我们库里的那份原样还在。当年 0.5.1 那批号掉登录,真正原因是导入进来的多是 `type=web`、或服务端
本来就废了的 token,不切也一样用不了。

顺带撤掉的还有 `refresh_is_placeholder`（两格相同即拒切）那道闸——按上面第一条，它拦下的是所有被
Cursor 续过一次的正常号。

**`crsr_` 仍是仅会话号的备份凭证。** `DashboardService/CreateUserApiKey` 只认 `Bearer access_token`，
不要密码、不要验证码（`AccountsService::mint_api_key`，默认 90 天）。session 过期后它还能查基础用量、
走 CRSR 通道；但 `crsr_` 兑出来的是 `api_key_token` 不是 `WorkosCursorSessionToken`，**登不进 Cursor**，
切号仍要靠那把会话 JWT。

用量从各平台自己的接口拉。Cursor 这边是 dashboard 系列接口，四个桶（Bot / 总量 / Auto / API）
加两个重置时间（Bot 周额与月账期），两个都显示。

**自动配置：入库之后那五步**（`aetherhub_accounts::provision`）。日常是「邮箱 + 一把 access token」
批量粘进来，而那样的号刚进库还不能派出去——token 是 `type=web`（切号会掉登录）、没有保命的
`crsr_`、按需没开、数据保留没同意、用量是空的。这几件事过去每个号手点一遍，现在是一条流水线：

| 步 | 动作 | 跳过的条件 |
|---|---|---|
| 1 | `mint_api_key` | 已有 `crsr_` / 此刻拿不出会话 |
| 2 | `convert_web_to_session` | 已有 refresh / 已是 session 型 / token 死了 |
| 3 | `apply_on_demand`（开、不封顶） | 上游已经「开着且不封顶」/ 拿不出会话 |
| 4 | `apply_data_retention`（Fable 5 同意） | 拿不出会话（幂等，不查旧状态，从不报「已配好」） |
| 5 | `refresh_usage` | 连 `crsr_` 都没有 |

三条规矩，改动这块前先读：

- **次序不能换。** 铸 `crsr_` Key 排第一：它是保命绳，趁手上这把 token（哪怕是会死的 web token）
  还活着先铸出来，之后哪一步把 token 弄掉了还有退路。换 session 排第二：它一成功号就有了 refresh，
  后面几步从此都能重做，但它要拿网站会话去官方登录端点走一遭、有失手的可能，所以放在铸 key 之后。
  刷用量排最后，卡片上看到的才是配置完成后的终态。
- **一步失败不中断后面几步。** 「开按需」对 Apple 内购号和团队成员号会**正当地**失败（上游只让
  管理员改）。为这个把流水线停掉，等于让一个号的策略问题拖累其余几步。所以 `provision` 返回的是
  一份逐步报告（做了 / 跳过了为什么 / 失败了什么话），而不是一个 `Result`。
- **跳过要说出原因。** 每一步执行前拿**刚读出来的**账号重新判一次（`provision::decide`）：上一步会
  改 `has_refresh` / `has_api_key` / 用量快照，后面的前置条件跟着变。

批量入口 `provision_all` 与 `refresh_all` 共用同一把单飞闸和同一个号间隔（`ACCOUNT_GAP`）——两者花
的是同一份上游请求预算，各管一把闸等于让「一边刷一边配」绕过限流保护。进度逐个推
`accounts://provisioned`：一个号五步十来个请求，几十个号是分钟级的活。

入口有三个：多选操作条的「配置…」、导入弹窗的「顺手配置」（**默认不勾**——这几步会动对方账号上的
东西），以及凭证页对 web-only 号单给的「换一把桌面 session」。数据保留走 `set-user-no-zdr-model-consent`
（2026-09-19 抓包实测），排在「刷用量」之前——它改的是上游状态，得让最后那次刷新在它之后跑。

### 5.2 一个总库，两份显式使用池

这是整个账号模型里最容易搞混的一点，也是被用户反馈校正过的一点：

> 账号是**总库**；切号与网关都是用户**明确挑出来的子集**。总库统一不等于每一种使用方式都自动全量。

| 页面 | 列什么 | 动作 |
|---|---|---|
| 账号 | 号池本身 | 加 / 授权 / 查用量 / 看凭证 / 暂停 |
| 切号 | 明确加入切号池的账号，正在登的置顶 | 加入 / 移出 / 写进 Cursor IDE |
| 通道 | 用户建的通道，每条是一个平台 + 一个前缀 + 挑进来的号（§6.2） | 新建 / 改名 / 挑号 / 删除 / 设为默认 |

实现上，**`SwitchProfile` 的存在本身就是切号池的成员关系**，没有第二张会与它双写的成员表；
网关那边有两种名单，**默认都为空**：Cursor 的号池是 `lane::Roster`（一组小写邮箱，落 `settings`
表的 `gateway.members`）；其余平台的号进的是**用户建的通道**，成员按账号主键落在
`gateway_channel_members`（v26）。新加的号不进任何通道，要用户挑进来——Kiro、反重力这些号还要
切进本机 IDE 用，悄悄进了网关就会被长时间运行的客户端吃掉额度。账号自己的 `enabled` 开关在这之后
只表示「暂停」：暂停的号在哪条通道里都不接请求，但不会被移出通道。

网关池默认为空是个明确的决定。第一版让「授权过的号自动进接力队」，被否了：网关背后是
Claude Code、Codex 这类会自己跑很久的客户端，一个号被它悄悄用光、用户回到 IDE 才发现——这个
代价比多点一次「添加」贵得多，Cursor 里正登着的那个号尤其如此。

因此网关的快照里有两栏容易被忽略但很重要的数据：`missing`（名单里有、此刻拿不到凭证——登出了、
丢了 refresh token、被从号池删了）和 `available`（有凭证、没进名单）。前者在列表里留一行
「接力时跳过」加原因，用户明明加过的号不会凭空少一行；后者是「添加号」弹窗里的候选。
一个号都没有时的 503 也分两种说法：名单是空的（去加）和名单里的号都拿不到凭证（去修）。

### 5.3 多平台：展示一套，能力各自适配

四个平台的账号在界面上共用一条链：`accounts/model.ts` 的 `AccountView` →
`accounts/AccountCard.tsx`（唯一的卡片拼装）→ `accounts/AccountInspector.tsx`（统一的详情入口）。
账号库、切号池、网关池、概览都走这条链，所以「看起来差不多但能力随入口变化」的问题不会再出现。

接新平台时有几条边界要守住：

- **持久化身份是 `(platform, external_id)`**，email 只是可变的展示属性。同一个邮箱在 Cursor、
  ChatGPT、Grok 是三个账号。
- **用量是平台可辨识联合，不是一组全局 capability boolean。** Cursor 有四桶；别的平台可能只有
  一个滚动窗口。每个平台把自己的数据转成 `AccountView`，卡片对联合做穷尽处理。
  只知道一个百分比时就只画一个「总额度」，**不伪造另外三桶**；拿不到用量必须写原因，
  不能画成 0%。
- **不扩 Rust 的 `Account` 大结构继续堆可空字段**，也不把总库和使用池合表。

---

## 6. 本地网关

### 6.1 数据流

```
客户端（Claude Code / Codex / OpenCode / Grok CLI / SDK / curl）
   │  OpenAI Chat Completions · Anthropic Messages · OpenAI Responses · OpenAI Images
   ▼
server        127.0.0.1 HTTP，校验本地口令；/client/{id}/v1 带上客户端作用域（§6.8）
   ▼
inbound       各方言 → 统一中间表示（按 Anthropic Messages 建模）
   ▼
routes        有作用域时先按这个客户端的路由改写模型名（§6.8）
   ▼
channel       通道注册表选路（§6.2）
   ▼
lane          额度接力挑号 / 挑供应商（§6.3、§6.7）
   ▼
upstream      ChatGPT Codex · Grok · Kiro · ZCode · Qoder · Claude · 供应商
              （Cursor Stream 保留为不可用墓碑，不发上游）
   ▼
inbound       统一表示 → 客户端方言的 SSE（流式原样支持；供应商同协议时原样透传）
   ▼
ledger        记一行账、一条最近请求（§6.5）
```

入站先归一再桥接，而不是每种方言各写一条到每个上游的路——四种方言乘四个上游是十六条路，
归一之后是四加四。

**模型名映射**不是可选项：Claude Code 发 `claude-sonnet-4-5`、Codex 发 `gpt-5`，不映射到上游
认识的名字就是 400。`models` 模块管这件事，也支持强制所有请求走某一个模型。

**Cursor 标准对话通道自 2026-10-01 起是停用墓碑。** 当天用 16 个 session、4 个正常兑换的
`api_key_token` 与 fresh `grok_bot` 做了真上游矩阵，并重跑私有版最后成功的 H1/H2 极简请求；
外部无状态 `InferenceService/Stream` 都在首帧前被拒，`RunInference` 也明确回账号未开通。
官方 `sendPrompt + SSE` 对唯一短语确实成功，user/reply 也共用同一 requestId；但 host 生成协议明确按
agent 的 durable harness 分流：BOX 才把 `sendPrompt` 投递给 owner Sand host，TEMPORAL 则 signal 到云端
`grokBotTurnWorkflow`。当前列出的 agent 全是 `harness=temporal`，主 host 与它的 worker 在成功 turn
期间都没有执行 `InferenceService` interceptor；显式请求创建临时 BOX agent 也被服务强制成 Temporal，
随后已删除。因此这条官方成功只证明 Temporal Agent 工作流可用，不能当成本地 Stream 成功证据。
新版普通 IDE / CLI 也以 `agent.v1.AgentService/Run` 为主入口；两条 Agent 路径都缺标准中转需要的精确
tool choice、思考签名、缓存 usage 与无状态工具续轮。因此保留 Stream 编解码、3.21.13 wire schema 与真机探针，
但生产标准选路不再出网。
公开的 Cursor API/SDK 也是 Agent 工作流而非裸 Chat Completions（见
[Cursor APIs Overview](https://cursor.com/docs/api/)）。

### 6.2 通道是实体，由用户建

四个平台最初是 `Gateway` 上四个平行的字段、一条手排的 if 链选路，`/v1/models`、账本、状态快照、
Tauri 命令、前端 API 各抄一遍，加一个平台要摸十几处。现在收成一个实体：

```
Channel         = id + 平台 + 前缀集合 + 一队号（Lane）+ 一个后端（Upstream）+ 门禁（ChannelGate）
ChannelRegistry = Cursor + 用户建的通道 + Mesh + 墓碑 + 用户指定的默认通道
```

**通道是用户建的**（2026-11 起）：选一个平台、起一个前缀、挑几个号。同一个平台可以建好几条
（`claude-work` / `claude-home` 各用各的号），一个号也可以同时在几条里。以前每个平台恒有一条
通道、开着的号全部自动进队；那样「这条通道用哪些号」是隐含的，账号页的一个开关同时管着「暂停」
和「进不进网关」，通道页上没号的平台还得藏起来。现在通道表（`gateway_channels`）和成员表
（`gateway_channel_members`，按账号主键）是这件事唯一的真相，界面上看到什么网关就用什么。
老版本隐含的那些通道不迁移：升级上来和全新安装一样一条都没有，v26 迁移顺手清掉指着它们的默认通道
（Mesh 除外）和 Mesh 出借，免得新建的同名通道不声不响就被借出去；客户端路由留着，`claude/…`
落到用户新建的 Claude 通道上。手上没有通道时建的那一条顺手设成默认：出厂默认是已经停用的
Cursor 对话。

**对外目录的主键是 `{通道}/{模型}`**（`claude-work/claude-sonnet-5`），**选路只剩两条规则**，对聊天 /
生图 / 生视频一致：显式前缀强制走那条通道，不看它此刻有没有号；裸名或空模型走**用户设的默认
通道**。平台自己的前缀和别名（`claude/`、`codex/`、`xai/`、`glm/`）落到**这个平台排在最前的那条
通道**——除非另一条通道的 id 正好就是它；它们不进目录。前缀建好后不能改：客户端配置里写的就是它。

通道 id 的规矩（`platform::validate_slug`）：小写字母、数字、连字符，最长 32 个字符；不能是内置的
名字（`cursor`、`mesh`、`auto` …），也不能是**别的**平台的前缀或别名——`kiro` 拿去给 Claude 通道用，
`kiro/…` 就落错了地方。

前缀认得、通道却不在的三种情况都落到**墓碑**（`tombstone_channel`），明确拒绝并说清楚怎么办：
这个平台还没建通道（`kiro/…` → 「还没有 Kiro 通道」）、通道被删了（删除只打 `deleted_at`，前缀留作
墓碑，同名再建就把它换掉）、默认通道被删了（裸名 → 「默认通道已经不在了」）。绝不悄悄改投另一条
要花钱的通道。

建 / 改名 / 删通道时整张通道表重装（`channel::Channels`，正在听的网关、状态快照、Mesh 出借共用
这一张）：在途请求拿着旧表跑完，下一发照新表走，不重启网关、不重绑端口。号队按通道 id 跨表保留，
「当前号 / 冷却」不因为又建了一条通道就丢；只是挑号（成员变化）连表都不用换，接力队和通道表共用
同一份成员。几条通道共用一个号时各自记接力状态：一条通道里耗尽的号，另一条会再撞一次再接力，
代价是一次被吞掉的失败请求，换来的是号队之间互不牵扯。

Cursor 是这套规则里有意保留的**墓碑通道**：`cursor/…`、保存着的默认通道和旧客户端路由仍然
确定命中它，随后在取号前失败。非流式请求返回 HTTP 503；流式请求以 HTTP 200 建立 SSE 后，
返回 `code=503` 的方言错误帧并完整终结。不能简单删注册——删掉后旧前缀可能落到别的默认通道，
既泄露上下文又意外计费。Cursor 对话模型从 `/v1/models` 与模型广场隐藏；数据库里的默认值、路由、
号池一个字节不迁移，所以上游若重新开放，只需切回活跃 gate。生图走另一条 `AiService/RunGenerateImage`，
没有用 Stream 的失败替它下结论，目录与路径暂时保留。

早先还有中间一条「无前缀时按『声明拥有该模型且此刻有号』反推归属」。它猜错的时候没法解释：
同一个模型名在两条通道上都有，请求落到哪条取决于哪条恰好还有号，用户看到的是「昨天还好好的，
今天换了个上游」。现在归属写在名字里，默认通道写在设置里，两处都是用户能看见、能改的。

两条规则之外有两处例外，都不靠猜，依据都是用户亲手写下的名字：

- **供应商通道认裸名**（`ChannelGate::claims_bare`）。它的模型清单是用户自己填的（§6.7），裸名对上
  清单就是在指它，而且和此刻有没有可用的供应商无关。别的通道一律不认裸名。唯一更高优先级的
  边界是默认通道本身为平台级墓碑：此时裸名仍落到墓碑，防止旧默认静默外送；显式 `provider/…` 不受影响。
- **按客户端的作用域**（§6.8）。从 `/client/{id}/v1` 进来的请求先按这个客户端的路由改写模型名，
  改写之后才进上面这套规则；不分客户端的 `/v1` 不受影响。

默认通道和注册表分开一把锁（`share_default`）：改设置不用重建通道，也不用重启网关，
正在听的那一发下一次就照新的走。

能力按维度建模（`Capability::{Chat, Image, Video}`），不是一组布尔。视频是异步任务，状态轮询
必须回到**创建它的那个号**——任务是账号维度的，换个号去查就是 404。

前端 `gateway/channels.ts` 的摘要全部从快照算，加第五个平台时这里不用改——2026-09 加 ZCode
时兑现了这句话：新增一条通道只写了 `zcode_channel` 与它的门禁，注册表、目录、账本、状态快照、
前端摘要一处没动。现在加一个平台还要在 `platform::PLATFORMS` 里登记一行（前缀、显示名），
用户才能在「新建通道」里选到它。账号页按平台看号，`laneOf(status, 平台)` 把这个平台每条通道的
接力队并成一份；账本按通道 id 记，按账号合计时把这个平台建过的通道（含删掉的）并起来。

### 6.3 额度接力，不是负载均衡

一个用户一台机器，任何时刻一个号就够。所以策略是：**一直用当前号，额度到线才接力下一个。**

这么做的好处是会话粘性天然成立，换号频率极低，不必解析 protobuf 去做 sticky 路由。

错误分类直接决定处置，这一层的精度比看上去重要：

- `ERROR_RATE_LIMITED_CHANGEABLE` 只冷却「这个号 × 这个模型」，不牵连别的模型；
- quota / billing 类才把整个号标成耗尽；
- 未登录标失效，等用户去重新授权；
- 上游明说「指名的这个模型你出不了」时不能按限流处理——按限流每 5 分钟就会在它身上再白撞一次。

平台级停用比这些账号级错误更早：`ChannelGate::unavailable_reason()` 在 lane `acquire` 之前
产生状态 503 的错误（非流式是 HTTP 503，流式是 HTTP 200 SSE 内的 `code=503` 错误帧），
最近请求记 `account = null`，不接力、不调用上游、不把任何账号标成冷却。Cursor Stream 退役若仍按
401 处理，会一发请求连续罚掉四个本来正常的号，正是新增这道门的原因。

### 6.4 Cursor IDE 双轨 Connect-RPC 网关与标准方言边界

对外部标准客户端（`/v1/chat/completions`、`/v1/messages`、`/v1/responses`），`cursor/*` 文字推理通道保持平台级 503 停用——官方 `InferenceService/Stream` 退役后，不再把 Cursor 账号裸反代为通用 OpenAI/Anthropic Chat API（仅保留 `AgentService/RunGenerateImage` 图片生成接口），彻底规避第三方客户端系统提示词指纹与风控封号。

而对 **Cursor IDE 原生客户端**，网关通过官方命令行参数 `--test-backend-url` 零字节补丁接管 Connect-RPC 控制面与数据面（`crates/aetherhub-gateway/src/cursor/`）：

1. **控制面重写（`control_plane`）**：拦截 `GetServerConfig` 将 `agent_url_config` 钉回本地或云端网关地址，拦截 `BootstrapStatsig` 关闭 `agent_use_local_loop` 保证双端协议一致。
2. **Target 1 · Cursor → Cursor 原生直通（`native_relay`）**：官方模型及 `@Codebase` 索引、`⌘K`、FastApply、Tab 补全等辅助 RPC 自动从本地 `RelayLane` 号池（或远端 Noise E2EE Mesh 节点）取号，统一归一化 `x-cursor-checksum`、`x-client-key`、`x-session-id` 及客户端 OS/时区环境指纹，支持会话粘性与首帧前自动故障切换。
3. **Target 2 · 外部异构模型 → Cursor Composer Agent（`model_catalog` + `agent_server`）**：在 `AvailableModels` / `GetUsableModels` 动态广播 Nexus 自选模型（支持 Effort 思考强度与 Context 档位），在 `AgentService/Run` / `RunSSE + BidiAppend` 中完整驱动本地终端、文件读写编辑、目录/正则/Glob 搜索、IDE Lints 诊断、客户端本地 MCP 工具、交互式提问、Plan 模式与子代理多步循环，并与子密钥配额、RPM 与账本闭环贯通。

### 6.5 账本

方言口每处理一次请求记一行：账号、模型、routed 到的模型、成功与否、状态码、错误类别、
输入输出 token、首字延迟、总耗时、走的哪条通道。概览页的「本地用量」读的就是它。

这是**本地**账本，不上报任何地方。

账本回答「用了多少」，回答不了「这一条为什么没走我以为的那条路」：它按号记，连号都没拿到的
请求——口令不对、请求体坏了、号池空或全在冷却——在账本里没有位置。所以另有一份**最近请求**
（`reqlog`）：内存里的环形缓冲，300 条，每次尝试一行（接力换号就是两行），记客户端、要的模型、
改写后的模型、落到的通道和号、首字与总耗时，失败的留上游原话。它不进库：排障看的是刚才，
重启之后的旧明细没人看，还要为它加一张表、一次迁移。

### 6.6 ZCode：导入来的凭证，两档套餐只做一档

ZCode（智谱 GLM 编码套餐）是第五条通道，也是唯一一条**没有授权流程**的：它的官方客户端把凭证
写在 `~/.zcode/v2/credentials.json`，AES-256-GCM 加密，密钥由 `ZCODE_CREDENTIAL_SECRET` 或本机
用户名 + 主目录派生。Nexus 直接读它——自己再实现一遍 OAuth 只是把同一份凭证换条路拿到手。
代价是凭证跨机器拷不动（密钥绑本机），以及失效了只能回官方客户端重登一次，**没有刷新**。

一份凭证里可能有多档套餐，Nexus 按 `{邮箱} · {套餐}` 拆成互相独立的号——它们额度分开，
混在一条号里接力会在错误的地方判「耗尽」。

两档套餐差别不在协议在风控：

| | coding-plan | start-plan |
|---|---|---|
| 凭证 | 永久 API Key `{id}.{secret}` | OAuth JWT |
| 端点 | `api.z.ai` 直连 | `zcode.z.ai` 网关 |
| 门槛 | 无 | **每个请求**要一枚阿里云验证码票据 + 强制注入 ZCode 系统提示 |

只做了 coding-plan。start-plan 的验证码要在浏览器环境里跑阿里云的 JS SDK 才能拿到票据，
Tauri 的 WebView 理论上能做，但那是每请求一次的开销和一条会随对方前端改版而碎掉的链路——
现在这类号在导入时收下、在转发时明确报错，而不是让用户看一串看不懂的 403。

出站一律用 Anthropic Messages 方言，客户端讲 OpenAI 也照样翻过去——这是上游的形状，不是选择。

### 6.7 供应商：一把 API Key 也是一条通道

供应商（DeepSeek、Kimi、OpenRouter 或任意 OpenAI / Anthropic 兼容地址）是另一种号源：没有订阅，
只有一把按量计费的 API Key。最省事的接法是把供应商地址直接写进客户端，但那样网关看不见它——出错
不接力、不进账本、换一家就得重写配置。所以它也是通道：平台叫 `provider`，和订阅号走同一套
Channel = 前缀 + Lane + Upstream + Gate，同样由用户建、挑进来哪几家就用哪几家（便宜的一组、贵的
一组可以分成两条通道），排在最前的那条认 `provider/`：

- **门禁**是这条通道里几家模型清单的并集。清单是用户写的（从对方 `/models` 勾，或手填），不是我们猜的，
  所以裸名对上清单也归它（§6.2）；几条供应商通道都认同一个裸名时，排在前面的那条接。
- **Lane 里的「号」是一家家供应商。** 同一个模型几家都声明时，按模型粘住上次成功的那家，出错才
  换下一家，顺序就是列表顺序（「优先用它」把一家挪到最前）。冷却按错误类别分粒度：钥匙被拒整家
  停 10 分钟，余额没了整家停到上游给的重置时间（没给就 30 分钟），限流只冷「这家 × 这个模型」
  60 秒，模型不认 30 分钟，连不上 / 5xx 30 秒。
- **上游故障也换。** 订阅号的 Lane 遇到 5xx 不换号——号换了上游还是那一个，换了也白换；供应商
  换一家就是换一个上游，所以 `Lane::switch_helps_on_upstream_error` 在这里是 `true`。
- **协议一致就原样透传。** 方言口把原始请求体挂在 `ChatRequest::raw_inbound` 上；客户端方言和
  供应商的 API 格式一致时，出站只换 `model`（流式再补 `stream_options.include_usage`，好记账），
  响应帧原样回。经过中间表示走一圈，`cache_control`、`thinking` 块、`anthropic-beta` 这类
  中间表示没建模的东西就丢了——对 Claude Code 接 Anthropic 兼容的供应商，丢的正是缓存命中。
  方言不一致才翻译。
- **地址规范化。** 用户贴的常常是完整端点：`…/chat/completions`、`…/v1/messages` 一律剥掉；
  OpenAI 格式没有版本段就补 `/v1`，有（智谱的 `/api/paas/v4`）就照用；Anthropic 格式只要根地址。

表是 `key_providers`（v18），钥匙在 `secrets`，业务行只留尾号。`models_json` 装清单和停用标记，
不为停用单开一列；它最早的形状是按 Claude Code 四档各存一个模型，读老行时收成清单，写的时候仍把
第一个模型镜像进 `sonnet`，同一个库给没升级的构建读也不会读坏。

### 6.8 按客户端路由

接入以前把**裸模型名**写进客户端配置，请求一律落到全局默认通道。于是「Claude Code 走 Claude、
Codex 走 ChatGPT」不能同时成立；而且换模型就得重写配置、重启客户端。

现在一键接入写的地址带着客户端名：`http://127.0.0.1:8787/client/claude`，下面挂着和 `/v1` 完全
相同的一套方言口。每个客户端一条 `ClientRoute`（主模型、Claude 另外三档、1M 开关、写进过配置的
旧名字），存在设置 `gateway.client_routes` 里。模型名按下面的顺序改写，第一条命中就停：

1. 带通道前缀——客户端里手动指名的，原样尊重；
2. Claude Code 的档名——换成这一档配的模型，没单独配的档跟主模型；
3. 空名字，或是接入时写进过这个客户端配置的名字——主模型。路由改了、客户端还没重开，它发来的
   仍是旧名字，照样跟着新路由走；
4. 路由所在的那条通道认识这个裸名（Codex 里 `/model` 换了一个）——在这条通道上跑它；
5. 其余走主模型。

Claude Code 能「改了就生效」靠的是四档别名：配置里写的是固定的官方档名（`claude-sonnet-4-6`、
`claude-opus-4-8`、`claude-haiku-4-5`、`claude-fable-5`，1M 时带 `[1M]`），真实模型名只写进
`*_MODEL_NAME` 给 `/model` 菜单显示。`ANTHROPIC_MODEL` 不写：它会把四档压成一个，`/model` 切档
就失效了。档名里认 sonnet / opus / haiku / fable，顺序照 Claude Code 自己的分类器。

改写只动模型名，改完照旧进 §6.2 的选路；作用域外的 `/v1` 行为不变，SDK、`curl` 和
「其他客户端」的片段用的还是它——那里模型名的通道前缀就是选路本身，片段里原样保留。

---

## 7. 其余模块

### 7.1 一键接入

接入页原来只给「复制」，让用户把一段 JSON / TOML 抄回自己的配置文件。应用明明就在这台机器上、
拿得到那些文件，让人手抄是把最容易错的一步留给了人。`aetherhub-connect` 替他改，规矩是：

- **只动我们那几个键**，其余一字不改；文件本来就坏的（不是合法 JSON / TOML）**拒绝改**，
  让人自己去看；
- **动之前先备份**到 `~/.roviix/backups/clients/<tool>/` 并记一份清单；
- **可撤销**：按清单把备份拷回去；文件是我们建的就删掉；清单丢了就退回「只删我们的键」。

它只认几个字串——地址、钥匙、模型，Claude Code 多一组四档别名。从哪个号源来是 Tauri 层的事，
这个 crate 不依赖 gateway。

「写完就能用」比「写对了」多几件事，都在 `connect_apply` 里按顺序做：

1. 先把路由存进网关（§6.8），再写配置——反过来的话，客户端可能在路由还没到时就发了第一条；
2. 网关没开就开，并设成随 Nexus 启动：配置写好了、网关却没在听，是接入失败里最常见的一种；
3. 地址写 `{网关}/client/{tool}`；
4. Claude Code 额外把 `~/.claude.json` 的 `hasCompletedOnboarding` 置上，不然第一次打开会先卡在
   官方的登录引导里。

接入页读回来的不只是「写没写过」：配置里的钥匙和端口跟网关此刻的对不对得上（改过口令、换过端口
之后客户端会 401 或连不上，页上标「修复接入」）；shell 启动文件和进程环境里有没有会盖过配置文件的
变量（`ANTHROPIC_BASE_URL`、`CLAUDE_CONFIG_DIR`、`CODEX_HOME`、`OPENCODE_CONFIG`、`GROK_HOME`……），
有就说是哪个文件设的、会造成什么后果。钥匙只在 Rust 里比对，不过 IPC。

「测一下」按客户端自己的路径（`/client/{tool}/v1`、它自己的方言）发一条真请求，再从最近请求（§6.5）
里取这一条落到的通道和号——测的是和客户端完全相同的那条路，不是一条旁路。

### 7.2 游乐场

应用内的多轮对话 + 生图 / 生视频工作台，打的是**和客户端完全相同的地址、钥匙与链路**。
它的用处不是「再做一个聊天界面」，是验证这条链路此刻通不通、这个号还能不能用、这个模型输出什么样。

会话、消息、图片、视频都落本地。视频和图共用一张表与 `aetherhub-image://` 协议口，靠 MIME 区分。

### 7.3 Sand 补丁

把 Cursor IDE 内置的 Agent 面板改道到 Cursor 内部的 sand 通道，用 Grok Bot 的额度付账。决策记录、
风险与完整的规则清单在 [SAND.md](./SAND.md)。

界面上它和 CRSR 不再是两个平级页面，而是「Cursor 面板」一页里的三档之一：**原生 / CRSR / Sand**——
Agent 面板由谁付账，一个问题三个答案。盘上装着哪一档一眼可见，选哪一档只看那一档。

这里只说结构上的一点：补丁改的是 Cursor 的**代码**，切号写的是 Cursor 的**数据**。前者追着版本跑，
后者升级不失效——性质不同，所以是两个 crate、互不依赖，只共享 `aetherhub-cursor` 那层「定位 / 退出 /
启动」。锚点是压缩后的精确字符串，**版本不等一律拒装，不做模糊匹配**：拒装的代价是用不了，
模糊匹配的代价是装坏。

### 7.4 CRSR 补丁

第二条补丁通道，和 Sand 并列：只把 `applyAuthorization` 里的 Bearer 换成账号 `crsr_` User API Key
兑出来的短期票据，**不改 client-type、不改 URL、不改路由**，面板走的还是原生
`agent.v1.AgentService/Run`。决策记录在 [CRSR.md](./CRSR.md)。

它和 Sand **占同一个挂点，安装器互相拒绝同时装**，备份目录也分开（`crsr/backups` 与
`sand/backups`）——两条补丁的还原点混在一起，用户还原时就无从判断会回到哪个状态。
`aetherhub-crsr` 复用 `aetherhub-sand` 的 `layout` / `backup` / `commit` / `integrity`，自己只写注入体
和凭证，这是业务 crate 之间少数几条显式单向依赖之一。

票据续期在**注入块里自己做**，不在 Nexus 进程里：否则用户关掉 Nexus 之后 IDE 会在某个时刻突然
401，而那时他正在写代码，不会想到是另一个没开着的应用的问题。

---

## 8. 数据模型

全部在应用数据目录下的 `nexus.db` 里。业务表只存 `ref`，秘密在 `secrets` 表。

```sql
CREATE TABLE secrets (ref TEXT PRIMARY KEY, value TEXT NOT NULL, updated_at TEXT NOT NULL);

CREATE TABLE accounts (
  id TEXT PRIMARY KEY, email TEXT UNIQUE NOT NULL,
  source TEXT NOT NULL,             -- 账号从哪来
  status TEXT NOT NULL,             -- active | needs_login | dead
  archived_at TEXT,                 -- v15：归档时刻；NULL = 没归档
  note TEXT, tags TEXT,             -- tags 是 JSON array
  membership TEXT, signup_type TEXT,
  usage_json TEXT, billing_json TEXT,   -- 额度快照 / 订阅实付快照，各一口径（§8.1）
  last_checked_at TEXT, last_error TEXT,
  has_refresh INTEGER, has_password INTEGER, has_api_key INTEGER,
  created_at TEXT, updated_at TEXT
);
-- ref: acct/<id>/refresh, acct/<id>/access, acct/<id>/api_key, …

CREATE TABLE switch_profiles (      -- 切号本；与 accounts 没有外键（R1）
  id TEXT PRIMARY KEY, email TEXT UNIQUE NOT NULL,
  membership TEXT, signup_type TEXT, note TEXT,
  machine_ids_json TEXT NOT NULL,   -- 专属机器码，不是秘密
  created_at TEXT, updated_at TEXT, last_switched_at TEXT
);
-- ref: switch/<id>/auth（整套 cursorAuth/* 的 JSON）

CREATE TABLE auth_backups (id TEXT PRIMARY KEY, email TEXT, created_at TEXT, reason TEXT);
CREATE TABLE machine_original (singleton INTEGER PRIMARY KEY CHECK (singleton=1), ids_json TEXT, saved_at TEXT);
CREATE TABLE activity (id INTEGER PRIMARY KEY, at TEXT, level TEXT, scope TEXT, email TEXT, message TEXT);
CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT);
```

另有各平台账号表、供应商表、网关账本、游乐场的线程 / 消息 / 图片表。以实际迁移为准——迁移文件才是 schema
的唯一真相，这里只画个轮廓。

机器码（`MachineProfile`）**不是秘密**：它们是随机数，泄露了换一套就行，所以直接进业务表，
不走 `SecretStore`。

CRSR 通道的凭证是个例外，它**不在库里**：补丁自己要读它，而补丁是 Cursor 进程里的一段 JS，
打不开我们的 SQLite。所以它是应用数据目录下一个 `0600` 的 `crsr-agent-credential.json`
（见 [CRSR.md](./CRSR.md) §3.2）。

### 8.1 用量与账单是两本账

`usage_json` 是**额度**（还剩多少次 / 多少 token、什么时候重置），`billing_json` 是**订阅实付**
（标价、券、下次扣多少、历史发票）。两者不是同一口径，叠成一个大数会把「$0 的 Ultra」和
「花了 $21 的按需用量」说成一句糊涂话，所以抽屉里也是上下两张卡。

字段缺席一律是 `null`（未知），**不写成「没有折扣」「不会续费」**——页面改版、接口换字段的时候，
「没读到」和「确实没有」必须能分开，否则界面会拿一个猜测去骗用户。

---

## 9. 安全模型

| 面 | 做法 |
|---|---|
| 凭证静态 | 全在 `secrets` 表，**明文**；Unix 上库文件 `0600`、目录 `0700`，Windows 上靠 `%APPDATA%` 的默认 ACL（§9.1）；内存里的 token 用 `zeroize` |
| 凭证展示 | 默认打码；「显示明文」是显式动作且记活动日志 |
| IPC | 最小命令集；capabilities 白名单；主窗口不加载远程内容 |
| 切号 | 备份先行、白名单键、单事务、原始机器码永不覆盖 |
| 日志 | 邮箱走 `aetherhub_core::Email::masked()`，token 只打前后几位 |
| 供应链 | CI 里跑 `cargo audit`；锁 Tauri 与插件版本 |
| 更新 | updater minisign 签名校验；清单只走 HTTPS |
| 分发 | macOS Developer ID + 公证；Windows 代码签名（§10） |

网关只监听 `127.0.0.1`。同一台机器上的其他进程能访问它，这是预期行为而不是漏洞——
网关的意义就是给本机的客户端用。

### 9.1 秘密为什么不进钥匙串

最初的决定是「凭证一律进 OS 钥匙串」，代价那一栏只写了「未签名应用会反复弹授权」。
这个代价被低估了两次。

**第一次是数量。** 钥匙串条目绑定创建它的二进制的**代码身份**，ad-hoc 签名的开发构建每重建
一次身份就变一次；而条目数随账号线性增长——一个号三条凭证，二十几个号就是六七十条，
重建一次就是六七十个授权弹窗。于是它们先挪进了本地库。

**第二次是剩下的那一条。** 只留一条会话 token 在钥匙串里，理由是「就一条，值得让操作系统看着」。
但为这一条 token 养着的东西是：`keyring` 依赖（连带 macOS 的 `security-framework`、Linux 的
secret-service + zbus、Windows 原生后端）、启动时的后端探活、`AppState` 上的状态字段、
IPC 里的三个字段、两处界面横幅、一个专用错误码，以及一整套平台文案。

这笔账算不平，而且**分开放并没有换来相应的安全**：这条 token 保护的东西和同一个库文件里那
六七十条凭证是同一个信任域。能读到库文件的人已经拿走了整个号池，把一条 token 挪去钥匙串挡不住
这个攻击者，只是让代码看起来更负责。它的成本却是真实且每天发生的。

于是钥匙串整条去掉，`SqliteSecrets` 成为唯一后端。

**代价说在明处：库文件就是凭证文件。** `Db::open` 把它和所在目录收到 `0600` / `0700`，
但拿得到这个文件的人就拿得到全部凭证。这里没有加密——密钥若跟密文放在一起只是好看，
真要防得住就得进钥匙串，那就绕回了不走钥匙串的原因。**这是一个明确的取舍，不是疏忽。**

**`0600` / `0700` 只在 Unix 上成立。** 收权限的那几处都是 `#[cfg(unix)]`，Windows 上一律不动
文件——那边靠的是 `%APPDATA%` 在用户配置文件下的默认 ACL（同机其他标准用户读不到，管理员和
本用户自己的任何进程读得到）。结论是一样的「同一台机器上信任本用户」，但**不要以为 Windows 上
有一层等价的 chmod**。CRSR 的凭证文件同理。

将来若要真正加密，正确的做法是用户口令派生的主密钥（KDF），而不是把钥匙串接回来。

导出文件（账号导出、整库备份）同样是明文，应用会持续警告。理由相同。

---

## 10. 构建、签名、发布

本地开发与工程检查见 [README「从源码构建」](../README.md#从源码构建)。

发布由 `v*` 标签触发 [`release.yml`](../.github/workflows/release.yml)：两个平台构建 → 有证书就
签名并公证 → 校验产物（macOS 还要验双架构与 stapler）→ 生成 SHA-256 / MD5 与 updater 用的
`latest.json` → 发到 GitHub Releases。

**updater 的签名密钥对是硬要求**，没有它更新器无法验证来源，workflow 会直接失败。
代码签名证书是可选的：两平台证书齐全时发签名正式版（进入自动更新），否则发 Preview
（只能手工下载）。

macOS 上有一条不显然的依赖：**不签名的包拿不到系统「App 管理」权限，Sand 补丁装不上**。
本地构建脚本 `scripts/build-dmg.sh` 因此会用本机钥匙串里的证书签，没有就造一张自签的。
自签只在本机可用，不等于公证。

CI（[`ci.yml`](../.github/workflows/ci.yml)）里有一个单独的 `check-windows` job 跑同样的 clippy
与测试。这不是冗余：平台分支的代码（`tasklist` / `taskkill`、`%APPDATA%` 路径、只读属性）
在 Linux 上一行都编不到，少了它「CI 绿」只代表 macOS 能用。

---

## 11. 已知取舍

写在这里的都是**有意为之**，报 issue 之前请先读一遍：

- **凭证明文存在本地 SQLite。** 见 §9.1。
- **网关监听 `127.0.0.1`，同机进程可访问。** 这是它存在的意义。
- **账号导出文件含明文凭证。** 应用持续警告，用完就删。
- **Sand 与 CRSR 补丁会修改 Cursor 的应用文件。** 幂等、可逆、带版本护栏，但仍是对第三方软件的
  改动，Cursor 升级后要重装。两条占同一挂点，只能装一条。
- **用的是各平台的非公开客户端接口。** 这可能违反对应平台的服务条款，账号有被限流或封禁的
  风险。不要用在你不能承受损失的账号上。
- **只支持 macOS 与 Windows。**
- **锚点精确匹配，版本不等就拒装。** 宁可用不了，不可装坏。
