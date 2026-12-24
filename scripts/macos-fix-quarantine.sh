#!/usr/bin/env bash
# 解除 macOS Gatekeeper 对未公证社区版 AetherHub.app 的隔离拦截，并校验/修复签名。
#
# 用法：
#   bash scripts/macos-fix-quarantine.sh                     # 默认修复 /Applications/AetherHub.app
#   bash scripts/macos-fix-quarantine.sh "/path/to/AetherHub.app"
#
# 适用场景：
#   从 GitHub Releases 下载未公证（ad-hoc 签名）DMG 安装后，macOS 13–15 / Apple Silicon
#   提示「“AetherHub”已损坏，无法打开。你应该将它移到废纸篓」或 Gatekeeper 拦截。
set -euo pipefail

app="${1:-/Applications/AetherHub.app}"
if [ ! -d "$app" ]; then
  echo "未找到应用：$app" >&2
  echo "请先将 AetherHub.app 拖入「应用程序」目录，或传入实际路径。" >&2
  exit 1
fi

echo "· 移除扩展隔离属性（com.apple.quarantine）：$app"
xattr -cr "$app"

echo "· 校验代码签名"
if ! codesign --verify --deep --strict --verbose=2 "$app" 2>/dev/null; then
  echo "· 签名校验未通过，重新执行 ad-hoc 签名（identifier = com.aetherhub.app）"
  codesign --force --deep --sign - --identifier com.aetherhub.app "$app"
  codesign --verify --deep --strict --verbose=2 "$app"
fi

echo "✔ 已修复：$app"
echo "  现在可以直接双击或在终端运行：open \"$app\""
