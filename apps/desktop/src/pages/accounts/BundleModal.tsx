/**
 * 统一跨平台 JSON 凭证包弹窗（导入 / 导出）。
 *
 * - 导入：支持拖拽一个或多个 `.json` 文件（含 `nexus-accounts`、`sub2api-data`、`CLIProxyAPI`
 *   的 `auth-dir/*.json`、`~/.codex/auth.json`、`~/.claude/.credentials.json`）或直接粘贴文本，
 *   自动分拣平台并可选自动创建/并入对应平台通道；
 * - 导出：一键将全部平台或当前页签平台导出为 `nexus-accounts` 标准包或 `sub2api-data` 兼容包。
 */
import { useCallback, useEffect, useRef, useState } from "react";
import { errorText, gateway } from "../../ipc/api";
import type { BundleExportResult, BundleFormat } from "../../ipc/types";
import { ACCOUNT_PLATFORMS, type AccountPlatform } from "../../shell/nav";
import { gatewayChanged } from "../../relay/gatewayBus";
import { Banner, Icon, Modal, Spinner } from "../../ui/primitives";
import { Segmented } from "../../ui/Segmented";
import { toast } from "../../ui/toast";
import { accountsChanged } from "./platformCounts";

type Tab = "import" | "export";
type ExportScope = "all" | "current";

