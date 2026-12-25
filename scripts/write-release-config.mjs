#!/usr/bin/env node

import fs from "node:fs/promises";
import path from "node:path";
import process from "node:process";

const outputPath = process.argv[2] ? path.resolve(process.argv[2]) : "";
const updaterPublicKey = String(process.env.TAURI_UPDATER_PUBLIC_KEY || "").trim();
// 默认从 GitHub Releases 的「最新版」取更新清单；fork 或自建分发时用环境变量覆盖。
const rawUpdaterEndpoint = String(process.env.TAURI_UPDATER_ENDPOINT || "").trim();
const updaterEndpoint =
  rawUpdaterEndpoint ||
  "https://github.com/csmar432/aetherhub/releases/latest/download/latest.json";
const windowsCertificateThumbprint = String(
  process.env.WINDOWS_CERTIFICATE_THUMBPRINT || "",
).replace(/\s/g, "");
const hasAppleCertificate = Boolean(String(process.env.APPLE_CERTIFICATE || "").trim());

if (!outputPath) {
  console.error("用法：node scripts/write-release-config.mjs <output.json>");
  process.exit(2);
}
if ((updaterPublicKey || rawUpdaterEndpoint) && !updaterEndpoint.startsWith("https://")) {
  console.error("TAURI_UPDATER_ENDPOINT 必须使用 HTTPS。");
  process.exit(1);
}
if (!updaterPublicKey) {
  console.warn(
    "未配置 TAURI_UPDATER_PUBLIC_KEY：跳过 Tauri updater 签名产物生成，仅打包常规安装包（macOS DMG / Windows EXE）。",
  );
}

const updaterPlugin = updaterPublicKey
  ? {
      endpoints: [updaterEndpoint],
      pubkey: updaterPublicKey,
    }
  : rawUpdaterEndpoint
    ? {
        endpoints: [rawUpdaterEndpoint],
      }
    : null;

const releaseConfig = {
  bundle: {
    createUpdaterArtifacts: Boolean(updaterPublicKey),
    // Tauri v2 默认开启 hardenedRuntime：有正式 Apple Developer ID 证书时公证要求必须开启；
    // 但无证书走 ad-hoc 签名（APPLE_SIGNING_IDENTITY="-"）时，ad-hoc + hardened runtime 会在
    // macOS Sequoia / Apple Silicon 上触发更严格的 AMFI 拦截，因此仅在有证书时开启。
    macOS: {
      hardenedRuntime: hasAppleCertificate,
    },
    ...(windowsCertificateThumbprint
      ? {
          windows: {
            certificateThumbprint: windowsCertificateThumbprint,
            digestAlgorithm: "sha256",
            timestampUrl: "http://timestamp.digicert.com",
          },
        }
      : {}),
  },
  ...(updaterPlugin
    ? {
        plugins: {
          updater: updaterPlugin,
        },
      }
    : {}),
};

await fs.mkdir(path.dirname(outputPath), { recursive: true });
await fs.writeFile(outputPath, `${JSON.stringify(releaseConfig, null, 2)}\n`, {
  encoding: "utf8",
  mode: 0o600,
});
console.log(`release config: ${outputPath}`);
