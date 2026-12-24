# AetherHub（灵枢网关）演进与上游溯源说明

## Upstream Origin & Attribution

- **Upstream Repository**: [roviix/nexus](https://github.com/roviix/nexus)
- **Upstream Baseline**: [`v0.10.2`](https://github.com/roviix/nexus/releases/tag/v0.10.2) (`85f3228`)
- **License**: MIT (unchanged; original copyright and attribution in [`LICENSE`](./LICENSE) are fully preserved)
- **Current Brand & Version**: **AetherHub（灵枢网关）`v0.12.0`**

---

## Major Evolution from `roviix/nexus@v0.10.2` to `AetherHub v0.12.0`

1. **Full Rebrand & Zero-Loss Migration (`v0.11.0`–`v0.12.0`)**:
   - Unified all workspace crates (`crates/aetherhub-*`), Tauri desktop bundle (`AetherHub.app` / `com.aetherhub.app`), headless daemon (`aetherhubd`), CI/release artifacts (`AetherHub_<ver>_macOS_universal.dmg`, `AetherHub_<ver>_Windows_x64-setup.exe`), and local macOS signing scripts (`AetherHub Local Signing`).
   - Preserves automatic read-only inheritance of legacy SQLite databases and gateway configurations on first launch.
2. **17 Built-In Channels + Custom 3-Protocol API Pools**:
   - **7 Major Subscriptions**: Cursor (3-group isolated sessions + native Rust `Grok Bot` relay), ChatGPT/Codex (safe cold switcher + per-account pinned 3-UUID machine IDs), Antigravity, Claude, Kiro, Qoder, ZCode.
   - **10 Built-In Coding / Credit Pools**: WorkBuddy / CodeBuddy / CodeBuddy CLI (CN/Global + selectable exit surface + WorkBuddy 5.13+ `$wbEncrypted:1` AES-256-GCM decryption), Doubao & Doubao Work, Trae IDE / SOLO, Huawei Cloud CodeArts, Loomy, QuWork, SenseTime Raccoon, Meituan CatPaw, Kimi Code, Amazon Quick.
   - **Custom API Channels**: OpenAI, Anthropic, and Gemini formats with one-click presets for DeepSeek, SiliconFlow, OpenRouter, Zhipu BigModel, Alibaba Bailian, Volcengine Ark, and Kimi/Moonshot.
   - Removed deprecated standalone `aetherhub-grok` / `Grok Build` channel (superseded by Cursor + native `Grok Bot`).
3. **Unified Single-Key Multi-Vendor Gateway & Priority Failover**:
   - Visual primary/fallback model-priority routing and equal-tier fusion pools with automatic zero-byte-flushed failover on 429, quota exhaustion, 5xx, or timeout.
4. **Isolated Incognito WebView & Full Auth Flows**:
   - Sandboxed per-session incognito WebView plus official OAuth, Loopback, PKCE + DPoP, WeChat QR, and SMS verification login flows.
5. **Clash Verge Rev Multi-Port Import, S/A/B/C/F Grading & Smart Allocator**:
   - Imports Clash Verge Rev multi-port proxy nodes, probes real exit IP / region / ASN / latency for S/A/B/C/F quality grades, and supports 1:1 exclusive per-account binding and low-quota-overflow scheduling.
6. **Live Quota & Daily Check-In Ledger + Local Client Radar**:
   - Tracks real-time quota and automated daily check-in/keepalive tasks, plus local client credential discovery (including WorkBuddy 5.13+ AES-256-GCM decryption).
7. **macOS Ad-Hoc Signing, Quarantine Tooling & Windows Support**:
   - Disables `hardenedRuntime` on unsigned ad-hoc macOS builds to prevent AMFI/Gatekeeper crashes, verifies DMG signatures in CI, provides `scripts/macos-fix-quarantine.sh`, and includes native Windows DPAPI + AES-256-GCM support in `aetherhub-grokbot`.

---

## Historical Upstream PRs Fused (on top of `roviix/nexus@v0.10.2`)

| # | Upstream Reference | Summary |
|---|---|---|
| 1 | [roviix/nexus#18](https://github.com/roviix/nexus/pull/18) | macOS ad-hoc signing (`hardenedRuntime: false`), DMG signature verification & quarantine helper (`scripts/macos-fix-quarantine.sh`). |
| 2 | [roviix/nexus#19](https://github.com/roviix/nexus/pull/19) | Codex (`auth.json`) & Antigravity (`cliproxy`) JSON credential export. |
| 3 | [roviix/nexus#20](https://github.com/roviix/nexus/pull/20) | Account-level proxy node pool & balanced assignment across Desktop Tauri and `aetherhubd` Web Admin RPC (expanded in v0.12.0 with Clash Verge Rev multi-port import & S/A/B/C/F allocator). |
| 4 | [roviix/nexus#21](https://github.com/roviix/nexus/pull/21) | Native Windows DPAPI + AES-256-GCM credential decryption & process management in `aetherhub-grokbot`. |
| 5 | [roviix/nexus#22](https://github.com/roviix/nexus/pull/22) | WorkBuddy & Huawei Cloud CodeArts native providers (expanded in v0.12.0 with CodeBuddy / CLI exit surfaces, JWT guard, 24h cooldown & WorkBuddy 5.13+ AES-256-GCM decryption). |
| 6 | [roviix/nexus#23](https://github.com/roviix/nexus/pull/23) | Doubao web work-mode native provider (expanded in v0.12.0 to Doubao & Doubao Work). |
| 7 | Fork Enhancement | Safe Codex CLI / Desktop cold switcher (`crates/aetherhub-chatgpt`) with singleflight token refresh, pinned 3-UUID machine IDs, and immutable factory backups. |