export function BundleModal({
  currentPlatform,
  initialTab = "import",
  onClose,
  onImported,
}: {
  currentPlatform: AccountPlatform;
  initialTab?: Tab;
  onClose: () => void;
  onImported?: () => void;
}) {
  const [tab, setTab] = useState<Tab>(initialTab);

  // ── 导入态 ──────────────────────────────────────────────────────────────────
  const [text, setText] = useState("");
  const [note, setNote] = useState("");
  const [autoChannel, setAutoChannel] = useState(true);
  const [dragging, setDragging] = useState(false);
  const [importing, setImporting] = useState(false);
  const [importErr, setImportErr] = useState<string | null>(null);
  const fileRef = useRef<HTMLInputElement | null>(null);

  // ── 导出态 ──────────────────────────────────────────────────────────────────
  const [scope, setScope] = useState<ExportScope>("all");
  const [format, setFormat] = useState<BundleFormat>("nexus");
  const [exporting, setExporting] = useState(false);
  const [exported, setExported] = useState<BundleExportResult | null>(null);
  const [exportErr, setExportErr] = useState<string | null>(null);
  const [copied, setCopied] = useState(false);

  const currentLabel =
    ACCOUNT_PLATFORMS.find((p) => p.id === currentPlatform)?.label ?? currentPlatform;

  const loadFiles = useCallback(async (files: FileList | File[]) => {
    const list = Array.from(files);
    const first = list[0];
    if (!first) return;
    setImportErr(null);
    if (list.length === 1) {
      const content = await first.text();
      setText(content);
      return;
    }
    const items: unknown[] = [];
    const lines: string[] = [];
    for (const f of list) {
      const raw = (await f.text()).trim();
      if (!raw) continue;
      try {
        items.push(JSON.parse(raw));
      } catch {
        lines.push(raw);
      }
    }
    if (items.length > 0 && lines.length === 0) {
      setText(JSON.stringify(items, null, 2));
    } else {
      const merged = [
        ...(items.length > 0 ? [JSON.stringify(items, null, 2)] : []),
        ...lines,
      ].join("\n");
      setText(merged);
    }
  }, []);

  const runExport = useCallback(async (sc: ExportScope, fmt: BundleFormat) => {
    setExporting(true);
    setExportErr(null);
    try {
      const res = await gateway.bundleExport({
        format: fmt,
        platforms: sc === "current" ? [currentPlatform] : [],
      });
      setExported(res);
    } catch (err) {
      setExportErr(errorText(err));
    } finally {
      setExporting(false);
    }
  }, [currentPlatform]);

  useEffect(() => {
    if (tab === "export") {
      void runExport(scope, format);
    }
  }, [tab, scope, format, runExport]);

  async function submitImport() {
    if (!text.trim()) return;
    setImporting(true);
    setImportErr(null);
    try {
      const res = await gateway.bundleImport({
        text,
        note: note.trim() || null,
        autoChannel,
      });
      accountsChanged();
      gatewayChanged();
      onImported?.();
      const platSummary = Object.entries(res.byPlatform)
        .filter(([, st]) => st.accepted > 0)
        .map(([p, st]) => `${p} ×${st.accepted}`)
        .join("、");
      const channelHint =
        res.ensuredChannels.length > 0
          ? `，已就绪通道 ${res.ensuredChannels.map((c) => `${c}/`).join("、")}`
          : "";
      toast.ok(
        `成功导入 ${res.accepted} 个账号${platSummary ? `（${platSummary}）` : ""}${channelHint}${
          res.failed > 0 ? `，跳过 ${res.failed} 条` : ""
        }`,
      );
      onClose();
    } catch (err) {
      setImportErr(errorText(err));
    } finally {
      setImporting(false);
    }
  }

  function downloadExportJson() {
    if (!exported || exported.total === 0) return;
    const stamp = new Date().toISOString().slice(0, 10);
    const prefix =
      format === "sub2api"
        ? "sub2api-data"
        : format === "cliproxy"
          ? "cliproxy-accounts"
          : format === "codex_auth"
            ? "codex-auth"
            : "nexus-accounts";
    const suffix = scope === "current" ? `-${currentPlatform}` : "";
    const filename = `${prefix}${suffix}-${stamp}.json`;
    const blob = new Blob([exported.json], { type: "application/json;charset=utf-8" });
    const url = URL.createObjectURL(blob);
    const a = document.createElement("a");
    a.href = url;
    a.download = filename;
    document.body.appendChild(a);
    a.click();
    a.remove();
    URL.revokeObjectURL(url);
    toast.ok(`已下载 ${filename}`);
  }

  return (
    <Modal
      title="JSON 账号导入 / 导出"
      subtitle="自动识别 AetherHub、sub2api、CLIProxyAPI 与官方 CLI 凭证文件，跨端迁移一键即用。"
      onClose={onClose}
      footer={
        tab === "import" ? (
          <>
            <button type="button" className="ti-key" onClick={onClose} disabled={importing}>
              取消
            </button>
            <button
              type="button"
              className="ti-key is-ink"
              disabled={importing || !text.trim()}
              onClick={() => void submitImport()}
            >
              {importing ? <Spinner /> : null}
              {importing ? "正在导入…" : "开始导入"}
            </button>
          </>
        ) : (
          <>
            <button
              type="button"
              className="ti-key"
              disabled={!exported || exported.total === 0}
              onClick={() => {
                if (!exported) return;
                void navigator.clipboard.writeText(exported.json);
                setCopied(true);
                setTimeout(() => setCopied(false), 1800);
                toast.ok(`已复制 ${exported.total} 个账号的 JSON`);
              }}
            >
              <Icon name={copied ? "check" : "copy"} size={13} />
              <span>{copied ? "已复制" : "复制 JSON"}</span>
            </button>
            <button
              type="button"
              className="ti-key is-ink"
              disabled={!exported || exported.total === 0}
              onClick={downloadExportJson}
            >
              <Icon name="export" size={13} />
              <span>下载 .json 文件</span>
            </button>
          </>
        )
      }
    >
      <div className="bdl-modal">
        <Segmented<Tab>
          value={tab}
          label="导入或导出"
          items={[
            { value: "import", label: "导入 JSON" },
            { value: "export", label: "导出 JSON" },
          ]}
          onChange={setTab}
        />

        {tab === "import" ? (
          <div className="bdl-body">
            <div
              className={`bdl-drop${dragging ? " is-drag" : ""}`}
              onDragOver={(e) => {
                e.preventDefault();
                setDragging(true);
              }}
              onDragLeave={() => setDragging(false)}
              onDrop={(e) => {
                e.preventDefault();
                setDragging(false);
                if (e.dataTransfer.files?.length) {
                  void loadFiles(e.dataTransfer.files);
                }
              }}
            >
              <input
                ref={fileRef}
                type="file"
                accept=".json,.txt,application/json,text/plain"
                multiple
                style={{ display: "none" }}
                onChange={(e) => {
                  if (e.target.files?.length) {
                    void loadFiles(e.target.files);
                  }
                  e.target.value = "";
                }}
              />
              <span className="bdl-drop-text">
                拖拽一个或多个 <code className="mono">.json</code> 凭证文件到此处（支持{" "}
                <code className="mono">sub2api-data</code>、<code className="mono">CPA auth-dir</code>、
                <code className="mono">auth.json</code>）
              </span>
              <button
                type="button"
                className="ti-key"
                onClick={() => fileRef.current?.click()}
              >
                选择文件…
              </button>
            </div>

            <textarea
              className="input mono bdl-textarea"
              rows={7}
              placeholder='粘贴 JSON 整包、JSON 数组 [...] 或凭证文本，系统会自动识别所属平台（ChatGPT / Claude / Antigravity / Kiro / Grok / API 供应商等）…'
              value={text}
              onChange={(e) => {
                setText(e.target.value);
                setImportErr(null);
              }}
            />

            <div className="bdl-row">
              <input
                className="input bdl-note"
                placeholder="可选备注（如：AWS 生产号池）"
                value={note}
                onChange={(e) => setNote(e.target.value)}
              />
              <label className="bdl-check">
                <input
                  type="checkbox"
                  checked={autoChannel}
                  onChange={(e) => setAutoChannel(e.target.checked)}
                />
                <span>自动创建/并入对应通道（导完即用）</span>
              </label>
            </div>

            {importErr ? <Banner tone="bad" title={importErr} /> : null}
          </div>
        ) : (
          <div className="bdl-body">
            <div className="bdl-controls">
              <div className="bdl-field">
                <span className="bdl-label">导出范围</span>
                <Segmented<ExportScope>
                  value={scope}
                  label="导出范围"
                  items={[
                    { value: "all", label: "全部平台" },
                    { value: "current", label: `仅 ${currentLabel}` },
                  ]}
                  onChange={setScope}
                />
              </div>
              <div className="bdl-field">
                <span className="bdl-label">JSON 格式</span>
                <Segmented<BundleFormat>
                  value={format}
                  label="导出格式"
                  items={[
                    { value: "nexus", label: "AetherHub 标准包" },
                    { value: "sub2api", label: "sub2api 兼容包" },
                    { value: "cliproxy", label: "CLIProxyAPI" },
                    ...(currentPlatform === "chatgpt"
                      ? [{ value: "codex_auth" as const, label: "Codex auth.json" }]
                      : []),
                  ]}
                  onChange={setFormat}
                />
              </div>
            </div>

            <Banner
              tone="warn"
              title={
                <>
                  导出内容包含<strong>明文刷新凭证与密钥</strong>，请勿上传公开仓库。
                </>
              }
              hint={
                exported?.hasSingleUseRefresh
                  ? "其中 ChatGPT 的 refresh_token 为单次轮换机制，请勿将同一账号在两台设备同时独立刷新（临时给远端共用建议走「通道 → 出借」Mesh 隧道）。"
                  : undefined
              }
            />

            {exportErr ? <Banner tone="bad" title={exportErr} /> : null}

            {exporting ? (
              <div className="bdl-loading">
                <Spinner />
                <span>正在读取凭证库…</span>
              </div>
            ) : exported ? (
              <>
                <div className="bdl-summary">
                  <span>
                    共 <strong>{exported.total}</strong> 个可导出账号
                  </span>
                  <span className="bdl-chips">
                    {Object.entries(exported.byPlatform).map(([p, n]) => (
                      <span key={p} className="bdl-chip mono">
                        {p}: {n}
                      </span>
                    ))}
                  </span>
                </div>
                <textarea
                  className="input mono bdl-textarea"
                  rows={6}
                  readOnly
                  value={exported.json}
                />
                <div className="bdl-cli-tip mono">
                  服务端极简同步：nexusd import ./nexus-accounts.json
                </div>
              </>
            ) : null}
          </div>
        )}
      </div>
    </Modal>
  );
}
