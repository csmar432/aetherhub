<div align="center">

<img src="apps/desktop/src-tauri/icons/128x128@2x.png" width="96" alt="AetherHub Logo" />

# AetherHub（灵枢网关）

**Open-Source Local Unified Single-Key AI Gateway · 17 Native Channels & Coding Pools · Clash Multi-Port Risk-Graded Proxy Allocator · Headless `aetherhubd`**

Aggregate **7 major AI subscriptions + 10 built-in coding/credit pools + custom OpenAI / Anthropic / Gemini API channels** behind **1 local endpoint (`http://127.0.0.1:8787/v1`) and 1 gateway key**—with model-priority failover, isolated incognito WebView logins, S/A/B/C/F proxy grading, and live quota & daily check-in ledgers.

[![Release](https://img.shields.io/github/v/release/csmar432/nexus?include_prereleases&sort=semver&style=flat-square)](https://github.com/csmar432/nexus/releases/latest)
[![CI](https://img.shields.io/github/actions/workflow/status/csmar432/nexus/ci.yml?branch=main&style=flat-square)](https://github.com/csmar432/nexus/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg?style=flat-square)](./LICENSE)
![Platform](https://img.shields.io/badge/Platform-macOS%20universal%20%7C%20Windows%20x64%20%7C%20Linux%20(aetherhubd)-lightgrey?style=flat-square)
[![LLMs.txt](https://img.shields.io/badge/GEO-llms.txt-10b981?style=flat-square)](./llms.txt)

[**📥 Download Latest AetherHub v0.12.0 (macOS / Windows)**](https://github.com/csmar432/nexus/releases/latest) · [中文](./README.md) · **English** · [Changelog](./CHANGELOG.md)

</div>

> **Repository URL Note**: Release downloads and in-app updater endpoints currently point to [`csmar432/nexus`](https://github.com/csmar432/nexus/releases/latest). When renamed to `csmar432/aetherhub`, GitHub preserves automatic transparent redirects so existing installs and updates continue working seamlessly.

---

## Key Features (v0.12.0)

### 1. Unified Single-Key Multi-Vendor Gateway & Model Priority Failover
- **One Localhost Port, Full Protocol Translation**: Point any client to `http://127.0.0.1:8787/v1` with a single gateway key. Serves **OpenAI Chat Completions** (`/v1/chat/completions`), **OpenAI Responses** (`/v1/responses`), **Anthropic Messages** (`/v1/messages`, `count_tokens`), and **OpenAI Images** (`/v1/images/generations`), while `/v1/models` aggregates every active channel.
- **Hot-Editable Model Priority & Seamless Failover**: When multiple providers serve the same model (`claude-opus-4-6`, `claude-sonnet-4-6`, `gpt-5`, `deepseek-r1`, etc.), reorder primary/fallback channels live under **Channels → Model Priority** without restarting. On 429 rate limits, exhausted quota, 5xx errors, or timeouts (before bytes are flushed), requests fail over transparently to the next healthy channel.
- **Sticky Session Relay & Singleflight Refresh**: Pins active sessions to the same healthy account to preserve upstream prompt caches, deduplicating concurrent token refreshes.

### 2. All 17 Built-In Channels + Custom Multi-Protocol API Pools

| Group | Channel | Auth & Highlights |
| :--- | :--- | :--- |
| **7 Major Subscriptions** | **Cursor** | 3-group isolated session pools + native Rust **Grok Bot** relay (`claude-opus-5-5`, `grok-bot-new`) + zero-patch dual-track Connect-RPC takeover + account switcher |
| | **ChatGPT / Codex** | Official OAuth / Loopback / batch session JSON, safe cold switcher for Codex Desktop & CLI with pinned per-account 3-UUID machine IDs |
| | **Antigravity** | Google OAuth / `1//` refresh token pools, Gemini / Claude / GPT quota bucket routing + local IDE switcher |
| | **Claude** | Web OAuth / credential import, native BoringSSL TLS ClientHello fingerprint, Thinking budgets & Prompt Caching |
| | **Kiro** | AWS SSO / CLI token import with cross-protocol tool calling |
| | **Qoder** | Personal Access Token (PAT) with dedicated Global and CN endpoints |
| | **ZCode (Zhipu GLM)** | Auto-imports local `~/.zcode` encrypted credentials with Individual & Team quota pools |
| **10 Built-In Coding / Credit Pools** | **WorkBuddy / CodeBuddy / CodeBuddy CLI** | CN & Global endpoints, selectable exit surface (IDE / CLI), read-only JWT `exp` guard, 24h single-account cooldown, and **WorkBuddy 5.13+ `$wbEncrypted:1` AES-256-GCM** local credential decryption |
| | **Doubao & Doubao Work** | Native web & work-mode protocols, multi-line Cookie batch import, `doubao-seed-2.0-pro` / `deepseek-r1` rotation |
| | **Trae IDE / SOLO** | Isolated WebView / local client radar import & pooled routing |
| | **Huawei Cloud CodeArts** | Native adapter integrated across gateway, desktop, and `aetherhubd` |
| | **Loomy** | Isolated incognito login & pooled quota scheduling |
| | **QuWork** | Isolated login onboarding & automatic multi-account relay |
| | **SenseTime Raccoon** | WeChat QR / SMS / isolated WebView login with native protocol bridge |
| | **Meituan CatPaw** | Isolated login onboarding & multi-account rotation |
| | **Kimi Code** | Isolated WebView / token import for low-latency coding models |
| | **Amazon Quick** | Native adapter wired into unified model routing |
| **Custom API Channels** | **OpenAI / Anthropic / Gemini Formats** | One-click presets for DeepSeek, SiliconFlow, OpenRouter, Zhipu BigModel, Alibaba Bailian, Volcengine Ark, Kimi/Moonshot, or any custom endpoint—paste one key per line for multi-key failover |

### 3. Isolated Incognito WebView & Full Official Auth Flows
- Built-in sandboxed **Incognito WebView** gives every login session an isolated cookie/storage partition, preventing cross-account contamination with your system browser.
- Supports **Official OAuth**, **Localhost Loopback**, **PKCE + DPoP**, **WeChat QR**, and **SMS Verification**, plus flexible batch text/JSON importers (`----`, `|`, `\t`, JSON, `Bearer `, `1//`).

### 4. Clash Verge Rev Multi-Port Import, S/A/B/C/F Node Grading & Smart Allocator
- **Clash Verge Rev Multi-Port Import**: Auto-discovers and imports multi-port proxy listeners directly from Clash Verge Rev.
- **Exit-IP Risk Probe & S/A/B/C/F Grading**: Probes real exit IP, country/region, datacenter/residential ASN traits, and latency—assigning **S / A / B / C / F** quality grades and flagging restricted regions.
- **1:1 Exclusive Binding & Low-Quota-Overflow Smart Allocator**: Supports strict 1:1 per-account proxy pinning (isolated HTTP connection pool + cookie jar per account) as well as automatic overflow scheduling when account quota runs low.

### 5. Live Quota Monitoring & Daily Check-In Ledger
- Real-time quota, credit balance, and reset-window tracking across channels with automatic isolation of rate-limited or expired accounts.
- Built-in **Daily Check-in & Keepalive Ledger** logs automated daily check-ins, success/failure diagnostics, and one-click retries.

### 6. Multi-Account Identity Isolation & Local Client Radar
- **Pinned Per-Account Machine IDs**: Locks 64-char `machineId` / 3-UUID fingerprints per account to avoid device drift.
- **Local Client Radar**: Scans and imports existing local desktop/CLI credentials safely—including **WorkBuddy 5.13+ `$wbEncrypted:1` AES-256-GCM** encrypted store decryption alongside Cursor, Codex, Antigravity, and ZCode.
- **E2EE `Noise_X` Mesh, Sub-Keys & Headless `aetherhubd`**: Share idle channels across devices with zero public IP, issue rate-multiplied `nx-...` sub-keys, or run headless `aetherhubd` with the embedded Web Admin UI.

---

## Quick Installation

### macOS (Apple Silicon & Intel Universal)
1. Download `AetherHub_0.12.0_macOS_universal.dmg` from [GitHub Releases](https://github.com/csmar432/nexus/releases/latest).
2. Open the DMG and drag **`AetherHub.app`** into `/Applications`.
3. Community builds use ad-hoc signing without paid Apple Developer ID notarization. If macOS Gatekeeper reports `"AetherHub" is damaged and can't be opened`, run:
   ```bash
   xattr -cr /Applications/AetherHub.app
   ```
   Or use the helper script: `bash scripts/macos-fix-quarantine.sh`.

### Windows (64-bit)
1. Download `AetherHub_0.12.0_Windows_x64-setup.exe` from [GitHub Releases](https://github.com/csmar432/nexus/releases/latest).
2. Run the installer (if SmartScreen warns about an unrecognized app, click **More info → Run anyway**).

### Headless Server `aetherhubd` (Linux / Docker / NAS)
```bash
# Docker Compose (bundles gateway :8787 and embedded Web Admin :8788)
docker compose -f deploy/docker-compose.server.yml up -d --build

# Or run aetherhubd CLI directly
aetherhubd serve --bind 127.0.0.1 --port 8787 --admin-port 8788
aetherhubd admin-token        # Print Web Admin token
aetherhubd service install    # Install systemd / launchd daemon
```

> **Zero-Loss Upgrade**: Upgrading from older versions automatically inherits your existing local SQLite account database and gateway configuration on first launch with zero data loss.

---

## Building from Source

### Prerequisites
- **Node.js** >= 22
- **Rust** >= 1.85 stable (`clippy`, `rustfmt`)
- **Tauri v2** OS dependencies ([Tauri Prerequisites](https://v2.tauri.app/start/prerequisites/))

### Build & Verification Commands
```bash
git clone https://github.com/csmar432/nexus.git aetherhub
cd aetherhub

# Desktop app hot-reload dev mode
cd apps/desktop && npm ci && npm run dev

# Build locally signed macOS DMG (uses/creates "AetherHub Local Signing" cert)
./scripts/build-dmg.sh --install

# Build single-binary headless server aetherhubd (embeds dist-web)
./scripts/build-server.sh

# Full CI verification gates
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cd apps/desktop && npm run build:vite && npm run build:web && npm test
```

---

## Attribution & Disclaimer

- Evolved from the MIT-licensed open-source project [`roviix/nexus`](https://github.com/roviix/nexus) while preserving the original MIT license and attribution. See [`FORK_CHANGES.md`](./FORK_CHANGES.md) for details.
- All credentials and logs stay strictly on your local device (`0700`/`0600` permissions on macOS/Linux; user ACL on Windows) with zero cloud accounts and zero telemetry.
- Intended for personal study, engineering research, and authorized multi-device workflows. Users are responsible for complying with upstream Terms of Service. Distributed "AS IS" under the [MIT License](./LICENSE).
