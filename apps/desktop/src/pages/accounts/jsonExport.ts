/**
 * 账号 JSON 导出工具（供 ChatGPT/Codex、Antigravity 等平台工具栏与单号抽屉复用）。
 */
import { gateway } from "../../ipc/api";
import type { BundleFormat } from "../../ipc/types";
import { toast } from "../../ui/toast";

export function downloadJsonText(json: string, filename: string): void {
  const blob = new Blob([json], { type: "application/json;charset=utf-8" });
  const url = URL.createObjectURL(blob);
  const a = document.createElement("a");
  a.href = url;
  a.download = filename;
  document.body.appendChild(a);
  a.click();
  a.remove();
  URL.revokeObjectURL(url);
}

function safeFilePart(raw: string): string {
  return raw
    .trim()
    .replace(/[^a-zA-Z0-9._-]+/g, "_")
    .replace(/^_+|_+$/g, "")
    .slice(0, 48) || "account";
}

function dateStamp(): string {
  return new Date().toISOString().slice(0, 10);
}

export async function exportAccountsJson(opts: {
  platform: string;
  ids?: string[];
  format?: BundleFormat;
  filenamePrefix?: string;
  copyOnly?: boolean;
}): Promise<void> {
  const format = opts.format ?? "nexus";
  try {
    const res = await gateway.bundleExport({
      format,
      platforms: [opts.platform],
      ids: opts.ids ?? [],
    });
    if (res.total === 0) {
      toast.error("没有可导出的账号凭证");
      return;
    }
    if (opts.copyOnly) {
      await navigator.clipboard.writeText(res.json);
      toast.ok(`已复制 ${res.total} 个账号的 JSON`);
      return;
    }
    const prefix = opts.filenamePrefix ?? `aetherhub-${opts.platform}`;
    const filename =
      format === "codex_auth" && res.total === 1
        ? "auth.json"
        : `${safeFilePart(prefix)}-${dateStamp()}.json`;
    downloadJsonText(res.json, filename);
    toast.ok(`已导出 ${res.total} 个账号：${filename}`);
  } catch (err) {
    toast.error("没能导出 JSON", { detail: err });
  }
}
