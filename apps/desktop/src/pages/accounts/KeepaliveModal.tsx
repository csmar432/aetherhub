/**
 * 全渠道个性化后台保活守护控制台（Master-Detail Keepalive Console）。
 *
 * - 顶栏全局守护条：主开关、聚合计数（续期 / 心跳 / 热同步 / 熔断）、免打扰时段指示；
 * - 渠道个性化策略（默认双栏 Master-Detail）：
 *   - 左侧全渠道导航栏（有号 / 全部 / 异常筛选、健康指示点、行内快捷开关）；
 *   - 右侧能力驱动策略检视器（协议提示、预设档位、临期窗口/心跳滑块、本机热同步、免打扰覆盖、熔断阈值与重置、单渠道巡检与事件流）；
 * - 全局默认与日志：全局预设、巡检周期、全局热同步与免打扰时段、一键重置全部渠道，以及可筛选的全渠道保活事件流。
 */
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { errorText, gateway } from "../../ipc/api";
import type {
  ChannelKeepalivePatch,
  ChannelKeepalivePolicyView,
  DailyActionLedgerEntry,
  KeepaliveEvent,
  KeepalivePreset,
  KeepaliveStatus,
  QuietHoursConfig,
} from "../../ipc/types";
import { ChannelLogo } from "../../relay/ChannelPicker";
import { gatewayChanged } from "../../relay/gatewayBus";
import { Banner, Icon, Modal, Spinner, Switch } from "../../ui/primitives";
import { Segmented } from "../../ui/Segmented";
import { toast } from "../../ui/toast";
import { accountsChanged } from "./platformCounts";

type ViewMode = "channels" | "global";
type RailFilter = "with_accounts" | "all" | "abnormal";
type QuietHoursMode = "global" | "off" | "custom";
type GlobalPreset = Exclude<KeepalivePreset, "custom">;

const INTERVAL_OPTIONS: { value: string; label: string }[] = [
  { value: "180", label: "3 分钟" },
  { value: "300", label: "5 分钟（推荐）" },
  { value: "600", label: "10 分钟" },
  { value: "900", label: "15 分钟" },
];

const CHANNEL_PRESET_ITEMS: { value: KeepalivePreset; label: string }[] = [
  { value: "conservative", label: "保守省流" },
  { value: "balanced", label: "平衡推荐" },
  { value: "active", label: "积极高可用" },
  { value: "custom", label: "自定义" },
];

const GLOBAL_PRESET_ITEMS: { value: GlobalPreset; label: string }[] = [
  { value: "conservative", label: "保守省流" },
  { value: "balanced", label: "平衡推荐" },
  { value: "active", label: "积极高可用" },
];

const QUIET_MODE_ITEMS: { value: QuietHoursMode; label: string }[] = [
  { value: "global", label: "跟随全局" },
  { value: "off", label: "全天不停" },
  { value: "custom", label: "自定义时段" },
];

const FAILURE_THRESHOLD_OPTIONS = [1, 2, 3, 5, 8, 10];
const COOLDOWN_OPTIONS: { secs: number; label: string }[] = [
  { secs: 300, label: "5 分钟" },
  { secs: 900, label: "15 分钟" },
  { secs: 1800, label: "30 分钟" },
  { secs: 3600, label: "60 分钟" },
  { secs: 7200, label: "2 小时" },
  { secs: 21600, label: "6 小时" },
];

const HOURS = Array.from({ length: 24 }, (_, i) => i);

function padHour(h: number): string {
  return `${String(((h % 24) + 24) % 24).padStart(2, "0")}:00`;
}

function normalizePlatformKey(raw?: string | null): string | null {
  if (!raw) return null;
  const norm = raw.trim().toLowerCase().replace(/^brand:/, "").replace(/_/g, "-");
  if (!norm || norm === "provider" || norm === "presets") return null;
  return norm;
}

function formatTime(iso?: string | null): string {
  if (!iso) return "尚未巡检";
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return iso;
  return d.toLocaleTimeString("zh-CN", { hour12: false });
}

function formatMargin(secs: number): string {
  if (secs < 300) {
    if (secs >= 60 && secs % 60 === 0) return `${secs}s (${secs / 60}m)`;
    return `${secs}s`;
  }
  if (secs < 3600) {
    const m = Math.floor(secs / 60);
    const rem = secs % 60;
    return rem === 0 ? `${m}m` : `${m}m ${rem}s`;
  }
  const h = Math.floor(secs / 3600);
  const remM = Math.floor((secs % 3600) / 60);
  return remM === 0 ? `${h}h` : `${h}h ${remM}m`;
}

function formatCadence(secs: number): string {
  if (secs < 3600) {
    return `${Math.max(1, Math.round(secs / 60))} 分钟`;
  }
  const h = Math.floor(secs / 3600);
  const remM = Math.floor((secs % 3600) / 60);
  return remM === 0 ? `${h} 小时` : `${h} 小时 ${remM} 分`;
}

function marginStepFor(min: number, max: number): number {
  const span = max - min;
  if (span <= 300) return 15;
  if (span <= 3600) return 60;
  return 300;
}

function cadenceStepFor(min: number, max: number): number {
  const span = max - min;
  if (span <= 7200) return 300;
  if (span <= 86400) return 1800;
  return 3600;
}

function strategyMeta(strategy: string): { label: string; cls: string } {
  switch (strategy) {
    case "jwt_refresh":
      return { label: "OAuth/JWT 临期续期", cls: "is-jwt" };
    case "pat_exchange":
      return { label: "PAT 静默换新", cls: "is-pat" };
    case "session_heartbeat":
      return { label: "会话滑动心跳", cls: "is-hb" };
    case "health_probe":
      return { label: "轻量只读探活", cls: "is-probe" };
    default:
      return { label: strategy, cls: "" };
  }
}

function eventBadge(action: KeepaliveEvent["action"]): { label: string; cls: string } {
  switch (action) {
    case "refreshed":
      return { label: "静默续期", cls: "is-ok" };
    case "heartbeat":
      return { label: "心跳保活", cls: "is-repaired" };
    case "resynced":
      return { label: "热同步", cls: "is-ok" };
    case "checkin":
      return { label: "每日签到", cls: "is-ok" };
    case "reward":
      return { label: "活动领奖", cls: "is-ok" };
    case "quota":
      return { label: "额度同步", cls: "is-repaired" };
    case "circuit":
      return { label: "熔断", cls: "is-warn" };
    case "error":
      return { label: "需关注", cls: "is-bad" };
    default:
      return { label: action, cls: "is-warn" };
  }
}

function dailyKindLabel(kind: string): string {
  switch (kind) {
    case "check_in":
      return "签到";
    case "activity":
      return "活动";
    case "quota_sync":
      return "额度";
    default:
      return kind;
  }
}

function ledgerStatusMeta(status: DailyActionLedgerEntry["status"]): { label: string; cls: string } {
  switch (status) {
    case "done":
      return { label: "已完成", cls: "is-ok" };
    case "already_done":
      return { label: "今日已签", cls: "is-repaired" };
    case "skipped":
      return { label: "已跳过", cls: "is-warn" };
    case "auth_expired":
      return { label: "凭证过期", cls: "is-warn" };
    case "error":
      return { label: "失败", cls: "is-bad" };
    default:
      return { label: status, cls: "is-warn" };
  }
}

function isChannelAbnormal(ch: ChannelKeepalivePolicyView): boolean {
  return (
    ch.circuitBreaker.state === "open" ||
    ch.circuitBreaker.state === "half_open" ||
    ch.totalErrors > 0 ||
    ch.circuitBreaker.consecutiveFailures > 0
  );
}

