/**
 * 统一跨平台账号导入 / 导出 / 本机收割雷达中心（3-Tab Hub）。
 *
 * - 本机收割雷达：只读扫描本机已安装的 10 类桌面端 / CLI 客户端登录态（含 WorkBuddy），
 *   支持单平台「一键同步」或「一键收割全部已检测到 (N)」批量同步进对应号池；
 * - 安全 JSON 导入：支持拖拽一个或多个 `.json`/`.txt` 文件或直接粘贴（自动容错 BOM、Markdown 围栏、
 *   注释、尾逗号、双重转义 JSON、Trae storage.json 及 19+ 渠道格式）；
 *   提交前离线执行零网络防风控体检：JWT 优先修复错误 expiresAt/expiresIn、拦截过期/残缺 JWT、
 *   重生成共用的机器码/设备指纹、批内去重，并提供「安全模式默认停用」与「防降级保护」；
 * - JSON 导出：一键将全部平台或当前页签平台导出为 `aetherhub-accounts` 标准包或 `sub2api-data` 兼容包。
 */
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { errorText, gateway } from "../../ipc/api";
import type {
  AuditItemStatus,
  BundleExportResult,
  BundleFormat,
  BundleInspectResult,
  LocalClientRadarItem,
} from "../../ipc/types";
import { channelMeta } from "../../registry/channels";
import { ChannelLogo } from "../../relay/ChannelPicker";
import { gatewayChanged } from "../../relay/gatewayBus";
import { ACCOUNT_PLATFORMS } from "../../shell/nav";
import { Banner, Icon, Modal, Spinner } from "../../ui/primitives";
import { Segmented } from "../../ui/Segmented";
import { toast } from "../../ui/toast";
import { downloadJsonText } from "./jsonExport";
import { accountsChanged } from "./platformCounts";
import {
  DEFAULT_RISK_PRESELECT,
  RiskPreselectRow,
  type RiskPreselectValue,
} from "./RiskPreselectRow";

export type BundleTab = "radar" | "import" | "export";
type ExportScope = "all" | "current";

function formatTtl(secs?: number | null): string | null {
  if (secs == null) return null;
  if (secs <= 0) return "已过期";
  if (secs < 3600) return `剩 ${Math.max(1, Math.floor(secs / 60))}m`;
  if (secs < 86400) return `剩 ${Math.floor(secs / 3600)}h`;
  return `剩 ${Math.floor(secs / 86400)}d`;
}

function statusMeta(status: AuditItemStatus): { label: string; cls: string } {
  switch (status) {
    case "ready":
      return { label: "就绪", cls: "is-ok" };
    case "repaired":
      return { label: "已修复", cls: "is-repaired" };
    case "protected":
      return { label: "防降级", cls: "is-warn" };
    case "blocked":
      return { label: "已拦截", cls: "is-bad" };
  }
}

