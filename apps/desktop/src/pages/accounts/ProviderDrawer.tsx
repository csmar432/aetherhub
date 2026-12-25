/**
 * 供应商详情抽屉。
 *
 * 标题区：名称、接口格式、此刻的处境，和几件最常按的事 —— 测连通、编辑、接入、「用这家」。
 * 下面先答「网关会不会用它」（通道一节，能就地放进 / 拿出来），再分两页：
 * - 概览与模型：上一次直连测试的结果、网关接力里的处境、声明的模型（点一下复制）；
 * - 凭证与配置：地址、接口格式、Key 放在哪个请求头里、Key 尾号、网站。
 * 页脚：什么时候加的；暂停 / 启用；两步删除。每个动作的结果都是一句 toast。
 */
import { useEffect, useMemo, useState } from "react";
import { laneOf } from "../../gateway/channels";
import { errorText, gateway, keyProviders, providers } from "../../ipc/api";
import type {
  ApiFormat,
  DailyActionLedgerEntry,
  DailyTaskSweepReport,
  GatewayCandidateState,
  GatewayStatus,
  KeyProvider,
} from "../../ipc/types";
import { builtinPoolByFormat } from "../../registry/channels";
import { gatewayChanged } from "../../relay/gatewayBus";
import { confirm } from "../../ui/confirm";
import { CopyButton, Drawer, Health, Icon, Spinner } from "../../ui/primitives";
import { Segmented, Tabs } from "../../ui/Segmented";
import { toast } from "../../ui/toast";
import { fmtMs } from "../../ui/traffic";
import { channelsOfAccount, isCurrentIn } from "./channelPlacement";
import { agoText, DrawerChannels, DrawerFoot, DrawerSection } from "./ChatGptProviderParts";
import { authHeaderLabel, formatLabel, formatPath, hostOf, providerHealth, type ProviderPingResult } from "./keyModel";
import { accountsChanged } from "./platformCounts";
import { AccountRiskSection } from "./AccountRiskSection";
import "./acct-chatgpt-provider.css";

type Tab = "overview" | "config";

const TABS: Array<{ value: Tab; label: string }> = [
  { value: "overview", label: "概览与模型" },
  { value: "config", label: "凭证与配置" },
];

function builtinChannelInfo(format: ApiFormat): { id: string; label: string; prefix: string } | null {
  const pool = builtinPoolByFormat(format);
  if (pool) {
    return { id: pool.id, label: `${pool.label} 内置号池`, prefix: pool.id };
  }
  if (format === "copilot") {
    return { id: "copilot", label: "GitHub Copilot 内置号池", prefix: "copilot" };
  }
  return null;
}

const QUOTA_CAPABLE_POOL_IDS = new Set([
  "workbuddy",
  "trae",
  "loomy",
  "quwork",
  "raccoon",
  "doubao",
  "codearts",
  "kimicode",
  "qwen-code",
  "iflow",
  "bailian-coding",
  "opencode-zen",
]);

const CHECKIN_CAPABLE_POOL_IDS = new Set([
  "workbuddy",
  "trae",
  "loomy",
  "quwork",
  "raccoon",
  "doubao",
  "codearts",
]);

const WORKBUDDY_DRAWER_SURFACES: Array<{ value: string; label: string }> = [
  { value: "codebuddy-cli", label: "CodeBuddy CLI（推荐）" },
  { value: "workbuddy", label: "WorkBuddy 桌面端" },
  { value: "codebuddy-ide", label: "CodeBuddy IDE" },
];

const TRAE_DRAWER_SURFACES: Array<{ value: string; label: string }> = [
  { value: "trae-ide", label: "Trae IDE" },
  { value: "trae-solo", label: "Trae SOLO" },
];

function entryBalanceOf(entry: DailyActionLedgerEntry): string | null {
  const ext = entry as DailyActionLedgerEntry & { creditsAfter?: string | number | null };
  if (ext.creditsAfter != null && String(ext.creditsAfter).trim()) {
    return String(ext.creditsAfter).trim();
  }
  return entry.balanceText?.trim() || null;
}

function dailyStatusMeta(status: DailyActionLedgerEntry["status"]): { label: string; tone: "ok" | "warn" | "bad" } {
  switch (status) {
    case "done":
      return { label: "已完成", tone: "ok" };
    case "already_done":
      return { label: "今日已签", tone: "ok" };
    case "skipped":
      return { label: "已跳过", tone: "warn" };
    case "auth_expired":
      return { label: "凭证过期", tone: "warn" };
    case "error":
      return { label: "失败", tone: "bad" };
    default:
      return { label: status, tone: "warn" };
  }
}

