<div align="center">

<img src="apps/desktop/src-tauri/icons/128x128@2x.png" width="96" alt="AetherHub 灵枢网关 Logo" />

# AetherHub（灵枢网关）

**开源本地统一单 Key 多厂商 AI 路由网关 · 17 大主流订阅与编码号池中枢 · 防风控多端口代理分配 · 无头服务 `aetherhubd`**

只需 **1 个本地地址（`http://127.0.0.1:8787/v1`）+ 1 条网关 Key**，即可将 **7 大主流订阅 + 10 大内置福利/编码号池 + 自定义 OpenAI / Anthropic / Gemini API 通道** 聚合成标准 OpenAI / Anthropic 接口，支持同名模型优先级容灾、隔离无痕 WebView 登录、Clash 多端口节点分级分配与实时配额签到账本。

[![Release](https://img.shields.io/github/v/release/csmar432/nexus?include_prereleases&sort=semver&style=flat-square)](https://github.com/csmar432/nexus/releases/latest)
[![CI](https://img.shields.io/github/actions/workflow/status/csmar432/nexus/ci.yml?branch=main&style=flat-square)](https://github.com/csmar432/nexus/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg?style=flat-square)](./LICENSE)
![Platform](https://img.shields.io/badge/Platform-macOS%20universal%20%7C%20Windows%20x64%20%7C%20Linux%20(aetherhubd)-lightgrey?style=flat-square)
[![LLMs.txt](https://img.shields.io/badge/GEO-llms.txt-10b981?style=flat-square)](./llms.txt)

[**📥 下载最新版 AetherHub v0.12.0 (macOS / Windows)**](https://github.com/csmar432/nexus/releases/latest) · **中文** · [English](./README.en.md) · [更新日志](./CHANGELOG.md)

</div>

> **仓库地址说明**：当前 Release 下载与应用内更新地址指向 [`csmar432/nexus`](https://github.com/csmar432/nexus/releases/latest)；仓库后续更名为 `csmar432/aetherhub` 时，GitHub 会自动保持无缝重定向，不影响现有安装与自动更新。

---

## 核心特性（v0.12.0）

### 1. 统一单 Key 多厂商聚合网关 & 同名模型优先级容灾
- **单一入口全协议兼容**：客户端仅需填写 `http://127.0.0.1:8787/v1` 与 1 条网关 Key，完整支持 OpenAI Chat Completions（`/v1/chat/completions`）、OpenAI Responses（`/v1/responses`）、Anthropic Messages（`/v1/messages` + `count_tokens`）与图片生成（`/v1/images/generations`），`/v1/models` 自动聚合全部已联通渠道模型。
- **同名模型优先级热编排 & 自动容灾**：当多个渠道同时提供 `claude-opus-4-6`、`claude-sonnet-4-6`、`gpt-5`、`deepseek-r1` 等同名模型时，可在 **「通道 → 模型优先级」** 拖拽/调整首选与兜底顺序（热生效、免重启）。当首选渠道触发 429 限流、额度耗尽、5xx 或超时（且尚未向客户端输出字节）时，无缝故障转移（Failover）至下一可用通道。
- **同级融合号池 & 会话粘性**：同一通道内按会话粘性锁定健康账号以最大化上游 Prompt Cache 命中率，单飞刷新锁（Singleflight）避免并发重复换票。

### 2. 17 大全栈通道 + 自定义三协议 API 号池

| 分类 | 通道 | 认证方式与亮点 |
| :--- | :--- | :--- |
| **7 大旗舰订阅** | **Cursor** | 三组独立会话池隔离 + 内置纯 Rust **Grok Bot** 原生反代（`claude-opus-5-5` / `grok-bot-new` 等）+ 零补丁 Connect-RPC 双轨接管 + 独立切号本 |
| | **ChatGPT / Codex** | 官方 OAuth / Loopback / 批量会话 JSON，支持 Codex 桌面端 & CLI 安全冷切号与每账号固定 3-UUID 机器码 |
| | **Antigravity（反重力）** | Google OAuth / `1//` 令牌导入，支持 Gemini / Claude / GPT 多额度桶分流与本机 IDE 切号 |
| | **Claude** | Web OAuth / 凭证导入，BoringSSL 原生 TLS ClientHello 指纹，完整支持 Thinking 与 Prompt Caching |
| | **Kiro** | AWS SSO / CLI Token 导入，高并发编码模型跨协议工具调用 |
| | **Qoder** | 个人访问令牌（PAT），支持国际版 / 国内版独立端点直连 |
| | **ZCode（智谱 GLM）** | 自动扫描本机 `~/.zcode` 加密凭证，个人与团队额度池分离 |
| **10 大内置福利/编码号池** | **WorkBuddy / CodeBuddy / CodeBuddy CLI** | 支持国内版与国际版、可选出口面（IDE / CLI）、JWT 只读过期守卫、单号 24h 冷却，支持 **WorkBuddy 5.13+ `$wbEncrypted:1` AES-256-GCM** 本地凭据自动解密 |
| | **豆包 & 豆包工作（Doubao / Doubao Work）** | 网页端与工作模式原生协议，支持多行 Cookie 批量导入与 `doubao-seed-2.0-pro` / `deepseek-r1` 多号轮换 |
| | **Trae IDE / SOLO** | 隔离 WebView / 本地客户端雷达导入与自动池化 |
| | **华为云 CodeArts** | 原生协议适配，一键导入与统一网关调度 |
| | **Loomy** | 隔离无痕登录与内置配额池化调度 |
| | **QuWork** | 隔离登录接入与多号自动接力 |
| | **商汤小浣熊（SenseTime Raccoon）** | 微信扫码 / 短信验证码 / 隔离 WebView 登录，原生协议直连 |
| | **美团 CatPaw** | 隔离登录导入与多账号自动轮换 |
| | **Kimi Code** | 隔离无痕登录 / Token 导入，低延迟编程模型接入 |
| | **Amazon Quick** | 原生协议接入与统一多模型池化 |
| **自定义 API 通道** | **OpenAI / Anthropic / Gemini 兼容接口** | 内置 DeepSeek 官方、硅基流动 SiliconFlow、OpenRouter、智谱 BigModel、阿里云百炼、火山方舟、Kimi / Moonshot 等高性价比预设，每行粘贴一把 Key 即可组建多 Key 接力池 |

### 3. 隔离无痕 WebView + 全栈官方登录流
- 内置独立沙箱化 **无痕 WebView 登录器**（每个登录会话独立 Cookie / Storage 分区，退出即清空），彻底杜绝与宿主机默认浏览器已有登录态串号。
- 原生打通 **官方 OAuth / 本地 Loopback 回调 / PKCE + DPoP 安全交换 / 微信扫码（WeChat QR）/ 手机短信验证码（SMS）** 等多种认证链路，自由格式粘贴导入同时兼容 `----`/`|`/`\t`/JSON/`Bearer ` 等常见分隔格式。

### 4. Clash Verge Rev 多端口节点导入 + S/A/B/C/F 分级 + 智能线路分配器
- **一键导入 Clash Verge Rev 多端口代理**：自动扫描并导入 Clash Verge Rev 多监听端口节点列表，无需逐条手填 SOCKS5/HTTP 地址。
- **真实出口 IP 体检与 S/A/B/C/F 节点质量分级**：自动检测每个节点的真实出口 IP、国家/地区归属、ASN 机房属性与往返延迟，给出 **S / A / B / C / F** 综合风控评级并标记受限地区。
- **1:1 独享绑定 & 低配额溢出智能分配器**：支持 **1:1 账号独享固定线路**（每账号独立 HTTP 连接池与 Cookie 罐，互不串线）以及 **低配额溢出自动接力调度**，兼顾防风控与节点利用率。

### 5. 实时配额监控 & 每日签到保活账本
- 统一刷新并展示全部 17 大通道的实时额度、余额、剩余次数与重置周期，异常/限流/封禁状态自动隔离。
- 内置 **每日签到与保活任务账本（Daily Check-in & Keepalive Ledger）**，记录各号池每日签到领取结果、耗时与错误诊断，支持一键补签与周期巡检。

### 6. 多账号身份隔离 & 本地客户端雷达
- **账号级固定机器码与出站指纹锁定**：为重点账号绑定独立 64 位 `machineId` 及 3-UUID 组合，避免切换或并发调用引发设备指纹漂移。
- **本地客户端雷达（Local Client Radar）**：一键扫描本机已安装的 IDE 与桌面客户端凭据并安全导入，完整支持 **WorkBuddy 5.13+ `$wbEncrypted:1` AES-256-GCM** 加密存储解密、Cursor、Codex、Antigravity、ZCode 等本地凭证识别。
- **端到端加密（`Noise_X`）Mesh 共享与子密钥分账**：支持无公网 IP 跨设备安全出借通道、按通道倍率计费的子密钥（Sub-Keys）与无头服务端 `aetherhubd` + 内嵌 Web 管理台。

---

## 快速安装

### macOS（Apple Silicon & Intel 通用包）
1. 前往 [GitHub Releases](https://github.com/csmar432/nexus/releases/latest) 下载 `AetherHub_0.12.0_macOS_universal.dmg`。
2. 打开镜像并将 **`AetherHub.app`** 拖入「应用程序（`/Applications`）」。
3. 社区版采用 ad-hoc 代码签名，未经 Apple Developer ID 公证。若 macOS 提示「已损坏，无法打开」或被 Gatekeeper 拦截，请在终端执行：
   ```bash
   xattr -cr /Applications/AetherHub.app
   ```
   也可运行仓库内的修复脚本：`bash scripts/macos-fix-quarantine.sh`。

### Windows（64 位）
1. 前往 [GitHub Releases](https://github.com/csmar432/nexus/releases/latest) 下载 `AetherHub_0.12.0_Windows_x64-setup.exe`。
2. 双击运行安装程序即可完成安装（如 SmartScreen 提示未知发布者，点击「更多信息 → 仍要运行」）。

### 无头服务端 `aetherhubd`（Linux / Docker / NAS）
```bash
# Docker Compose 一键启动（自动内嵌 Web 管理台 :8788 与网关 :8787）
docker compose -f deploy/docker-compose.server.yml up -d --build

# 或直接使用 aetherhubd CLI
aetherhubd serve --bind 127.0.0.1 --port 8787 --admin-port 8788
aetherhubd admin-token        # 查看 Web 管理台登录令牌
aetherhubd service install    # 安装为 systemd / launchd 后台守护服务
```

> **旧版零丢失无损迁移**：若本机曾安装过旧版，首次启动 **AetherHub** 时会自动只读继承原有 SQLite 数据库、全部账号凭证与网关设置，零丢失无缝升级。

---

## 从源码构建

### 环境要求
- **Node.js** >= 22
- **Rust** >= 1.85（stable，含 `clippy`、`rustfmt`）
- **Tauri v2** 对应系统编译依赖（参见 [Tauri Prerequisites](https://v2.tauri.app/start/prerequisites/)）

### 开发与构建命令
```bash
git clone https://github.com/csmar432/nexus.git aetherhub
cd aetherhub

# 启动桌面端热重载开发模式
cd apps/desktop && npm ci && npm run dev

# 构建本机签名 macOS DMG（自动创建/复用 "AetherHub Local Signing" 证书）
./scripts/build-dmg.sh --install

# 构建单二进制无头服务端 aetherhubd（自动内嵌 dist-web）
./scripts/build-server.sh

# 运行完整质量门禁
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cd apps/desktop && npm run build:vite && npm run build:web && npm test
```

---

## 致谢与免责声明

- 本项目基于开源 MIT 项目 [`roviix/nexus`](https://github.com/roviix/nexus) 演进而来，完整保留原 MIT 许可与版权声明，详见 [`FORK_CHANGES.md`](./FORK_CHANGES.md)。
- AetherHub 仅用于个人学习、技术研究与合规的多设备工作流编排，所有账号凭证均加密或以严格权限（`0700`/`0600`）仅保存于用户本地设备，无云端账号、零遥测上报。请遵守各上游服务条款，切勿用于自动化滥用或未经授权的商业转售。
- 按 [MIT License](./LICENSE) 开源分发，不提供任何形式担保。
