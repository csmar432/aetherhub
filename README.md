<div align="center">

<img src="apps/desktop/src-tauri/icons/128x128@2x.png" width="96" alt="AetherHub 灵枢网关 Logo" />

# AetherHub（灵枢网关）

**开源本地统一单 Key 多厂商 AI 路由网关 · 原生 Grok Bot 反代 · WorkBuddy / 豆包 / Antigravity / GPT 防风控号池中枢**

只需 **1 个本地地址 + 1 条网关 Key**，即可将 **Antigravity（反重力）、ChatGPT / Codex、Grok Bot 原生反代、WorkBuddy、豆包、Claude、Cursor、Kiro、DeepSeek、硅基流动、OpenRouter、智谱、百炼、火山方舟、Kimi** 全部聚合为标准 OpenAI / Anthropic 接口，支持同名模型优先级路由与跨通道自动容灾。

[![Release](https://img.shields.io/github/v/release/csmar432/nexus?include_prereleases&sort=semver&style=flat-square)](https://github.com/csmar432/nexus/releases/latest)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg?style=flat-square)](./LICENSE)
![Platform](https://img.shields.io/badge/Platform-macOS%20universal%20%7C%20Windows%20x64-lightgrey?style=flat-square)

[**📥 下载最新版 AetherHub (macOS / Windows)**](https://github.com/csmar432/nexus/releases/latest)

</div>

---

## 核心特性

### 1. 统一单 Key 多厂商聚合网关 & 同名模型优先级路由
- 客户端仅需填 **1 个本地地址（`http://127.0.0.1:8787/v1`）+ 1 条网关 Key**，`/v1/models` 自动聚合全部已联通厂商的模型；
- 同名多源模型（例如多个厂商同时提供 `claude-opus-4-6`、`claude-sonnet-4-6`、`deepseek-r1`、`gpt-5`）可在 **「通道 → 模型优先级」** 中可视化调整渠道顺序（↑/↓ 热生效，无需重启网关）；
- 当最高优先级渠道出现限流、额度满、5xx 或超时（且尚未向客户端输出字节）时，自动无缝故障转移（Failover）至下一个联通渠道。

### 2. 本机 Grok Bot 原生反代（`grokbot/`）
- 纯 Rust 内置 `GrokBotService` 协议与 **Opus 5.5 三档系统提示词保真引擎**（`native` / `passthrough` / `strip`，支持请求头 `x-grok-system-mode` 覆盖）；
- 自动复用已导入的 Cursor / Grok Build 账号池，无需额外运行 Node 进程，开箱即暴露 `claude-opus-5-5`、`grok-bot-new`、`opus`、`claude-opus-4-6`。

### 3. WorkBuddy / 豆包独立号池 + 7 大高性价比划算渠道
- **WorkBuddy 号池（`workbuddy/`）**：原生协议支持国内版（`copilot.tencent.com`）与国际版（`workbuddy.ai`），支持多行批量导入 `token` / `token::uid` / `备注----token::uid` 并自动多号轮换接力；
- **豆包号池（`doubao/`）**：原生网页端工作模式协议，支持多行 `Cookie` 批量导入与 `doubao-seed-2.0-pro` / `deepseek-r1` / `deepseek-v3` 多号轮换；
- **7 大高性价比划算渠道一键速导**：在 **「通道 → 融合号池」** 中内置 DeepSeek 官方、硅基流动 SiliconFlow、OpenRouter、智谱 BigModel (GLM)、阿里云百炼 (Qwen)、火山方舟 (豆包 API)、Kimi / Moonshot，每行粘贴一把 Key 即可组建多 Key 接力号池。

### 4. Antigravity（反重力）& ChatGPT / Codex（GPT）防风控保险体系
- **出口 IP & 地区风控体检**：在 **「通道 → 线路与风控」** 一键探测直连或代理节点的真实出口 IP、国家/地区、机房与延迟，自动提示 `US/JP/SG/TW/UK/DE` 推荐线路与受限地区预警；
- **单号单线固定代理分配**：一键按策略（仅给未绑定号分配 / 全平台均衡重排）为 Antigravity / ChatGPT / Cursor / Claude / Kiro 分配固定出站线路，账号独立 HTTP 连接池与 Cookie 罐互不串线；
- **账号级固定机器码锁定**：为重点账号锁定 64 位 `machineId`，出站指纹恒定不漂移；
- **防风控会话粘性 & 自由格式导入**：同会话锁同号保 Prompt Cache 命中；导入解析全面兼容多横杠（`----`/`---`/`--`）、`|`、`\t`、`,`、JSON、`Bearer `、`refresh_token=` 与 Google `1//` 令牌。

---

## 快速安装

- **macOS（Apple Silicon & Intel 通用包）**：下载最新 Release 中的 `AetherHub_<版本>_macOS_universal.dmg`，拖入「应用程序」。如遇未公证拦截，在终端执行：
  ```bash
  xattr -cr /Applications/AetherHub.app
  ```
- **Windows（64 位）**：下载最新 Release 中的 `AetherHub_<版本>_Windows_x64-setup.exe` 双击安装即可。

> **无损升级说明**：若本机此前安装过旧版本，首次启动 AetherHub 时会自动只读继承原账号库与全部网关设置，已有账号与配置零丢失。