export function BundleModal({
  currentPlatform,
  initialTab = "import",
  onClose,
  onImported,
}: {
  currentPlatform: string;
  initialTab?: BundleTab;
  onClose: () => void;
  onImported?: () => void;
}) {
  const [tab, setTab] = useState<BundleTab>(initialTab);
  const [risk, setRisk] = useState<RiskPreselectValue>(DEFAULT_RISK_PRESELECT);

  // ── 本机收割雷达态 ───────────────────────────────────────────────────────────
  const [radarItems, setRadarItems] = useState<LocalClientRadarItem[]>([]);
  const [radarScanning, setRadarScanning] = useState(false);
  const [radarError, setRadarError] = useState<string | null>(null);
  const [syncingPlatform, setSyncingPlatform] = useState<string | null>(null);
  const [harvestingAll, setHarvestingAll] = useState(false);
  const [harvestSummary, setHarvestSummary] = useState<{
    tone: "ok" | "warn";
    title: string;
    hint?: string;
  } | null>(null);
  const radarLoadedRef = useRef(false);

  // ── 导入态 ──────────────────────────────────────────────────────────────────
  const [text, setText] = useState("");
  const [note, setNote] = useState("");
  const [safeDisabled, setSafeDisabled] = useState(true);
  const [protectExisting, setProtectExisting] = useState(true);
  const [autoChannel, setAutoChannel] = useState(true);
  const [allowExpired, setAllowExpired] = useState(false);
  const [dragging, setDragging] = useState(false);
  const [importing, setImporting] = useState(false);
  const [importErr, setImportErr] = useState<string | null>(null);
  const [inspecting, setInspecting] = useState(false);
  const [inspect, setInspect] = useState<BundleInspectResult | null>(null);
  const [inspectErr, setInspectErr] = useState<string | null>(null);
  const [showDetails, setShowDetails] = useState(false);
  const inspectSeqRef = useRef(0);
  const fileRef = useRef<HTMLInputElement | null>(null);

  // ── 导出态 ──────────────────────────────────────────────────────────────────
  const [scope, setScope] = useState<ExportScope>("all");
  const [format, setFormat] = useState<BundleFormat>("nexus");
  const [exporting, setExporting] = useState(false);
  const [exported, setExported] = useState<BundleExportResult | null>(null);
  const [exportErr, setExportErr] = useState<string | null>(null);
  const [copied, setCopied] = useState(false);

  const currentLabel =
    channelMeta(currentPlatform)?.label ??
    ACCOUNT_PLATFORMS.find((p) => p.id === currentPlatform)?.label ??
    currentPlatform;

  const detectedCount = useMemo(
    () => radarItems.filter((i) => i.detected).length,
    [radarItems],
  );
  const harvestable = useMemo(
    () => radarItems.filter((i) => i.canOneClick),
    [radarItems],
  );
  const radarBusy = radarScanning || harvestingAll || syncingPlatform !== null;

  const scanRadar = useCallback(async () => {
    setRadarScanning(true);
    setRadarError(null);
    try {
      const list = await gateway.localClientsScan();
      setRadarItems(list);
      radarLoadedRef.current = true;
    } catch (err) {
      setRadarError(errorText(err));
    } finally {
      setRadarScanning(false);
    }
  }, []);

  useEffect(() => {
    if (tab === "radar" && !radarLoadedRef.current && !radarScanning) {
      void scanRadar();
    }
  }, [tab, radarScanning, scanRadar]);

  async function importRadarOne(item: LocalClientRadarItem) {
    setSyncingPlatform(item.platform);
    setHarvestSummary(null);
    try {
      const out = await gateway.localClientImport(item.platform, {
        proxyNodeId: risk.proxyNodeId.trim() || null,
        autoPinMachineId: risk.autoPinMachineId,
      });
      accountsChanged();
      gatewayChanged();
      onImported?.();
      toast.ok(out.message || `已同步 ${item.name}`);
      await scanRadar();
    } catch (err) {
      toast.error(`同步 ${item.name} 失败`, { detail: errorText(err) });
    } finally {
      setSyncingPlatform(null);
    }
  }

  async function harvestAllRadar() {
    const targets = harvestable;
    if (targets.length === 0) return;
    setHarvestingAll(true);
    setHarvestSummary(null);
    let totalImported = 0;
    const okNames: string[] = [];
    const failed: string[] = [];
    try {
      for (const item of targets) {
        setSyncingPlatform(item.platform);
        try {
          const out = await gateway.localClientImport(item.platform, {
            proxyNodeId: risk.proxyNodeId.trim() || null,
            autoPinMachineId: risk.autoPinMachineId,
          });
          totalImported += out.imported;
          okNames.push(item.name);
        } catch (err) {
          failed.push(`${item.name}（${errorText(err)}）`);
        }
      }
      setSyncingPlatform(null);
      if (totalImported > 0 || okNames.length > 0) {
        accountsChanged();
        gatewayChanged();
        onImported?.();
      }
      await scanRadar();
      if (failed.length === 0) {
        const msg = `本机收割完成：共同步 ${totalImported} 个账号（覆盖 ${okNames.length} 个客户端）`;
        setHarvestSummary({ tone: "ok", title: msg });
        toast.ok(msg);
      } else {
        const msg = `已同步 ${totalImported} 个账号，${failed.length} 个客户端失败`;
        setHarvestSummary({ tone: "warn", title: msg, hint: failed.join("；") });
        toast.error(msg, { detail: failed.join("；") });
      }
    } finally {
      setSyncingPlatform(null);
      setHarvestingAll(false);
    }
  }

  const loadFiles = useCallback(async (files: FileList | File[]) => {
    const list = Array.from(files);
    if (list.length === 0) return;
    setImportErr(null);
    const chunks: string[] = [];
    for (const f of list) {
      const raw = (await f.text()).trim();
      if (raw) chunks.push(raw);
    }
    setText(chunks.join("\n\n"));
  }, []);

  const runInspect = useCallback(
    async (raw: string, protect: boolean, allowExp: boolean) => {
      const trimmed = raw.trim();
      if (!trimmed) {
        inspectSeqRef.current += 1;
        setInspect(null);
        setInspectErr(null);
        setInspecting(false);
        return;
      }
      const seq = ++inspectSeqRef.current;
      setInspecting(true);
      setInspectErr(null);
      try {
        const res = await gateway.bundleInspect({
          text: trimmed,
          protectExisting: protect,
          allowExpired: allowExp,
        });
        if (seq !== inspectSeqRef.current) return;
        setInspect(res);
        if (res.repairedCount > 0 || res.blockedCount > 0 || res.protectedCount > 0) {
          setShowDetails(true);
        }
      } catch (err) {
        if (seq !== inspectSeqRef.current) return;
        setInspect(null);
        setInspectErr(errorText(err));
      } finally {
        if (seq === inspectSeqRef.current) {
          setInspecting(false);
        }
      }
    },
    [],
  );

  useEffect(() => {
    if (tab !== "import") return;
    if (!text.trim()) {
      inspectSeqRef.current += 1;
      setInspect(null);
      setInspectErr(null);
      setInspecting(false);
      return;
    }
    const timer = window.setTimeout(() => {
      void runInspect(text, protectExisting, allowExpired);
    }, 320);
    return () => window.clearTimeout(timer);
  }, [tab, text, protectExisting, allowExpired, runInspect]);

  const runExport = useCallback(
    async (sc: ExportScope, fmt: BundleFormat) => {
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
    },
    [currentPlatform],
  );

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
        autoChannel: safeDisabled ? false : autoChannel,
        safeDisabled,
        protectExisting,
        allowExpired,
        proxyNodeId: risk.proxyNodeId.trim() || null,
        autoPinMachineId: risk.autoPinMachineId,
      });
      accountsChanged();
      gatewayChanged();
      onImported?.();
      const platSummary = Object.entries(res.byPlatform)
        .filter(([, st]) => st.accepted > 0)
        .map(([p, st]) => `${p} ×${st.accepted}`)
        .join("、");
      const guardParts: string[] = [];
      if ((res.repaired ?? 0) > 0) guardParts.push(`自动修复 ${res.repaired}`);
      if ((res.blocked ?? 0) > 0) guardParts.push(`拦截 ${res.blocked}`);
      if ((res.protected ?? 0) > 0) guardParts.push(`防降级保留 ${res.protected}`);
      const guardHint = guardParts.length > 0 ? `（${guardParts.join(" · ")}）` : "";
      const channelHint = safeDisabled
        ? "；新号已默认停用，请先绑好专属代理后启用"
        : res.ensuredChannels.length > 0
          ? `，已就绪通道 ${res.ensuredChannels.map((c) => `${c}/`).join("、")}`
          : "";
      toast.ok(
        `成功导入 ${res.accepted} 个账号${platSummary ? `（${platSummary}）` : ""}${guardHint}${channelHint}`,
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
            : "aetherhub-accounts";
    const suffix = scope === "current" ? `-${currentPlatform}` : "";
    const filename = `${prefix}${suffix}-${stamp}.json`;
    downloadJsonText(exported.json, filename);
    toast.ok(`已下载 ${filename}`);
  }

  const readyToSubmit =
    !importing &&
    text.trim().length > 0 &&
    !(inspect != null && inspect.readyCount === 0);

  const submitLabel = importing
    ? "正在安全导入…"
    : inspect && inspect.readyCount === 0
      ? "无可安全导入条目"
      : inspect
        ? `${safeDisabled ? "安全导入" : "导入"} ${inspect.readyCount} 个账号`
        : "开始导入";

  return (
    <Modal
      title="账号导入 / 导出与本机雷达"
      subtitle="一键收割本机 10 类桌面端与 CLI 登录态，或通过离线防封号预检安全导入与导出跨平台 JSON。"
      wide
      onClose={onClose}
      footer={
        tab === "radar" ? (
          <div className="radar-foot">
            <span className="radar-foot-note">
              仅只读探测本机客户端凭证目录，不发起外部网络请求；未检测到的客户端可先在本机登录后再重新扫描。
            </span>
            <button type="button" className="ti-key" onClick={onClose}>
              关闭
            </button>
          </div>
        ) : tab === "import" ? (
          <>
            <button type="button" className="ti-key" onClick={onClose} disabled={importing}>
              取消
            </button>
            <button
              type="button"
              className="ti-key is-ink"
              disabled={!readyToSubmit}
              onClick={() => void submitImport()}
            >
              {importing ? <Spinner /> : null}
              {submitLabel}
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
        <Segmented<BundleTab>
          value={tab}
          label="选择操作模式"
          items={[
            {
              value: "radar",
              label: "本机收割雷达",
              count: detectedCount > 0 ? detectedCount : undefined,
            },
            { value: "import", label: "安全 JSON 导入" },
            { value: "export", label: "JSON 导出" },
          ]}
          onChange={setTab}
        />

        {tab === "radar" ? (
          <div className="radar-modal bdl-radar">
            <div className="radar-bar">
              <div className="radar-stats">
                <span className="radar-stat-dot is-ok" aria-hidden />
                <span>
                  已检测到 <b>{detectedCount}</b> / {radarItems.length} 个客户端
                </span>
                <span className="radar-stat-sep" aria-hidden>
                  ·
                </span>
                <span>
                  支持一键同步 <b>{harvestable.length}</b> 个
                </span>
              </div>
              <div className="radar-bar-acts">
                <button
                  type="button"
                  className="ti-key is-sm"
                  disabled={radarBusy}
                  onClick={() => void scanRadar()}
                >
                  <Icon
                    name="refresh"
                    size={13}
                    className={radarScanning ? "is-spinning" : undefined}
                  />
                  <span>重新扫描</span>
                </button>
                <button
                  type="button"
                  className="ti-key is-sm is-ink"
                  disabled={radarBusy || harvestable.length === 0}
                  onClick={() => void harvestAllRadar()}
                >
                  {harvestingAll ? <Spinner /> : <Icon name="download" size={13} />}
                  <span>
                    {harvestingAll
                      ? "正在收割…"
                      : `一键收割全部已检测到 (${harvestable.length})`}
                  </span>
                </button>
              </div>
            </div>

            <RiskPreselectRow
              value={risk}
              onChange={setRisk}
              disabled={radarBusy}
              compact
              title="收割后防风控预绑定"
            />

            {radarError ? (
              <Banner
                tone="bad"
                title="本机客户端雷达扫描失败"
                hint={radarError}
                action={
                  <button type="button" className="btn btn-sm" onClick={() => void scanRadar()}>
                    重试
                  </button>
                }
              />
            ) : null}

            {harvestSummary ? (
              <Banner
                tone={harvestSummary.tone}
                title={harvestSummary.title}
                hint={harvestSummary.hint}
              />
            ) : null}

            {!radarScanning && !radarError && radarItems.length > 0 && detectedCount === 0 ? (
              <Banner
                tone="info"
                title="暂未在本机检测到已登录的受支持客户端"
                hint="请先在对应桌面端或 CLI 完成登录，再点击「重新扫描」；也可切换「安全 JSON 导入」手动粘贴凭证。"
              />
            ) : null}

            {radarScanning && radarItems.length === 0 ? (
              <div className="radar-loading">
                <Spinner />
                <span>正在扫描本机已安装的 10 类桌面端与 CLI 客户端…</span>
              </div>
            ) : (
              <div className="radar-list bdl-radar-list" role="list">
                {radarItems.map((item) => {
                  const isSyncing = syncingPlatform === item.platform;
                  return (
                    <div
                      key={item.platform}
                      role="listitem"
                      className={`radar-row${item.detected ? " is-detected" : ""}`}
                    >
                      <div className="radar-row-main">
                        <div className="radar-row-head">
                          <span
                            className={`radar-dot${item.detected ? " is-ok" : ""}`}
                            aria-label={item.detected ? "已检测到" : "未检测到"}
                          />
                          <span className="radar-logo">
                            <ChannelLogo id={item.platform} size={18} />
                          </span>
                          <span className="radar-name truncate" title={item.name}>
                            {item.name}
                          </span>
                          <span
                            className={`radar-imported-tag${item.importedCount > 0 ? " is-has" : ""}`}
                          >
                            已导入 {item.importedCount} 个
                          </span>
                        </div>
                        <p className="radar-summary">{item.summary}</p>
                        {item.path ? (
                          <div className="radar-path mono truncate" title={item.path}>
                            {item.path}
                          </div>
                        ) : null}
                      </div>
                      <div className="radar-row-act">
                        {item.canOneClick ? (
                          <button
                            type="button"
                            className="ti-key is-sm is-ink"
                            disabled={radarBusy}
                            onClick={() => void importRadarOne(item)}
                          >
                            {isSyncing ? <Spinner /> : <Icon name="download" size={12} />}
                            <span>{isSyncing ? "同步中…" : "一键同步"}</span>
                          </button>
                        ) : (
                          <span className="radar-muted-pill">
                            {item.detected ? "需手动导入" : "未检测到登录态"}
                          </span>
                        )}
                      </div>
                    </div>
                  );
                })}
              </div>
            )}
          </div>
        ) : tab === "import" ? (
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
                拖拽任意 <code className="mono">.json</code> / <code className="mono">.txt</code>{" "}
                凭证（支持 WorkBuddy、Trae <code className="mono">storage.json</code>、豆包、Amazon
                Quick、sub2api、CLIProxyAPI、Codex 等 19+ 渠道，自动容错注释/尾逗号/代码围栏）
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
              rows={6}
              placeholder="粘贴 JSON 对象 / 数组 / NDJSON / Markdown 代码块或凭证文本，系统将先做零网络防封号预检，自动识别平台并修复常见脏字段…"
              value={text}
              onChange={(e) => {
                setText(e.target.value);
                setImportErr(null);
              }}
            />

            {/* ── 离线防风控体检报告 ── */}
            {text.trim().length > 0 ? (
              <div className="bdl-audit">
                <div className="bdl-audit-head">
                  <div className="bdl-audit-title">
                    <Icon name="shield" size={14} />
                    <span>离线防封号预检（零网络请求）</span>
                    {inspecting ? <Spinner /> : null}
                  </div>
                  <div className="bdl-audit-actions">
                    {inspect && inspect.items.length > 0 ? (
                      <button
                        type="button"
                        className="bdl-link"
                        onClick={() => setShowDetails((v) => !v)}
                      >
                        {showDetails ? "收起明细" : `查看明细 (${inspect.items.length})`}
                      </button>
                    ) : null}
                    <button
                      type="button"
                      className="bdl-link"
                      disabled={inspecting}
                      onClick={() => void runInspect(text, protectExisting, allowExpired)}
                    >
                      重新体检
                    </button>
                  </div>
                </div>

                {inspectErr ? (
                  <div className="bdl-audit-err">{inspectErr}</div>
                ) : inspect ? (
                  <>
                    <div className="bdl-audit-stats">
                      <span
                        className={`bdl-stat ${inspect.readyCount > 0 ? "is-ok" : "is-bad"}`}
                      >
                        可安全导入 <strong>{inspect.readyCount}</strong>
                      </span>
                      {inspect.repairedCount > 0 ? (
                        <span className="bdl-stat is-repaired">
                          自动修复 <strong>{inspect.repairedCount}</strong>
                        </span>
                      ) : null}
                      {inspect.blockedCount > 0 ? (
                        <span className="bdl-stat is-bad">
                          已拦截危险项 <strong>{inspect.blockedCount}</strong>
                        </span>
                      ) : null}
                      {inspect.protectedCount > 0 ? (
                        <span className="bdl-stat is-warn">
                          防降级保护 <strong>{inspect.protectedCount}</strong>
                        </span>
                      ) : null}
                      {inspect.duplicatesMerged > 0 ? (
                        <span className="bdl-stat">
                          去重合并 <strong>{inspect.duplicatesMerged}</strong>
                        </span>
                      ) : null}
                    </div>

                    {Object.keys(inspect.byPlatform).length > 0 ? (
                      <div className="bdl-chips">
                        {Object.entries(inspect.byPlatform).map(([p, n]) => (
                          <span key={p} className="bdl-chip mono">
                            {p} ×{n}
                          </span>
                        ))}
                      </div>
                    ) : null}

                    {inspect.repairs.length > 0 ? (
                      <div className="bdl-audit-banner is-repaired">
                        <strong>已自动清洗：</strong>
                        {inspect.repairs.slice(0, 3).join("；")}
                        {inspect.repairs.length > 3 ? ` 等 ${inspect.repairs.length} 项` : ""}
                      </div>
                    ) : null}

                    {showDetails && inspect.items.length > 0 ? (
                      <div className="bdl-audit-list">
                        {inspect.items.slice(0, 24).map((item, idx) => {
                          const meta = statusMeta(item.status);
                          const ttl = formatTtl(item.jwtExpiresInSecs);
                          return (
                            <div
                              key={`${item.platform}-${item.label}-${idx}`}
                              className={`bdl-audit-row ${meta.cls}`}
                            >
                              <div className="bdl-audit-row-top">
                                <span className={`bdl-badge ${meta.cls}`}>{meta.label}</span>
                                <span className="bdl-chip mono">{item.platform}</span>
                                <span className="bdl-audit-label">{item.label}</span>
                                <span className="bdl-audit-meta mono">
                                  {ttl ? `JWT ${ttl}` : null}
                                  {item.hasRefresh ? (ttl ? " · 含 Refresh" : "含 Refresh") : null}
                                </span>
                              </div>
                              {item.notes.length > 0 ? (
                                <div className="bdl-audit-notes">{item.notes.join("；")}</div>
                              ) : null}
                            </div>
                          );
                        })}
                        {inspect.items.length > 24 ? (
                          <div className="bdl-audit-more">
                            仅展示前 24 条，共检测到 {inspect.items.length} 条记录
                          </div>
                        ) : null}
                      </div>
                    ) : null}
                  </>
                ) : null}
              </div>
            ) : null}

            {/* ── 防封号安全开关 ── */}
            <RiskPreselectRow
              value={risk}
              onChange={setRisk}
              disabled={importing}
              compact
              title="导入后防风控预绑定"
            />

            <div className="bdl-guards">
              <label className="bdl-check is-strong">
                <input
                  type="checkbox"
                  checked={safeDisabled}
                  onChange={(e) => setSafeDisabled(e.target.checked)}
                />
                <span>
                  安全模式：新导入账号默认先停用（绑好专属代理后再启用参战，已有账号保持原状态）
                </span>
              </label>
              <label className="bdl-check">
                <input
                  type="checkbox"
                  checked={protectExisting}
                  onChange={(e) => setProtectExisting(e.target.checked)}
                />
                <span>防降级保护：拒绝用更旧或残缺凭证覆盖本地已有的健康账号</span>
              </label>
              <div className="bdl-row">
                <input
                  className="input bdl-note"
                  placeholder="可选备注（如：美西住宅号池）"
                  value={note}
                  onChange={(e) => setNote(e.target.value)}
                />
                <label className={`bdl-check${safeDisabled ? " is-dim" : ""}`}>
                  <input
                    type="checkbox"
                    checked={!safeDisabled && autoChannel}
                    disabled={safeDisabled}
                    onChange={(e) => setAutoChannel(e.target.checked)}
                  />
                  <span>自动创建/并入通道（需先关闭安全模式）</span>
                </label>
              </div>
              {inspect && inspect.blockedCount > 0 ? (
                <label className="bdl-check is-warn-opt">
                  <input
                    type="checkbox"
                    checked={allowExpired}
                    onChange={(e) => setAllowExpired(e.target.checked)}
                  />
                  <span>放行已过期令牌（不推荐：仅在明确需要手动续期时勾选）</span>
                </label>
              ) : null}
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
                  服务端极简同步：aetherhub-server import ./aetherhub-accounts.json
                </div>
              </>
            ) : null}
          </div>
        )}
      </div>
    </Modal>
  );
}