export function ProviderDrawer({
  provider: p,
  status,
  state,
  ping,
  pinging,
  syncingModels,
  dailyCapable,
  dailyEntries = [],
  latestBalance = null,
  clientSurface,
  onClientSurfaceChanged,
  onDailyRefreshed,
  onClose,
  onPing,
  onSyncModels,
  onEdit,
  onChanged,
  onStatusChanged,
  onConnect,
}: {
  provider: KeyProvider;
  /** 页面拉着的网关状态：通道成员、「正在用」都看它。 */
  status: GatewayStatus | null;
  state: GatewayCandidateState | null;
  ping: ProviderPingResult | undefined;
  pinging: boolean;
  syncingModels?: boolean;
  dailyCapable?: boolean;
  dailyEntries?: DailyActionLedgerEntry[];
  latestBalance?: string | null;
  clientSurface?: string | null;
  onClientSurfaceChanged?: (id: string, nextSurface: string) => void;
  onDailyRefreshed?: () => Promise<void>;
  onClose: () => void;
  onPing: () => void;
  onSyncModels?: () => void | Promise<void>;
  onEdit: () => void;
  /** 改了供应商本身（启停、删除）之后，页面重读列表和网关状态。 */
  onChanged: () => Promise<void>;
  /** 只动了通道 / 接力之后，页面重读网关状态。 */
  onStatusChanged: () => Promise<void>;
  onConnect?: () => void;
}) {
  const [tab, setTab] = useState<Tab>("overview");
  const [using, setUsing] = useState(false);
  const [runningDailyAction, setRunningDailyAction] = useState<"credits_sync" | "daily_checkin" | null>(null);
  const [localSyncing, setLocalSyncing] = useState(false);
  const [savingSurface, setSavingSurface] = useState(false);
  const [localSurface, setLocalSurface] = useState<string | null>(clientSurface ?? null);
  const isSyncingModels = syncingModels ?? localSyncing;
  const surfaceOptions =
    p.apiFormat === "workbuddy"
      ? WORKBUDDY_DRAWER_SURFACES
      : p.apiFormat === "trae"
        ? TRAE_DRAWER_SURFACES
        : null;
  const defaultSurface =
    p.apiFormat === "workbuddy" ? "codebuddy-cli" : p.apiFormat === "trae" ? "trae-ide" : "";

  useEffect(() => {
    setLocalSurface(clientSurface ?? null);
  }, [clientSurface, p.id]);

  useEffect(() => {
    if (!surfaceOptions || clientSurface !== undefined) return;
    let alive = true;
    void providers
      .clientSurfaces()
      .then((map) => {
        if (alive) setLocalSurface(map[p.id] ?? null);
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
  }, [surfaceOptions, clientSurface, p.id]);

  const activeSurface = (localSurface?.trim() || defaultSurface);

  async function switchClientSurface(nextSurface: string) {
    if (!surfaceOptions || savingSurface || nextSurface === activeSurface) return;
    setSavingSurface(true);
    try {
      await providers.setClientSurface(p.id, nextSurface);
      setLocalSurface(nextSurface);
      onClientSurfaceChanged?.(p.id, nextSurface);
      gatewayChanged();
      await onChanged();
      const targetLabel = surfaceOptions.find((item) => item.value === nextSurface)?.label ?? nextSurface;
      toast.ok(`已将「${p.name}」协议出口切换为 ${targetLabel}`);
    } catch (err) {
      toast.error(`切换「${p.name}」协议出口失败`, { detail: err });
    } finally {
      setSavingSurface(false);
    }
  }
  const health = p.enabled ? providerHealth(state) : null;
  const builtinChannel = builtinChannelInfo(p.apiFormat);
  const mine = channelsOfAccount(status, "provider", p.id);
  const isLive = builtinChannel
    ? state?.kind === "current" ||
      laneOf(status, builtinChannel.id).candidates.some(
        (c) => c.label.toLowerCase() === p.name.toLowerCase() && c.state.kind === "current",
      )
    : mine.some((c) => isCurrentIn(c, p.id));
  const riskPlatform = builtinChannel ? builtinChannel.id : "provider";
  const showDailySection = Boolean(
    builtinChannel && (dailyCapable ?? QUOTA_CAPABLE_POOL_IDS.has(builtinChannel.id)),
  );
  const supportsCheckin = Boolean(builtinChannel && CHECKIN_CAPABLE_POOL_IDS.has(builtinChannel.id));

  async function useIt() {
    setUsing(true);
    try {
      const next = builtinChannel
        ? await gateway.platformSetCurrent(builtinChannel.id, p.name)
        : await keyProviders.prefer(p.name);
      await onStatusChanged();
      const becameLive = builtinChannel
        ? laneOf(next, builtinChannel.id).candidates.some(
            (c) => c.label.toLowerCase() === p.name.toLowerCase() && c.state.kind === "current",
          )
        : channelsOfAccount(next, "provider", p.id).some((c) => isCurrentIn(c, p.id));
      if (becameLive) {
        toast.ok(`网关现在先用「${p.name}」`);
      } else {
        toast.info(`网关这会儿还在用别家`, { detail: "它此刻接不了请求（冷却或额度到线），恢复后才会轮到它。" });
      }
    } catch (err) {
      toast.error(`没能让网关先用「${p.name}」`, { detail: err });
    } finally {
      setUsing(false);
    }
  }

  async function handleSyncModels() {
    if (onSyncModels) {
      await onSyncModels();
      return;
    }
    setLocalSyncing(true);
    try {
      const res = await keyProviders.syncModels(p.id);
      gatewayChanged();
      await onChanged();
      toast.ok(`已从上游同步 ${res.total} 个模型${res.added > 0 ? `（新增 ${res.added} 个）` : ""}`);
    } catch (err) {
      toast.error(`同步「${p.name}」模型列表失败`, { detail: err });
    } finally {
      setLocalSyncing(false);
    }
  }

  async function runDailyAction(action: "credits_sync" | "daily_checkin") {
    if (!builtinChannel) return;
    setRunningDailyAction(action);
    const actionLabel = action === "credits_sync" ? "刷新额度" : "每日签到";
    try {
      const rep: DailyTaskSweepReport = await gateway.keepaliveRunDailyNow(builtinChannel.id, action, p.id);
      await onDailyRefreshed?.();
      gatewayChanged();

      const pid = p.id.trim().toLowerCase();
      const pname = p.name.trim().toLowerCase();
      const matched = rep.entries.filter((e) => {
        const eid = e.accountId.trim().toLowerCase();
        const elabel = e.accountLabel.trim().toLowerCase();
        return eid === pid || eid === pname || elabel === pname;
      });
      const entries = matched.length > 0 ? matched : rep.entries;
      const failEntry =
        entries.find((e) => e.status === "error" || e.status === "auth_expired") ?? entries[0];
      const okEntry = entries.find((e) => e.status === "done") ?? entries[0];
      const alreadyEntry = entries.find((e) => e.status === "already_done") ?? entries[0];
      const skipEntry = entries.find((e) => e.status === "skipped") ?? entries[0];

      if (rep.failed > 0) {
        toast.error(`「${p.name}」${actionLabel}失败`, {
          detail: failEntry?.summary || `失败 ${rep.failed} 项`,
        });
      } else if (rep.done > 0) {
        const bal = okEntry ? entryBalanceOf(okEntry) : null;
        const summary = okEntry?.summary?.trim() || "";
        const reward = okEntry?.rewardDelta?.trim() || "";
        const titleSuffix = bal ? `：${bal}` : reward ? `（${reward}）` : "";
        const detailParts = [reward && bal ? reward : "", summary && (!bal || !summary.includes(bal)) ? summary : ""].filter(Boolean);
        toast.ok(`「${p.name}」${actionLabel}完成${titleSuffix}`, {
          detail: detailParts.length > 0 ? detailParts.join(" · ") : undefined,
        });
      } else if (rep.alreadyDone > 0) {
        const bal = alreadyEntry ? entryBalanceOf(alreadyEntry) : null;
        toast.info(`「${p.name}」今日已执行${action === "daily_checkin" ? "签到" : "同步"}${bal ? `（${bal}）` : ""}`, {
          detail: alreadyEntry?.summary || undefined,
        });
      } else {
        toast.info(`「${p.name}」${actionLabel}已跳过`, {
          detail: skipEntry?.summary || "当前无可执行项",
        });
      }
    } catch (err) {
      toast.error(`「${p.name}」${actionLabel}失败`, { detail: errorText(err) });
    } finally {
      setRunningDailyAction(null);
    }
  }

  async function setEnabled(on: boolean) {
    if (!on && isLive) {
      const ok = await confirm("网关正在用这家。暂停后下一个请求会换一家，进行中的对话会丢上游缓存。", {
        title: `暂停「${p.name}」？`,
        okLabel: "暂停",
        danger: true,
      });
      if (!ok) return;
    }
    try {
      await keyProviders.setEnabled(p.id, on);
      gatewayChanged();
      await onChanged();
      toast.ok(on ? `已启用「${p.name}」` : `已暂停「${p.name}」，网关不会再用它`);
    } catch (err) {
      toast.error(on ? `没能启用「${p.name}」` : `没能暂停「${p.name}」`, { detail: err });
    }
  }

  async function remove() {
    try {
      await keyProviders.remove(p.id);
    } catch (err) {
      toast.error(`没能删除「${p.name}」`, { detail: err });
      throw err;
    }
    toast.ok(`已删除「${p.name}」`);
    accountsChanged();
    gatewayChanged();
    onClose();
    await onChanged();
  }

  const canUse = builtinChannel ? p.enabled : p.enabled && mine.length > 0;
  const useTitle = !p.enabled
    ? "它暂停着：先在页脚启用"
    : !builtinChannel && mine.length === 0
      ? "先把它放进一条通道"
      : builtinChannel
        ? `让「${builtinChannel.label}」优先使用这家`
        : "让网关在它所在的通道里先用这家";

  const useKey = isLive ? (
    <button type="button" className="btn btn-sm dr-cta" disabled title="网关此刻正先用这家">
      <Icon name="gateway" size={13} />
      网关正在用
    </button>
  ) : (
    <button
      type="button"
      className="btn btn-sm btn-primary dr-cta"
      disabled={using || !canUse}
      title={useTitle}
      onClick={() => void useIt()}
    >
      {using ? <Spinner /> : <Icon name="gateway" size={13} />}
      用这家
    </button>
  );

  const head = (
    <div className="dr-id">
      <div className="dr-title">
        <Icon name="key" size={18} />
        <span className="dr-email selectable truncate" title={p.name}>
          {p.name}
        </span>
        <CopyButton value={p.name} icon label="复制名称" />
      </div>
      <div className="dr-badges">
        <span className="plan">{formatLabel(p.apiFormat)}</span>
        <span className="dr-meta">
          {!p.enabled ? <span>已暂停</span> : health && health.tone !== "ok" ? <Health tone={health.tone}>{health.text}</Health> : null}
          <span className="mono">{hostOf(p.baseUrl)}</span>
          <span>{p.models.length} 个模型</span>
        </span>
      </div>
      <div className="dr-actions">
        <button
          type="button"
          className="btn btn-sm btn-icon btn-soft"
          data-tip={pinging ? "测连通中…" : "测连通"}
          aria-label="测连通"
          disabled={pinging}
          onClick={onPing}
        >
          {pinging ? <Spinner /> : <Icon name="gauge" size={14} />}
        </button>
        <button type="button" className="btn btn-sm btn-soft" onClick={onEdit}>
          <Icon name="pencil" size={12} />
          编辑
        </button>
        {onConnect ? (
          <button type="button" className="btn btn-sm btn-quiet" onClick={onConnect}>
            接入
          </button>
        ) : null}
        {useKey}
      </div>
    </div>
  );

  const foot = (
    <DrawerFoot
      meta={`${agoText(p.createdAt)}添加`}
      enabled={p.enabled}
      onToggle={setEnabled}
      deleteWarning={
        isLive
          ? "会连同 API Key 一起从本机删掉，不可恢复。网关正在用它，客户端路由指着它的模型会换到别家。"
          : "会连同 API Key 一起从本机删掉，不可恢复；客户端路由指着它的模型会换到别家。"
      }
      onDelete={remove}
    />
  );

  return (
    <Drawer label={`供应商详情 ${p.name}`} onClose={onClose} head={head} footer={foot}>
      <div className="dr-body">
        {builtinChannel ? (
          <DrawerSection title="内置网关号池">
            <div className="cgp-line">
              <span className="cgp-none">
                {p.enabled
                  ? `已启用，自动参与「${builtinChannel.label}」（${builtinChannel.prefix}/），无需新建供应商通道。`
                  : `已暂停，暂不参与「${builtinChannel.label}」；可在页脚或「接入 → 网关选号」重新启用。`}
              </span>
              {onConnect ? (
                <button type="button" className="btn btn-sm" onClick={onConnect}>
                  去网关接入
                </button>
              ) : null}
            </div>
          </DrawerSection>
        ) : (
          <DrawerChannels
            status={status}
            platform="provider"
            platformLabel="供应商"
            accountId={p.id}
            enabled={p.enabled}
            addable={p.enabled}
            unit="家"
            onChanged={onStatusChanged}
          />
        )}

        <Tabs<Tab> size="sm" value={tab} items={TABS} onChange={setTab} label="供应商详情分页" className="cgp-tabs" />

        {tab === "overview" ? (
          <div className="cgp-pane">
            {surfaceOptions ? (
              <DrawerSection
                title="协议出口身份"
                aside={savingSurface ? <Spinner /> : <span className="mono">{activeSurface}</span>}
              >
                <div style={{ display: "flex", flexDirection: "column", gap: 8 }}>
                  <Segmented<string>
                    size="sm"
                    label="协议出口身份"
                    value={activeSurface}
                    onChange={(next) => void switchClientSurface(next)}
                    items={surfaceOptions.map((item) => ({
                      ...item,
                      disabled: savingSurface,
                    }))}
                  />
                  <p className="cgp-none">
                    {p.apiFormat === "workbuddy"
                      ? "号池默认推荐 CodeBuddy CLI 出口（免本地设备令牌风控，兼容 WorkBuddy / CodeBuddy 账号），切换后下一次上游请求立即生效。"
                      : "按需在 Trae IDE 与 Trae SOLO 协议出口间一键切换，切换后下一次上游请求立即生效。"}
                  </p>
                </div>
              </DrawerSection>
            ) : null}
            {showDailySection ? (
              <DrawerSection
                title={supportsCheckin ? "额度与每日签到" : "额度同步"}
                aside={
                  <div style={{ display: "inline-flex", alignItems: "center", gap: 6, flexWrap: "wrap" }}>
                    <button
                      type="button"
                      className="btn btn-sm btn-soft"
                      disabled={runningDailyAction !== null || !p.enabled}
                      title={p.enabled ? "只读查询此账号当前额度/积分余额" : "请先启用该账号"}
                      onClick={() => void runDailyAction("credits_sync")}
                    >
                      <Icon
                        name="refresh"
                        size={12}
                        className={runningDailyAction === "credits_sync" ? "is-spinning" : undefined}
                      />
                      {runningDailyAction === "credits_sync" ? "刷新中…" : "刷新此号额度"}
                    </button>
                    {supportsCheckin ? (
                      <button
                        type="button"
                        className="btn btn-sm btn-soft"
                        disabled={runningDailyAction !== null || !p.enabled}
                        title={p.enabled ? "执行此账号的每日签到或活动领奖" : "请先启用该账号"}
                        onClick={() => void runDailyAction("daily_checkin")}
                      >
                        {runningDailyAction === "daily_checkin" ? <Spinner /> : <Icon name="check" size={12} />}
                        {runningDailyAction === "daily_checkin" ? "签到中…" : "执行此号签到"}
                      </button>
                    ) : null}
                  </div>
                }
              >
                <div className="cgp-daily-strip">
                  {(() => {
                    const effectiveBalance =
                      latestBalance ||
                      dailyEntries.map(entryBalanceOf).find((v): v is string => Boolean(v)) ||
                      null;
                    const lastCheckin = dailyEntries.find(
                      (e) => e.actionId !== "credits_sync" && e.actionId !== "quota_sync",
                    );
                    const lastSummary = dailyEntries.find((e) => e.summary?.trim())?.summary?.trim() || null;
                    return (
                      <>
                        <div className="cgp-daily-balance">
                          <span className="cgp-daily-balance-k">最新积分 / 额度</span>
                          <span
                            className="cgp-daily-balance-v mono"
                            style={!effectiveBalance ? { color: "var(--color-faint)", fontWeight: 400 } : undefined}
                          >
                            {effectiveBalance ?? "未检测（点右上角「刷新此号额度」）"}
                          </span>
                        </div>
                        {supportsCheckin && lastCheckin ? (
                          <div
                            style={{
                              display: "flex",
                              alignItems: "center",
                              justifyContent: "space-between",
                              gap: 8,
                              fontSize: 12,
                              color: "var(--color-ink-2)",
                            }}
                          >
                            <span>最近签到状态</span>
                            <span style={{ display: "inline-flex", alignItems: "center", gap: 6 }}>
                              <span
                                className={`pill${
                                  dailyStatusMeta(lastCheckin.status).tone === "ok"
                                    ? " pill-ok"
                                    : dailyStatusMeta(lastCheckin.status).tone === "bad"
                                      ? " pill-bad"
                                      : " pill-quiet"
                                }`}
                              >
                                {dailyStatusMeta(lastCheckin.status).label}
                              </span>
                              <span className="faint tiny">{lastCheckin.lastDate}</span>
                            </span>
                          </div>
                        ) : null}
                        {dailyEntries.length > 0 ? (
                          <div className="cgp-daily-list">
                            {dailyEntries.map((entry) => {
                              const st = dailyStatusMeta(entry.status);
                              const bal = entryBalanceOf(entry);
                              const isErr = st.tone === "bad" || entry.status === "auth_expired";
                              return (
                                <div
                                  key={`${entry.actionId}-${entry.lastDate}-${entry.lastAt}`}
                                  className="cgp-daily-row"
                                  style={isErr ? { alignItems: "flex-start" } : undefined}
                                >
                                  <span
                                    className={`pill${
                                      st.tone === "ok"
                                        ? " pill-ok"
                                        : st.tone === "bad"
                                          ? " pill-bad"
                                          : " pill-quiet"
                                    }`}
                                  >
                                    {st.label}
                                  </span>
                                  <span className="cgp-daily-act">{entry.actionLabel}</span>
                                  {entry.rewardDelta ? (
                                    <span className="cgp-daily-reward mono">{entry.rewardDelta}</span>
                                  ) : null}
                                  {bal ? (
                                    <span className="cgp-daily-reward mono">{bal}</span>
                                  ) : null}
                                  {entry.summary ? (
                                    <span
                                      className={isErr ? "cgp-reason" : "cgp-daily-sum truncate"}
                                      style={isErr ? { fontSize: 11.5 } : undefined}
                                      title={entry.summary}
                                    >
                                      {entry.summary}
                                    </span>
                                  ) : null}
                                </div>
                              );
                            })}
                          </div>
                        ) : (
                          <p className="cgp-none">
                            {lastSummary ||
                              (supportsCheckin
                                ? "暂无签到或额度同步记录，点右上角「刷新此号额度」或「执行此号签到」立即检测。"
                                : "暂无额度同步记录，点右上角「刷新此号额度」立即检测。")}
                          </p>
                        )}
                      </>
                    );
                  })()}
                </div>
              </DrawerSection>
            ) : null}
            <PingSection ping={ping} pinging={pinging} health={health} onPing={onPing} />
            <ModelsSection
              models={p.models}
              prefix={builtinChannel?.prefix ?? "provider"}
              syncing={isSyncingModels}
              onSync={() => void handleSyncModels()}
            />
          </div>
        ) : (
          <div className="cgp-pane">
            <DrawerSection title="接口">
              <div className="kv">
                <Row label="地址" value={p.baseUrl} copy={p.baseUrl} mono />
                <Row label="接口格式" value={`${formatLabel(p.apiFormat)} · ${formatPath(p.apiFormat)}`} />
                <Row label="认证头" value={authHeaderLabel(p.apiFormat, p.authField)} mono />
                <Row label="API Key" value={p.keyTail ? `••••${p.keyTail}` : "—"} mono />
                {p.website ? <Row label="网站" value={p.website} copy={p.website} mono /> : null}
              </div>
              <p className="cgp-none">凭证只存在本机，这里只看得到尾号。要换凭证、地址或模型，点上面的「编辑」。</p>
            </DrawerSection>
            <AccountRiskSection platform={riskPlatform} accountId={p.id} accountLabel={p.name} />
          </div>
        )}
      </div>
    </Drawer>
  );
}

/** 上一次直连测试（不经过网关）和它此刻在网关接力里的处境。 */
function PingSection({
  ping,
  pinging,
  health,
  onPing,
}: {
  ping: ProviderPingResult | undefined;
  pinging: boolean;
  health: ReturnType<typeof providerHealth>;
  onPing: () => void;
}) {
  const at = ping ? `${agoText(new Date(ping.at).toISOString())}测的` : undefined;
  return (
    <DrawerSection title="连通" aside={pinging ? "正在测…" : at}>
      {!ping ? (
        <div className="cgp-line">
          <span className="cgp-none">还没测过。直连这家发一句，看 Key、地址、模型通不通。</span>
          <button type="button" className="btn btn-sm" disabled={pinging} onClick={onPing}>
            {pinging ? <Spinner /> : <Icon name="gauge" size={12} />}
            测一次
          </button>
        </div>
      ) : (
        <>
          <div className="kv">
            {ping.ok ? (
              <>
                <Row label="结果" value={`连得通 · ${fmtMs(ping.r.durationMs)}`} />
                <Row label="模型" value={ping.r.model || "—"} mono />
                {ping.r.text ? <Row label="回复" value={`“${ping.r.text.trim()}”`} /> : null}
              </>
            ) : (
              <Row label="结果" value="连不上" tone="bad" />
            )}
            {health && health.tone !== "ok" ? <Row label="接力" value={health.text} tone={health.tone === "bad" ? "bad" : undefined} /> : null}
          </div>
          {/* 上游的原话整段给出来：一行截断的「403：积分…」看不出该去充值还是换 Key。 */}
          {!ping.ok ? <p className="cgp-reason selectable">{ping.error}</p> : null}
        </>
      )}
    </DrawerSection>
  );
}

/** 声明的模型：点一下复制。多了给一个筛子；右上角提供实时从上游同步模型目录按钮。 */
function ModelsSection({
  models,
  prefix = "provider",
  syncing = false,
  onSync,
}: {
  models: string[];
  prefix?: string;
  syncing?: boolean;
  onSync?: () => void;
}) {
  const [query, setQuery] = useState("");
  const shown = useMemo(() => {
    const q = query.trim().toLowerCase();
    return q ? models.filter((m) => m.toLowerCase().includes(q)) : models;
  }, [models, query]);

  async function copy(m: string) {
    try {
      await navigator.clipboard.writeText(m);
      toast.ok(`已复制 ${m}`);
    } catch (err) {
      toast.error("没能复制", { detail: err });
    }
  }

  const aside = (
    <>
      {models.length > 8 ? (
        <label className="ti-search cgp-model-search">
          <Icon name="search" size={12} />
          <input
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            onKeyDown={(e) => {
              // Esc 先清空；空了再交给抽屉去关（Esc 栈认 defaultPrevented）。
              if (e.key === "Escape" && query) {
                e.preventDefault();
                setQuery("");
              }
            }}
            placeholder="筛选模型"
            spellCheck={false}
            aria-label="筛选模型"
          />
        </label>
      ) : null}
      {onSync ? (
        <button
          type="button"
          className="btn btn-sm btn-soft"
          disabled={syncing}
          onClick={onSync}
          title="从上游实时拉取最新可用模型列表"
        >
          <Icon name="refresh" size={13} className={syncing ? "is-spinning" : undefined} />
          {syncing ? "同步中…" : "同步模型"}
        </button>
      ) : null}
    </>
  );

  return (
    <DrawerSection title={`模型 · ${models.length}`} aside={aside}>
      {shown.length > 0 ? (
        <div className="cgp-models">
          {shown.map((m) => (
            <button key={m} type="button" className="cgp-model" title="点一下复制" onClick={() => void copy(m)}>
              <span className="truncate">{m}</span>
            </button>
          ))}
        </div>
      ) : (
        <p className="cgp-none">{models.length ? "没有对得上的模型。" : "还没声明模型，点「编辑」加几个。"}</p>
      )}
      {models.length ? (
        <p className="cgp-none">
          网关里写成 <code className="mono">{prefix}/模型名</code>（开启裸名聚合后可直接写模型名）；多号同名时按优先级自动接力。
        </p>
      ) : null}
    </DrawerSection>
  );
}

function Row({
  label,
  value,
  copy,
  mono,
  tone,
}: {
  label: string;
  value: string;
  copy?: string;
  mono?: boolean;
  tone?: "bad";
}) {
  return (
    <div className="kv-row">
      <span className="kv-k">{label}</span>
      <span className="kv-v">
        <span className={`truncate${mono ? " mono" : ""}${tone === "bad" ? " cgp-v-bad" : ""}`} title={value}>
          {value}
        </span>
        {copy ? <CopyButton value={copy} icon label={`复制${label}`} /> : null}
      </span>
    </div>
  );
}