function channelHealthDot(
  ch: ChannelKeepalivePolicyView,
  globalEnabled: boolean,
): { cls: string; title: string } {
  if (!globalEnabled || !ch.enabled) {
    return { cls: "is-off", title: !globalEnabled ? "全局保活已暂停" : "该渠道保活已关闭" };
  }
  if (ch.circuitBreaker.state === "open") {
    return { cls: "is-bad", title: "渠道已熔断" };
  }
  if (ch.circuitBreaker.state === "half_open" || ch.totalErrors > 0 || ch.circuitBreaker.consecutiveFailures > 0) {
    return { cls: "is-warn", title: "渠道存在异常或半开探测中" };
  }
  return { cls: "is-ok", title: "运行健康" };
}

export function KeepaliveModal({
  initialChannel,
  onClose,
  onUpdated,
}: {
  initialChannel?: string;
  onClose: () => void;
  onUpdated?: (status: KeepaliveStatus) => void;
}) {
  const [status, setStatus] = useState<KeepaliveStatus | null>(null);
  const [loading, setLoading] = useState(true);
  const [saving, setSaving] = useState(false);
  const [runningPlatform, setRunningPlatform] = useState<string | null>(null);
  const [runningDailyKey, setRunningDailyKey] = useState<string | null>(null);
  const [err, setErr] = useState<string | null>(null);

  const [view, setView] = useState<ViewMode>("channels");
  const [railFilter, setRailFilter] = useState<RailFilter>("all");
  const [selectedPlatform, setSelectedPlatform] = useState<string | null>(() =>
    normalizePlatformKey(initialChannel),
  );
  const initializedSelectionRef = useRef(false);

  // 滑块本地草稿，避免拖动时高频发 IPC
  const [marginDraft, setMarginDraft] = useState<number | null>(null);
  const [cadenceDraft, setCadenceDraft] = useState<number | null>(null);
  const marginTimerRef = useRef<number | null>(null);
  const cadenceTimerRef = useRef<number | null>(null);

  // 全局日志筛选
  const [logPlatform, setLogPlatform] = useState<string>("all");
  const [logAction, setLogAction] = useState<string>("all");

  const load = useCallback(async () => {
    try {
      const next = await gateway.keepaliveStatus();
      setStatus(next);
      onUpdated?.(next);
      setErr(null);

      if (!initializedSelectionRef.current && next.channels.length > 0) {
        initializedSelectionRef.current = true;
        const requested = normalizePlatformKey(initialChannel);
        const matched = requested
          ? next.channels.find((c) => c.platform === requested)
          : undefined;
        const firstWithAccounts = next.channels.find((c) => c.totalAccounts > 0);
        const picked = matched ?? firstWithAccounts ?? next.channels[0]!;
        setSelectedPlatform(picked.platform);
        const anyHasAccounts = next.channels.some((c) => c.totalAccounts > 0);
        setRailFilter(anyHasAccounts && picked.totalAccounts > 0 ? "with_accounts" : "all");
      }
    } catch (e) {
      setErr(errorText(e));
    } finally {
      setLoading(false);
    }
  }, [initialChannel, onUpdated]);

  useEffect(() => {
    void load();
    const timer = window.setInterval(() => {
      void load();
    }, 5000);
    return () => window.clearInterval(timer);
  }, [load]);

  useEffect(() => {
    return () => {
      if (marginTimerRef.current !== null) window.clearTimeout(marginTimerRef.current);
      if (cadenceTimerRef.current !== null) window.clearTimeout(cadenceTimerRef.current);
    };
  }, []);

  const channels = status?.channels ?? [];

  const withAccountsCount = useMemo(
    () => channels.filter((c) => c.totalAccounts > 0).length,
    [channels],
  );
  const abnormalCount = useMemo(
    () => channels.filter((c) => isChannelAbnormal(c)).length,
    [channels],
  );

  const selectedChannel = useMemo(() => {
    if (channels.length === 0) return null;
    if (selectedPlatform) {
      const found = channels.find((c) => c.platform === selectedPlatform);
      if (found) return found;
    }
    return channels[0] ?? null;
  }, [channels, selectedPlatform]);

  // 切换选中渠道时清空滑块草稿与未发出的防抖提交
  useEffect(() => {
    if (marginTimerRef.current !== null) {
      window.clearTimeout(marginTimerRef.current);
      marginTimerRef.current = null;
    }
    if (cadenceTimerRef.current !== null) {
      window.clearTimeout(cadenceTimerRef.current);
      cadenceTimerRef.current = null;
    }
    setMarginDraft(null);
    setCadenceDraft(null);
  }, [selectedChannel?.platform]);

  const visibleChannels = useMemo(() => {
    if (railFilter === "all") return channels;
    if (railFilter === "abnormal") {
      return channels.filter((c) => isChannelAbnormal(c));
    }
    // 有号视图下始终保证当前选中渠道可见、可点
    return channels.filter(
      (c) => c.totalAccounts > 0 || (selectedChannel != null && c.platform === selectedChannel.platform),
    );
  }, [channels, railFilter, selectedChannel]);

  const channelEvents = useMemo(() => {
    if (!status || !selectedChannel) return [];
    return status.recentEvents
      .filter((ev) => ev.platform.toLowerCase() === selectedChannel.platform.toLowerCase())
      .slice(0, 6);
  }, [status, selectedChannel]);

  const filteredGlobalEvents = useMemo(() => {
    if (!status) return [];
    return status.recentEvents.filter((ev) => {
      if (logPlatform !== "all" && ev.platform.toLowerCase() !== logPlatform.toLowerCase()) {
        return false;
      }
      if (logAction !== "all" && ev.action !== logAction) {
        return false;
      }
      return true;
    });
  }, [status, logPlatform, logAction]);

  const patchGlobal = useCallback(
    async (
      patch: {
        enabled?: boolean;
        autoResyncLocal?: boolean;
        intervalSecs?: number;
        preset?: KeepalivePreset;
        quietHours?: QuietHoursConfig;
        resetChannels?: boolean;
      },
      successMsg?: string,
    ) => {
      setSaving(true);
      setErr(null);
      try {
        const next = await gateway.keepaliveSetConfig(patch);
        setStatus(next);
        onUpdated?.(next);
        if (successMsg) toast.ok(successMsg);
      } catch (e) {
        setErr(errorText(e));
      } finally {
        setSaving(false);
      }
    },
    [onUpdated],
  );

  const patchChannel = useCallback(
    async (patch: ChannelKeepalivePatch, successMsg?: string) => {
      setSaving(true);
      setErr(null);
      try {
        const next = await gateway.keepaliveSetChannelConfig(patch);
        setStatus(next);
        onUpdated?.(next);
        if (successMsg) toast.ok(successMsg);
      } catch (e) {
        setErr(errorText(e));
      } finally {
        setSaving(false);
      }
    },
    [onUpdated],
  );

  const resetCircuit = useCallback(
    async (platform?: string | null) => {
      setSaving(true);
      setErr(null);
      try {
        const next = await gateway.keepaliveResetCircuit(platform ?? null);
        setStatus(next);
        onUpdated?.(next);
        toast.ok(platform ? `已重置 ${platform} 熔断状态` : "已重置全部渠道熔断器");
      } catch (e) {
        setErr(errorText(e));
      } finally {
        setSaving(false);
      }
    },
    [onUpdated],
  );

  const triggerRunNow = useCallback(
    async (platform?: string | null, label?: string) => {
      const key = platform ?? "__all__";
      setRunningPlatform(key);
      setErr(null);
      try {
        const rep = await gateway.keepaliveRunNow(platform ?? null);
        accountsChanged();
        gatewayChanged();
        await load();
        const scopeText = label ? `${label} 巡检完成` : "全渠道巡检完成";
        toast.ok(
          `${scopeText}：检查 ${rep.checked} 个启用号 · 续期 ${rep.refreshed} · 心跳 ${rep.heartbeats} · 热同步 ${rep.resynced}${
            rep.errors > 0 ? ` · 异常 ${rep.errors}` : ""
          }`,
        );
      } catch (e) {
        setErr(errorText(e));
      } finally {
        setRunningPlatform(null);
      }
    },
    [load],
  );

  const patchDailyGlobal = useCallback(
    async (
      patch: {
        dailyTasksEnabled?: boolean;
        dailyStartHour?: number;
        dailyEndHour?: number;
      },
      successMsg?: string,
    ) => {
      setSaving(true);
      setErr(null);
      try {
        const next = await gateway.keepaliveSetDailyConfig(patch);
        setStatus(next);
        onUpdated?.(next);
        if (successMsg) toast.ok(successMsg);
      } catch (e) {
        setErr(errorText(e));
      } finally {
        setSaving(false);
      }
    },
    [onUpdated],
  );

  const triggerRunDaily = useCallback(
    async (platform?: string | null, label?: string, action?: string | null) => {
      const key = platform ? (action ? `${platform}:${action}` : platform) : "__all__";
      setRunningDailyKey(key);
      setErr(null);
      try {
        const rep = await gateway.keepaliveRunDailyNow(platform ?? null, action ?? null);
        accountsChanged();
        gatewayChanged();
        await load();
        const scopeText = label ? `${label} 今日任务完成` : "全渠道今日签到/任务完成";
        toast.ok(
          `${scopeText}：完成 ${rep.done} · 今日已签 ${rep.alreadyDone}${
            rep.skipped > 0 ? ` · 跳过 ${rep.skipped}` : ""
          }${rep.failed > 0 ? ` · 失败 ${rep.failed}` : ""}`,
        );
      } catch (e) {
        setErr(errorText(e));
      } finally {
        setRunningDailyKey(null);
      }
    },
    [load],
  );

  const toggleDailyAction = useCallback(
    (ch: ChannelKeepalivePolicyView, actionId: string, nextEnabled: boolean) => {
      const actions = ch.dailyActions ?? [];
      const disabledDailyActions = actions
        .filter((a) => (a.id === actionId ? !nextEnabled : !a.enabled))
        .map((a) => a.id);
      void patchChannel({ platform: ch.platform, disabledDailyActions });
    },
    [patchChannel],
  );

  function switchRailFilter(next: RailFilter) {
    setRailFilter(next);
    if (next === "abnormal") {
      const first = channels.find((c) => isChannelAbnormal(c));
      if (first) setSelectedPlatform(first.platform);
    } else if (next === "with_accounts" && selectedChannel && selectedChannel.totalAccounts === 0) {
      const first = channels.find((c) => c.totalAccounts > 0);
      if (first) setSelectedPlatform(first.platform);
    }
  }

  function scheduleMarginCommit(platform: string, secs: number, immediate = false) {
    setMarginDraft(secs);
    if (marginTimerRef.current !== null) {
      window.clearTimeout(marginTimerRef.current);
      marginTimerRef.current = null;
    }
    const commit = () => {
      void patchChannel({ platform, refreshMarginSecs: secs }).then(() => {
        setMarginDraft((cur) => (cur === secs ? null : cur));
      });
    };
    if (immediate) {
      commit();
    } else {
      marginTimerRef.current = window.setTimeout(commit, 260);
    }
  }

  function scheduleCadenceCommit(platform: string, secs: number, immediate = false) {
    setCadenceDraft(secs);
    if (cadenceTimerRef.current !== null) {
      window.clearTimeout(cadenceTimerRef.current);
      cadenceTimerRef.current = null;
    }
    const commit = () => {
      void patchChannel({ platform, heartbeatCadenceSecs: secs }).then(() => {
        setCadenceDraft((cur) => (cur === secs ? null : cur));
      });
    };
    if (immediate) {
      commit();
    } else {
      cadenceTimerRef.current = window.setTimeout(commit, 260);
    }
  }

  const isRunningAll = runningPlatform === "__all__";
  const isSweepingAny = runningPlatform !== null || Boolean(status?.sweeping);
  const isRunningDailyAny = runningDailyKey !== null;
  const dailyLedger = status?.dailyLedger ?? [];

  return (
    <Modal
      title="全渠道后台保活守护"
      subtitle={
        channels.length > 0
          ? `按 ${channels.length} 个渠道真实协议与有效期分级守护，支持单渠道个性化窗口、免打扰时段与自动熔断保护。`
          : "按全渠道真实协议与有效期分级守护，支持单渠道个性化窗口、免打扰时段与自动熔断保护。"
      }
      wide
      className="ka-modal-box"
      onClose={onClose}
      footer={
        <div className="ka-foot">
          <span className="ka-foot-meta mono">
            {status ? `上次巡检：${formatTime(status.lastSweepAt)}` : ""}
          </span>
          <div className="ka-foot-acts">
            <button type="button" className="ti-key" onClick={onClose}>
              关闭
            </button>
            <button
              type="button"
              className="ti-key is-ink"
              disabled={isSweepingAny}
              onClick={() => void triggerRunNow(null)}
            >
              {isRunningAll || status?.sweeping ? <Spinner /> : <Icon name="refresh" size={13} />}
              <span>
                {isRunningAll || status?.sweeping ? "正在全渠道巡检…" : "立即全渠道巡检"}
              </span>
            </button>
          </div>
        </div>
      }
    >
      <div className="bdl-modal ka-modal">
        {err ? <Banner tone="bad" title={err} /> : null}

        {loading && !status ? (
          <div className="bdl-loading">
            <Spinner />
            <span>正在读取全渠道保活策略与守护状态…</span>
          </div>
        ) : status ? (
          <>
            {/* ── 顶栏全局守护条 ── */}
            <div className="ka-top-strip">
              <div className="ka-top-main">
                <Switch
                  checked={status.enabled}
                  disabled={saving}
                  label="全局保活守护"
                  onChange={(v) => void patchGlobal({ enabled: v })}
                />
                <div className="ka-top-label">
                  <span className="ka-top-title">全局保活守护</span>
                  <span className={`ka-state-pill ${status.enabled ? "is-ok" : "is-off"}`}>
                    {status.sweeping ? "巡检中…" : status.enabled ? "运行中" : "已暂停"}
                  </span>
                </div>
              </div>

              <div className="ka-top-stats">
                <span className="bdl-stat is-ok">
                  续期 <strong>{status.totalRefreshed}</strong>
                </span>
                <span className="bdl-stat is-repaired">
                  心跳 <strong>{status.totalHeartbeats}</strong>
                </span>
                <span className="bdl-stat is-ok">
                  热同步 <strong>{status.totalResynced}</strong>
                </span>
                <span
                  className={`bdl-stat${
                    (status.todayCheckinsDone ?? 0) > 0 ? " is-ok" : ""
                  }`}
                  title="今日全渠道每日签到、活动领奖与额度同步完成进度"
                >
                  今日签到/任务{" "}
                  <strong>
                    {status.todayCheckinsDone ?? 0}/{status.todayCheckinsTotal ?? 0}
                  </strong>
                </span>
                {status.openCircuitCount > 0 ? (
                  <span className="bdl-stat is-bad">
                    熔断 <strong>{status.openCircuitCount}</strong>
                  </span>
                ) : null}
                <button
                  type="button"
                  className="ka-daily-run-btn"
                  disabled={isRunningDailyAny}
                  title="立即触发全渠道所有已开启的每日签到、活动领奖与额度同步"
                  onClick={() => void triggerRunDaily(null)}
                >
                  {runningDailyKey === "__all__" ? (
                    <Spinner />
                  ) : (
                    <Icon name="check" size={11} />
                  )}
                  <span>
                    {runningDailyKey === "__all__" ? "签到中…" : "立即全渠道签到"}
                  </span>
                </button>
                <button
                  type="button"
                  className={`ka-quiet-chip${status.quietHours.enabled ? " is-on" : ""}`}
                  title="点击前往全局默认设置免打扰时段"
                  onClick={() => setView("global")}
                >
                  <Icon name="clock" size={12} />
                  <span>
                    {status.quietHours.enabled
                      ? `免打扰 ${padHour(status.quietHours.startHour)}–${padHour(status.quietHours.endHour)}`
                      : "免打扰未开"}
                  </span>
                </button>
              </div>
            </div>

            <Segmented<ViewMode>
              value={view}
              label="保活视图切换"
              items={[
                { value: "channels", label: "渠道个性化策略", count: channels.length },
                { value: "global", label: "全局默认与日志", count: status.recentEvents.length },
              ]}
              onChange={setView}
            />

            {view === "channels" ? (
              <div className="ka-split">
                {/* ── 左侧全渠道导航栏 ── */}
                <aside className="ka-rail" aria-label="渠道保活列表">
                  <div className="ka-rail-filters" role="tablist" aria-label="渠道筛选">
                    <button
                      type="button"
                      role="tab"
                      aria-selected={railFilter === "with_accounts"}
                      className={`ka-rail-filter${railFilter === "with_accounts" ? " is-active" : ""}`}
                      onClick={() => switchRailFilter("with_accounts")}
                    >
                      有号 ({withAccountsCount})
                    </button>
                    <button
                      type="button"
                      role="tab"
                      aria-selected={railFilter === "all"}
                      className={`ka-rail-filter${railFilter === "all" ? " is-active" : ""}`}
                      onClick={() => switchRailFilter("all")}
                    >
                      全部 ({channels.length})
                    </button>
                    <button
                      type="button"
                      role="tab"
                      aria-selected={railFilter === "abnormal"}
                      className={`ka-rail-filter${railFilter === "abnormal" ? " is-active" : ""}${
                        abnormalCount > 0 ? " has-alert" : ""
                      }`}
                      onClick={() => switchRailFilter("abnormal")}
                    >
                      异常 ({abnormalCount})
                    </button>
                  </div>

                  <div className="ka-rail-list" role="list">
                    {visibleChannels.length === 0 ? (
                      <div className="ka-rail-empty">
                        {railFilter === "abnormal" ? "当前无异常渠道" : "暂无匹配渠道"}
                      </div>
                    ) : (
                      visibleChannels.map((ch) => {
                        const isActive = selectedChannel?.platform === ch.platform;
                        const dot = channelHealthDot(ch, status.enabled);
                        const acctBadge =
                          ch.totalAccounts > 0
                            ? ch.enabledAccounts === ch.totalAccounts
                              ? String(ch.totalAccounts)
                              : `${ch.enabledAccounts}/${ch.totalAccounts}`
                            : null;
                        return (
                          <div
                            key={ch.platform}
                            role="listitem"
                            className={`ka-rail-item${isActive ? " is-active" : ""}${
                              !ch.enabled ? " is-disabled" : ""
                            }`}
                          >
                            <button
                              type="button"
                              className="ka-rail-btn"
                              aria-current={isActive ? "true" : undefined}
                              onClick={() => setSelectedPlatform(ch.platform)}
                            >
                              <span className={`ka-rail-dot ${dot.cls}`} title={dot.title} />
                              <span className="ka-rail-logo">
                                <ChannelLogo id={ch.platform} size={15} />
                              </span>
                              <span className="ka-rail-name truncate" title={ch.label}>
                                {ch.label}
                              </span>
                              {(ch.dailyActions?.length ?? 0) > 0 ? (
                                <span
                                  className={`ka-rail-daily${
                                    (ch.todayDailyDone ?? 0) > 0 &&
                                    (ch.todayDailyDone ?? 0) >= (ch.todayDailyTotal ?? 0)
                                      ? " is-done"
                                      : ch.dailyCircuitOpen
                                        ? " is-warn"
                                        : ""
                                  }`}
                                  title={`今日签到/任务：${ch.todayDailyDone ?? 0}/${ch.todayDailyTotal ?? 0}${
                                    ch.dailyCircuitOpen ? "（签到通道暂歇）" : ""
                                  }`}
                                >
                                  {(ch.todayDailyDone ?? 0) > 0 &&
                                  (ch.todayDailyDone ?? 0) >= (ch.todayDailyTotal ?? 0)
                                    ? "签 ✓"
                                    : `签 ${ch.todayDailyDone ?? 0}/${ch.todayDailyTotal ?? 0}`}
                                </span>
                              ) : null}
                              {acctBadge ? (
                                <span
                                  className="ka-rail-count"
                                  title={`启用 ${ch.enabledAccounts} / 共 ${ch.totalAccounts} 个账号`}
                                >
                                  {acctBadge}
                                </span>
                              ) : null}
                            </button>
                            <span
                              className="ka-rail-sw"
                              onClick={(e) => e.stopPropagation()}
                            >
                              <Switch
                                checked={ch.enabled}
                                disabled={saving}
                                label={`开关 ${ch.label} 保活`}
                                onChange={(v) =>
                                  void patchChannel({ platform: ch.platform, enabled: v })
                                }
                              />
                            </span>
                          </div>
                        );
                      })
                    )}
                  </div>
                </aside>

                {/* ── 右侧单渠道策略检视器 ── */}
                {selectedChannel ? (
                  <section className="ka-detail" aria-label={`${selectedChannel.label} 保活策略`}>
                    {(() => {
                      const ch = selectedChannel;
                      const strat = strategyMeta(ch.strategy);
                      const cb = ch.circuitBreaker;
                      const isWorkBuddy = ch.platform === "workbuddy";
                      const isRunningThis = runningPlatform === ch.platform;

                      const marginVal = marginDraft ?? ch.refreshMarginSecs ?? null;
                      const minMargin = ch.minMarginSecs ?? 60;
                      const maxMargin = ch.maxMarginSecs ?? 3600;
                      const marginStep = marginStepFor(minMargin, maxMargin);

                      const cadenceVal = cadenceDraft ?? ch.heartbeatCadenceSecs ?? null;
                      const minCadence = ch.minCadenceSecs ?? 600;
                      const maxCadence = ch.maxCadenceSecs ?? 7200;
                      const cadenceStep = cadenceStepFor(minCadence, maxCadence);

                      const quietMode: QuietHoursMode =
                        ch.quietHoursMode === "off" || ch.quietHoursMode === "custom"
                          ? ch.quietHoursMode
                          : "global";
                      const customStart = ch.quietStartHour ?? status.quietHours.startHour;
                      const customEnd = ch.quietEndHour ?? status.quietHours.endHour;

                      const cooldownOptions = COOLDOWN_OPTIONS.some((o) => o.secs === ch.cooldownSecs)
                        ? COOLDOWN_OPTIONS
                        : [
                            ...COOLDOWN_OPTIONS,
                            { secs: ch.cooldownSecs, label: formatCadence(ch.cooldownSecs) },
                          ].sort((a, b) => a.secs - b.secs);

                      const thresholdOptions = FAILURE_THRESHOLD_OPTIONS.includes(ch.failureThreshold)
                        ? FAILURE_THRESHOLD_OPTIONS
                        : [...FAILURE_THRESHOLD_OPTIONS, ch.failureThreshold].sort((a, b) => a - b);

                      return (
                        <>
                          <div className="ka-detail-head">
                            <div className="ka-detail-id">
                              <span className="ka-detail-logo">
                                <ChannelLogo id={ch.platform} size={20} />
                              </span>
                              <div className="ka-detail-titles">
                                <div className="ka-detail-title-row">
                                  <span className="ka-detail-name">{ch.label}</span>
                                  <span className={`ka-strategy-badge ${strat.cls}`}>
                                    {strat.label}
                                  </span>
                                  <span className="ka-detail-accts mono">
                                    启用 {ch.enabledAccounts}/{ch.totalAccounts}
                                  </span>
                                </div>
                                <div className="ka-circuit-line">
                                  {cb.state === "open" ? (
                                    <>
                                      <span className="ka-circuit-pill is-bad">
                                        已熔断 · 连续失败 {cb.consecutiveFailures}/{cb.threshold}
                                      </span>
                                      <button
                                        type="button"
                                        className="ka-inline-btn"
                                        disabled={saving}
                                        onClick={() => void resetCircuit(ch.platform)}
                                      >
                                        重置熔断
                                      </button>
                                    </>
                                  ) : cb.state === "half_open" ? (
                                    <>
                                      <span className="ka-circuit-pill is-warn">
                                        半开探测 · 连续失败 {cb.consecutiveFailures}/{cb.threshold}
                                      </span>
                                      <button
                                        type="button"
                                        className="ka-inline-btn"
                                        disabled={saving}
                                        onClick={() => void resetCircuit(ch.platform)}
                                      >
                                        重置熔断
                                      </button>
                                    </>
                                  ) : (
                                    <span className="ka-circuit-pill is-ok">
                                      正常
                                      {cb.consecutiveFailures > 0
                                        ? ` · 近期失败 ${cb.consecutiveFailures}/${cb.threshold}`
                                        : ""}
                                    </span>
                                  )}
                                  {ch.lastRunAt ? (
                                    <span className="ka-last-run mono">
                                      最近运行 {formatTime(ch.lastRunAt)}
                                    </span>
                                  ) : null}
                                </div>
                              </div>
                            </div>
                            <button
                              type="button"
                              className="ti-key is-sm"
                              disabled={isSweepingAny}
                              onClick={() => void triggerRunNow(ch.platform, ch.label)}
                            >
                              {isRunningThis ? <Spinner /> : <Icon name="refresh" size={12} />}
                              <span>{isRunningThis ? "保活中…" : "立即保活此渠道"}</span>
                            </button>
                          </div>

                          {cb.lastError && cb.state !== "closed" ? (
                            <div className="ka-circuit-err">
                              最近失败原因：{cb.lastError}
                              {cb.openUntil ? `（冷却至 ${formatTime(cb.openUntil)}）` : ""}
                            </div>
                          ) : null}

                          <div className={`ka-hint-banner${isWorkBuddy ? " is-strict" : ""}`}>
                            <Icon name={isWorkBuddy ? "lock" : "info"} size={13} />
                            <span>{ch.recommendedHint}</span>
                          </div>

                          {/* 策略预设 */}
                          <div className="ka-section">
                            <div className="ka-section-head">
                              <span className="bdl-label">策略预设</span>
                              <span className="ka-section-meta">
                                {ch.enabled ? "已纳入后台守护" : "当前已暂停此渠道保活"}
                              </span>
                            </div>
                            <Segmented<KeepalivePreset>
                              value={ch.preset}
                              size="sm"
                              label={`${ch.label} 保活策略预设`}
                              items={CHANNEL_PRESET_ITEMS}
                              onChange={(v) =>
                                void patchChannel({ platform: ch.platform, preset: v })
                              }
                            />
                          </div>

                          {/* 能力驱动：临期提前刷新窗口 */}
                          {marginVal != null ? (
                            <div className="ka-section">
                              <div className="ka-section-head">
                                <span className="bdl-label">
                                  临期提前刷新窗口
                                  {isWorkBuddy ? "（防吊销硬锁 60–180s）" : ""}
                                </span>
                                <span className="ka-val-pill mono">{formatMargin(marginVal)}</span>
                              </div>
                              <div className="ka-slider-row">
                                <button
                                  type="button"
                                  className="ka-step-btn"
                                  disabled={saving || marginVal <= minMargin}
                                  aria-label="减小临期刷新窗口"
                                  onClick={() =>
                                    scheduleMarginCommit(
                                      ch.platform,
                                      Math.max(minMargin, marginVal - marginStep),
                                      true,
                                    )
                                  }
                                >
                                  −
                                </button>
                                <input
                                  type="range"
                                  className="ka-slider"
                                  min={minMargin}
                                  max={maxMargin}
                                  step={marginStep}
                                  value={marginVal}
                                  disabled={saving}
                                  aria-label="临期提前刷新窗口"
                                  onChange={(e) =>
                                    scheduleMarginCommit(ch.platform, Number(e.target.value), false)
                                  }
                                />
                                <button
                                  type="button"
                                  className="ka-step-btn"
                                  disabled={saving || marginVal >= maxMargin}
                                  aria-label="增大临期刷新窗口"
                                  onClick={() =>
                                    scheduleMarginCommit(
                                      ch.platform,
                                      Math.min(maxMargin, marginVal + marginStep),
                                      true,
                                    )
                                  }
                                >
                                  +
                                </button>
                              </div>
                              <div className="ka-slider-bounds mono">
                                <span>最小 {formatMargin(minMargin)}</span>
                                <span>最大 {formatMargin(maxMargin)}</span>
                              </div>
                            </div>
                          ) : null}

                          {/* 能力驱动：心跳 / 探活周期 */}
                          {cadenceVal != null ? (
                            <div className="ka-section">
                              <div className="ka-section-head">
                                <span className="bdl-label">
                                  {ch.strategy === "health_probe" ? "只读探活周期" : "滑动心跳周期"}
                                </span>
                                <span className="ka-val-pill mono">{formatCadence(cadenceVal)}</span>
                              </div>
                              <div className="ka-slider-row">
                                <button
                                  type="button"
                                  className="ka-step-btn"
                                  disabled={saving || cadenceVal <= minCadence}
                                  aria-label="缩短周期"
                                  onClick={() =>
                                    scheduleCadenceCommit(
                                      ch.platform,
                                      Math.max(minCadence, cadenceVal - cadenceStep),
                                      true,
                                    )
                                  }
                                >
                                  −
                                </button>
                                <input
                                  type="range"
                                  className="ka-slider"
                                  min={minCadence}
                                  max={maxCadence}
                                  step={cadenceStep}
                                  value={cadenceVal}
                                  disabled={saving}
                                  aria-label="心跳或探活周期"
                                  onChange={(e) =>
                                    scheduleCadenceCommit(
                                      ch.platform,
                                      Number(e.target.value),
                                      false,
                                    )
                                  }
                                />
                                <button
                                  type="button"
                                  className="ka-step-btn"
                                  disabled={saving || cadenceVal >= maxCadence}
                                  aria-label="拉长周期"
                                  onClick={() =>
                                    scheduleCadenceCommit(
                                      ch.platform,
                                      Math.min(maxCadence, cadenceVal + cadenceStep),
                                      true,
                                    )
                                  }
                                >
                                  +
                                </button>
                              </div>
                              <div className="ka-slider-bounds mono">
                                <span>最快 {formatCadence(minCadence)}</span>
                                <span>最慢 {formatCadence(maxCadence)}</span>
                              </div>
                            </div>
                          ) : null}

                          {/* 能力驱动：本机热同步开关 */}
                          {ch.supportsLocalResync ? (
                            <div className="ka-switch-row">
                              <div className="ka-switch-copy">
                                <span className="ka-switch-title">本机桌面端/CLI 过期自动热同步</span>
                                <span className="ka-switch-desc">
                                  账号会话失效时自动按身份匹配回读本机客户端最新凭证，绝不跨号覆盖。
                                </span>
                              </div>
                              <Switch
                                checked={ch.autoResyncLocal}
                                disabled={saving}
                                label={`${ch.label} 本机过期自动热同步`}
                                onChange={(v) =>
                                  void patchChannel({
                                    platform: ch.platform,
                                    autoResyncLocal: v,
                                  })
                                }
                              />
                            </div>
                          ) : null}

                          {/* 免打扰时段覆盖 */}
                          <div className="ka-section">
                            <div className="ka-section-head">
                              <span className="bdl-label">免打扰时段</span>
                              {quietMode === "global" ? (
                                <span className="ka-section-meta">
                                  {status.quietHours.enabled
                                    ? `当前跟随全局 ${padHour(status.quietHours.startHour)}–${padHour(status.quietHours.endHour)}`
                                    : "当前全局免打扰未开启"}
                                </span>
                              ) : null}
                            </div>
                            <div className="ka-quiet-row">
                              <Segmented<QuietHoursMode>
                                value={quietMode}
                                size="sm"
                                label={`${ch.label} 免打扰模式`}
                                items={QUIET_MODE_ITEMS}
                                onChange={(mode) =>
                                  void patchChannel({
                                    platform: ch.platform,
                                    quietHoursMode: mode,
                                    ...(mode === "custom"
                                      ? {
                                          quietStartHour: customStart,
                                          quietEndHour: customEnd,
                                        }
                                      : {}),
                                  })
                                }
                              />
                              {quietMode === "custom" ? (
                                <div className="ka-hour-pickers">
                                  <select
                                    className="ka-select mono"
                                    aria-label="免打扰开始小时"
                                    disabled={saving}
                                    value={customStart}
                                    onChange={(e) =>
                                      void patchChannel({
                                        platform: ch.platform,
                                        quietHoursMode: "custom",
                                        quietStartHour: Number(e.target.value),
                                        quietEndHour: customEnd,
                                      })
                                    }
                                  >
                                    {HOURS.map((h) => (
                                      <option key={h} value={h}>
                                        {padHour(h)}
                                      </option>
                                    ))}
                                  </select>
                                  <span className="ka-hour-sep">至</span>
                                  <select
                                    className="ka-select mono"
                                    aria-label="免打扰结束小时"
                                    disabled={saving}
                                    value={customEnd}
                                    onChange={(e) =>
                                      void patchChannel({
                                        platform: ch.platform,
                                        quietHoursMode: "custom",
                                        quietStartHour: customStart,
                                        quietEndHour: Number(e.target.value),
                                      })
                                    }
                                  >
                                    {HOURS.map((h) => (
                                      <option key={h} value={h}>
                                        {padHour(h)}
                                      </option>
                                    ))}
                                  </select>
                                </div>
                              ) : null}
                            </div>
                          </div>

                          {/* 熔断保护阈值 + 恢复推荐默认 */}
                          <div className="ka-circuit-row">
                            <div className="ka-circuit-controls">
                              <span>连续失败</span>
                              <select
                                className="ka-select mono"
                                aria-label="熔断连续失败次数"
                                disabled={saving}
                                value={ch.failureThreshold}
                                onChange={(e) =>
                                  void patchChannel({
                                    platform: ch.platform,
                                    failureThreshold: Number(e.target.value),
                                  })
                                }
                              >
                                {thresholdOptions.map((n) => (
                                  <option key={n} value={n}>
                                    {n}
                                  </option>
                                ))}
                              </select>
                              <span>次自动熔断，冷却</span>
                              <select
                                className="ka-select"
                                aria-label="熔断冷却时长"
                                disabled={saving}
                                value={ch.cooldownSecs}
                                onChange={(e) =>
                                  void patchChannel({
                                    platform: ch.platform,
                                    cooldownSecs: Number(e.target.value),
                                  })
                                }
                              >
                                {cooldownOptions.map((o) => (
                                  <option key={o.secs} value={o.secs}>
                                    {o.label}
                                  </option>
                                ))}
                              </select>
                            </div>
                            <button
                              type="button"
                              className="bdl-link"
                              disabled={saving}
                              onClick={() =>
                                void patchChannel(
                                  { platform: ch.platform, resetToDefault: true },
                                  `已恢复 ${ch.label} 推荐默认策略`,
                                )
                              }
                            >
                              恢复该渠道推荐默认
                            </button>
                          </div>

                          {/* 每日签到与活动任务卡片（仅具备日常任务能力的渠道展示） */}
                          {(ch.dailyActions?.length ?? 0) > 0 ? (
                            <div className="ka-daily-card">
                              <div className="ka-daily-card-head">
                                <div className="ka-daily-card-title-wrap">
                                  <span className="ka-daily-card-title">每日签到与活动任务</span>
                                  <span className="ka-val-pill mono">
                                    今日 {ch.todayDailyDone ?? 0}/{ch.todayDailyTotal ?? 0}
                                  </span>
                                  {ch.dailyCircuitOpen ? (
                                    <span
                                      className="ka-circuit-pill is-warn"
                                      title="仅签到通道暂歇，不影响 Token 保活"
                                    >
                                      仅签到通道暂歇，不影响 Token 保活
                                    </span>
                                  ) : null}
                                </div>
                                <div className="ka-daily-card-acts">
                                  <button
                                    type="button"
                                    className="ti-key is-sm"
                                    disabled={isRunningDailyAny}
                                    onClick={() => void triggerRunDaily(ch.platform, ch.label)}
                                  >
                                    {runningDailyKey === ch.platform ? (
                                      <Spinner />
                                    ) : (
                                      <Icon name="check" size={12} />
                                    )}
                                    <span>
                                      {runningDailyKey === ch.platform
                                        ? "执行中…"
                                        : "立即执行今日任务"}
                                    </span>
                                  </button>
                                  <Switch
                                    checked={ch.dailyEnabled ?? true}
                                    disabled={saving}
                                    label={`${ch.label} 每日签到与活动任务开关`}
                                    onChange={(v) =>
                                      void patchChannel({
                                        platform: ch.platform,
                                        dailyEnabled: v,
                                      })
                                    }
                                  />
                                </div>
                              </div>

                              <div
                                className={`ka-daily-actions${
                                  ch.dailyEnabled === false ? " is-dim" : ""
                                }`}
                              >
                                {(ch.dailyActions ?? []).map((act) => {
                                  const actRunKey = `${ch.platform}:${act.id}`;
                                  const actDoneAll =
                                    act.todayTotal > 0 && act.todayDone >= act.todayTotal;
                                  return (
                                    <div key={act.id} className="ka-daily-action-row">
                                      <label className="ka-daily-action-toggle">
                                        <input
                                          type="checkbox"
                                          className="tick"
                                          checked={act.enabled}
                                          disabled={saving}
                                          onChange={(e) =>
                                            toggleDailyAction(ch, act.id, e.target.checked)
                                          }
                                        />
                                        <span className="ka-daily-kind-tag">
                                          {dailyKindLabel(act.kind)}
                                        </span>
                                        <span className="ka-daily-action-copy">
                                          <span className="ka-daily-action-label">{act.label}</span>
                                          {act.hint ? (
                                            <span className="ka-daily-action-hint">{act.hint}</span>
                                          ) : null}
                                        </span>
                                      </label>
                                      <div className="ka-daily-action-meta">
                                        {act.lastSummary ? (
                                          <span
                                            className="ka-daily-action-summary truncate"
                                            title={act.lastSummary}
                                          >
                                            {act.lastSummary}
                                          </span>
                                        ) : null}
                                        <span
                                          className={`ka-daily-progress mono${
                                            actDoneAll ? " is-done" : ""
                                          }`}
                                          title={`今日进度：${act.todayDone}/${act.todayTotal}`}
                                        >
                                          {act.todayDone}/{act.todayTotal}
                                        </span>
                                        <button
                                          type="button"
                                          className="ka-inline-run-btn"
                                          disabled={isRunningDailyAny}
                                          title={`立即执行「${act.label}」`}
                                          aria-label={`立即执行 ${act.label}`}
                                          onClick={() =>
                                            void triggerRunDaily(
                                              ch.platform,
                                              `${ch.label} · ${act.label}`,
                                              act.id,
                                            )
                                          }
                                        >
                                          {runningDailyKey === actRunKey ? (
                                            <Spinner />
                                          ) : (
                                            <Icon name="refresh" size={11} />
                                          )}
                                        </button>
                                      </div>
                                    </div>
                                  );
                                })}
                              </div>
                            </div>
                          ) : null}

                          {/* 单渠道最近 6 条事件 */}
                          <div className="ka-section ka-detail-events">
                            <div className="ka-section-head">
                              <span className="bdl-label">
                                该渠道近期日志（最近 {channelEvents.length} 条）
                              </span>
                              <span className="ka-section-meta mono">
                                续期 {ch.totalRefreshed} · 心跳 {ch.totalHeartbeats} · 热同步{" "}
                                {ch.totalResynced}
                                {ch.totalErrors > 0 ? ` · 异常 ${ch.totalErrors}` : ""}
                              </span>
                            </div>
                            {channelEvents.length === 0 ? (
                              <div className="bdl-audit-more">
                                暂无 {ch.label} 的保活事件记录——账号有效期内无需触发刷新。
                              </div>
                            ) : (
                              <div className="bdl-audit-list ka-events-compact">
                                {channelEvents.map((ev, idx) => {
                                  const badge = eventBadge(ev.action);
                                  return (
                                    <div
                                      key={`${ev.at}-${ev.label}-${idx}`}
                                      className={`bdl-audit-row ${badge.cls}`}
                                    >
                                      <div className="bdl-audit-row-top">
                                        <span className={`bdl-badge ${badge.cls}`}>
                                          {badge.label}
                                        </span>
                                        <span className="bdl-audit-label">{ev.label}</span>
                                        <span className="bdl-audit-meta mono">
                                          {formatTime(ev.at)}
                                        </span>
                                      </div>
                                      <div className="bdl-audit-notes">{ev.detail}</div>
                                    </div>
                                  );
                                })}
                              </div>
                            )}
                          </div>
                        </>
                      );
                    })()}
                  </section>
                ) : null}
              </div>
            ) : (
              /* ── 全局默认与日志视图 ── */
              <div className="ka-global-panel">
                <div className="ka-global-grid">
                  <div className="bdl-field">
                    <span className="bdl-label">全局策略预设</span>
                    <Segmented<GlobalPreset>
                      value={status.preset === "custom" ? "balanced" : status.preset}
                      label="全局策略预设"
                      items={GLOBAL_PRESET_ITEMS}
                      onChange={(preset) =>
                        void patchGlobal({ preset }, "已更新全局保活预设")
                      }
                    />
                  </div>

                  <div className="bdl-field">
                    <span className="bdl-label">临期检查周期</span>
                    <Segmented<string>
                      value={
                        INTERVAL_OPTIONS.some((o) => o.value === String(status.intervalSecs))
                          ? String(status.intervalSecs)
                          : "300"
                      }
                      label="临期检查周期"
                      items={INTERVAL_OPTIONS}
                      onChange={(v) => void patchGlobal({ intervalSecs: Number(v) })}
                    />
                  </div>
                </div>

                <div className="bdl-ka-rows">
                  <div className="bdl-ka-row">
                    <div className="bdl-ka-info">
                      <div className="bdl-ka-title">本机桌面端过期自动热同步（全局默认）</div>
                      <div className="bdl-ka-desc">
                        作为所有支持热同步渠道的默认兜底策略；各渠道仍可在「渠道个性化策略」中单独覆写。
                      </div>
                    </div>
                    <Switch
                      checked={status.autoResyncLocal}
                      disabled={saving}
                      label="本机桌面端过期自动热同步（全局默认）"
                      onChange={(v) => void patchGlobal({ autoResyncLocal: v })}
                    />
                  </div>

                  <div className="bdl-ka-row">
                    <div className="bdl-ka-info">
                      <div className="bdl-ka-title">全局免打扰时段（Quiet Hours）</div>
                      <div className="bdl-ka-desc">
                        在夜间指定小时区间暂停定时保活刷新（手动「立即巡检」不受影响），降低非工作时段请求特征。
                      </div>
                    </div>
                    <div className="ka-global-quiet-ctl">
                      {status.quietHours.enabled ? (
                        <div className="ka-hour-pickers">
                          <select
                            className="ka-select mono"
                            aria-label="全局免打扰开始小时"
                            disabled={saving}
                            value={status.quietHours.startHour}
                            onChange={(e) =>
                              void patchGlobal({
                                quietHours: {
                                  ...status.quietHours,
                                  startHour: Number(e.target.value),
                                },
                              })
                            }
                          >
                            {HOURS.map((h) => (
                              <option key={h} value={h}>
                                {padHour(h)}
                              </option>
                            ))}
                          </select>
                          <span className="ka-hour-sep">至</span>
                          <select
                            className="ka-select mono"
                            aria-label="全局免打扰结束小时"
                            disabled={saving}
                            value={status.quietHours.endHour}
                            onChange={(e) =>
                              void patchGlobal({
                                quietHours: {
                                  ...status.quietHours,
                                  endHour: Number(e.target.value),
                                },
                              })
                            }
                          >
                            {HOURS.map((h) => (
                              <option key={h} value={h}>
                                {padHour(h)}
                              </option>
                            ))}
                          </select>
                        </div>
                      ) : null}
                      <Switch
                        checked={status.quietHours.enabled}
                        disabled={saving}
                        label="全局免打扰时段"
                        onChange={(enabled) =>
                          void patchGlobal({
                            quietHours: { ...status.quietHours, enabled },
                          })
                        }
                      />
                    </div>
                  </div>

                  <div className="bdl-ka-row">
                    <div className="bdl-ka-info">
                      <div className="bdl-ka-title">每日签到与活动自动调度</div>
                      <div className="bdl-ka-desc">
                        按账号哈希在时间窗内自然错峰触发，全程走单号独立代理与固定机器码。
                      </div>
                    </div>
                    <div className="ka-global-quiet-ctl">
                      {status.dailyTasksEnabled !== false ? (
                        <div className="ka-hour-pickers">
                          <select
                            className="ka-select mono"
                            aria-label="每日签到开始小时"
                            disabled={saving}
                            value={status.dailyStartHour ?? 8}
                            onChange={(e) =>
                              void patchDailyGlobal({
                                dailyStartHour: Number(e.target.value),
                              })
                            }
                          >
                            {HOURS.map((h) => (
                              <option key={h} value={h}>
                                {padHour(h)}
                              </option>
                            ))}
                          </select>
                          <span className="ka-hour-sep">至</span>
                          <select
                            className="ka-select mono"
                            aria-label="每日签到结束小时"
                            disabled={saving}
                            value={status.dailyEndHour ?? 22}
                            onChange={(e) =>
                              void patchDailyGlobal({
                                dailyEndHour: Number(e.target.value),
                              })
                            }
                          >
                            {HOURS.map((h) => (
                              <option key={h} value={h}>
                                {padHour(h)}
                              </option>
                            ))}
                          </select>
                        </div>
                      ) : null}
                      <Switch
                        checked={status.dailyTasksEnabled !== false}
                        disabled={saving}
                        label="每日签到与活动自动调度"
                        onChange={(dailyTasksEnabled) =>
                          void patchDailyGlobal(
                            { dailyTasksEnabled },
                            dailyTasksEnabled
                              ? "已开启每日签到与活动自动调度"
                              : "已暂停每日签到自动调度（仍可手动触发）",
                          )
                        }
                      />
                    </div>
                  </div>
                </div>

                <div className="ka-global-reset-row">
                  <span className="ka-reset-hint">
                    需要回到出厂推荐配置时，可一键清除全部渠道的自定义覆写。
                  </span>
                  <div className="ka-reset-acts">
                    {status.openCircuitCount > 0 ? (
                      <button
                        type="button"
                        className="ti-key is-sm"
                        disabled={saving}
                        onClick={() => void resetCircuit(null)}
                      >
                        重置全部熔断 ({status.openCircuitCount})
                      </button>
                    ) : null}
                    <button
                      type="button"
                      className="ti-key is-sm"
                      disabled={saving}
                      onClick={() =>
                        void patchGlobal({ resetChannels: true }, "已重置全部渠道为推荐预设")
                      }
                    >
                      重置全部渠道为推荐预设
                    </button>
                  </div>
                </div>

                {/* 今日任务账本 */}
                <div className="bdl-field">
                  <div className="ka-events-head">
                    <span className="bdl-label">
                      今日任务账本（{dailyLedger.length} 条记录 · 已完成{" "}
                      {status.todayCheckinsDone ?? 0}/{status.todayCheckinsTotal ?? 0}）
                    </span>
                    <button
                      type="button"
                      className="ti-key is-sm"
                      disabled={isRunningDailyAny}
                      onClick={() => void triggerRunDaily(null)}
                    >
                      {runningDailyKey === "__all__" ? (
                        <Spinner />
                      ) : (
                        <Icon name="check" size={12} />
                      )}
                      <span>立即全渠道签到</span>
                    </button>
                  </div>
                  {dailyLedger.length === 0 ? (
                    <div className="bdl-audit-more">
                      暂无今日签到与活动任务记录——可在上方时间窗内等待自动错峰执行，或点击「立即全渠道签到」。
                    </div>
                  ) : (
                    <div className="bdl-audit-list ka-ledger-list">
                      {dailyLedger.map((entry, idx) => {
                        const st = ledgerStatusMeta(entry.status);
                        return (
                          <div
                            key={`${entry.platform}-${entry.accountId}-${entry.actionId}-${idx}`}
                            className={`bdl-audit-row ${st.cls}`}
                          >
                            <div className="bdl-audit-row-top">
                              <span className={`bdl-badge ${st.cls}`}>{st.label}</span>
                              <span className="bdl-chip mono">{entry.platform}</span>
                              <span className="bdl-audit-label">{entry.accountLabel}</span>
                              <span className="ka-ledger-action">{entry.actionLabel}</span>
                              {entry.rewardDelta ? (
                                <span className="ka-ledger-reward mono">{entry.rewardDelta}</span>
                              ) : null}
                              {entry.balanceText ? (
                                <span className="ka-ledger-balance mono">{entry.balanceText}</span>
                              ) : null}
                              <span className="bdl-audit-meta mono">
                                {formatTime(entry.lastAt)}
                              </span>
                            </div>
                            {entry.summary ? (
                              <div className="bdl-audit-notes">{entry.summary}</div>
                            ) : null}
                          </div>
                        );
                      })}
                    </div>
                  )}
                </div>

                <div className="bdl-field">
                  <div className="ka-events-head">
                    <span className="bdl-label">
                      全渠道保活日志（显示 {filteredGlobalEvents.length} /{" "}
                      {status.recentEvents.length} 条）
                    </span>
                    <div className="ka-event-filters">
                      <select
                        className="ka-select"
                        aria-label="按渠道筛选日志"
                        value={logPlatform}
                        onChange={(e) => setLogPlatform(e.target.value)}
                      >
                        <option value="all">全部渠道</option>
                        {channels.map((c) => (
                          <option key={c.platform} value={c.platform}>
                            {c.label}
                          </option>
                        ))}
                      </select>
                      <select
                        className="ka-select"
                        aria-label="按事件类型筛选日志"
                        value={logAction}
                        onChange={(e) => setLogAction(e.target.value)}
                      >
                        <option value="all">全部事件</option>
                        <option value="refreshed">静默续期</option>
                        <option value="heartbeat">心跳保活</option>
                        <option value="resynced">热同步</option>
                        <option value="checkin">每日签到</option>
                        <option value="reward">活动领奖</option>
                        <option value="quota">额度同步</option>
                        <option value="circuit">熔断</option>
                        <option value="error">需关注</option>
                      </select>
                    </div>
                  </div>
                  {filteredGlobalEvents.length === 0 ? (
                    <div className="bdl-audit-more">
                      {status.recentEvents.length === 0
                        ? "暂无刷新或心跳记录——所有账号处于健康有效期内，或可点击右下角「立即全渠道巡检」测试。"
                        : "当前筛选条件下无匹配日志。"}
                    </div>
                  ) : (
                    <div className="bdl-audit-list ka-events-full">
                      {filteredGlobalEvents.map((ev, idx) => {
                        const badge = eventBadge(ev.action);
                        return (
                          <div
                            key={`${ev.at}-${ev.platform}-${ev.label}-${idx}`}
                            className={`bdl-audit-row ${badge.cls}`}
                          >
                            <div className="bdl-audit-row-top">
                              <span className={`bdl-badge ${badge.cls}`}>{badge.label}</span>
                              <span className="bdl-chip mono">{ev.platform}</span>
                              <span className="bdl-audit-label">{ev.label}</span>
                              <span className="bdl-audit-meta mono">{formatTime(ev.at)}</span>
                            </div>
                            <div className="bdl-audit-notes">{ev.detail}</div>
                          </div>
                        );
                      })}
                    </div>
                  )}
                </div>
              </div>
            )}
          </>
        ) : null}
      </div>
    </Modal>
  );
}
