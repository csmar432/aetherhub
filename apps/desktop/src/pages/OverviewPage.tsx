/**
 * 概览：打开应用第一眼看到的那一页。
 *
 * 从上到下三块：一条状态带（网关 / 通道 / 账号 / 模型）、用量（tokens、请求、命中率与走势）、
 * 最近的请求。只摆真实的数：每一格点了就去管它的那一页，算不出来的写「—」，不编一个凑数。
 */
import { useCallback, useEffect, useMemo, useState, type ReactNode } from "react";
import { accounts, meshGetStatus } from "../ipc/api";
import type { Account, ChannelSnapshot, MeshStatus, UsageSummary } from "../ipc/types";
import { setGatewayRunning } from "../relay/gatewayBus";
import { useRelay } from "../relay/useRelay";
import { localChannels, usableCandidate } from "../gateway/channels";
import { routeForChannel } from "../registry/channels";
import { go, type Route } from "../shell/nav";
import { summarize } from "../ui/accounts";
import { Banner, Icon, Switch } from "../ui/primitives";
import { T } from "../ui/terms";
import { toast } from "../ui/toast";
import { UsagePanel, type UsageRange } from "./overview/UsagePanel";
import { RequestStreamTable } from "./overview/RequestStreamTable";
import { GatewayInspectorModal } from "../shell/GatewayPod";
import { usePlatformCounts } from "./accounts/platformCounts";
import "./overview/overview.css";

interface Snapshot {
  accounts: Account[] | null;
  mesh: MeshStatus | null;
}

let cachedOverviewSnap: Snapshot | null = null;
let cachedOverviewUsage: UsageSummary | null = null;

function routeForHealthChannel(ch: ChannelSnapshot): Route {
  return routeForChannel(String(ch.platform ?? ""), String(ch.id ?? ""));
}

export function OverviewPage({ onGo, cursorMissing }: { onGo: (r: Route) => void; cursorMissing: boolean }) {
  const [snap, setSnap] = useState<Snapshot | null>(() => cachedOverviewSnap);
  const [busy, setBusy] = useState(false);
  const [gatewayModalOpen, setGatewayModalOpen] = useState(false);
  const [range, setRange] = useState<UsageRange>(7);
  const [tick, setTick] = useState(0);
  const [usageData, setUsageData] = useState<UsageSummary | null>(() => cachedOverviewUsage);
  const relay = useRelay({ catalogs: true, pollMs: 8000 });
  const platformCounts = usePlatformCounts();

  const onUsageLoaded = useCallback((usage: UsageSummary) => {
    cachedOverviewUsage = usage;
    setUsageData(usage);
  }, []);

  useEffect(() => {
    let active = true;
    void Promise.allSettled([accounts.list(), meshGetStatus()]).then(([list, mesh]) => {
      if (!active) return;
      const next = {
        accounts: list.status === "fulfilled" ? list.value : cachedOverviewSnap?.accounts ?? null,
        mesh: mesh.status === "fulfilled" ? mesh.value : cachedOverviewSnap?.mesh ?? null,
      };
      cachedOverviewSnap = next;
      setSnap(next);
    });
    return () => { active = false; };
  }, []);

  const live = useMemo(() => (snap?.accounts ?? []).filter((a) => !a.archivedAt), [snap?.accounts]);
  const summary = useMemo(() => summarize(live), [live]);
  const needsLogin = live.filter((a) => a.status === "needs_login").length;
  const usable = (summary.by.long_lived ?? 0) + (summary.by.ide_session ?? 0) + (summary.by.web_session ?? 0);
  const { totalAccounts, activePlatformCount, otherAccountsCount } = useMemo(() => {
    let total = 0;
    let activePlatforms = 0;
    let others = 0;
    for (const [k, v] of Object.entries(platformCounts)) {
      if (typeof v === "number" && v > 0) {
        total += v;
        activePlatforms += 1;
        if (k !== "cursor") others += v;
      }
    }
    if (snap?.accounts && platformCounts.cursor == null) {
      total += summary.total;
      if (summary.total > 0) activePlatforms += 1;
    }
    return { totalAccounts: total, activePlatformCount: activePlatforms, otherAccountsCount: others };
  }, [platformCounts, snap?.accounts, summary.total]);
  const hasAnyCount = snap?.accounts != null || Object.keys(platformCounts).length > 0;

  // 走 gatewayBus：开关完广播一声，侧栏底座和别的页立刻同步，本页的 useRelay 也跟着重读。
  // 失败说出来（端口被占、权限不够），不吞 —— 以前开关拨回去了却一声不吭，用户只当没点上。
  async function toggleGateway(next: boolean) {
    setBusy(true);
    try {
      await setGatewayRunning(next);
    } catch (e) {
      toast.error(next ? "开启网关失败" : "停止网关失败", { detail: e, action: { label: "重试", onClick: () => void toggleGateway(next) } });
    } finally {
      setBusy(false);
      setTick((n) => n + 1);
    }
  }

  const g = relay.gateway;
  const running = Boolean(g?.running);
  // 用量那张卡空着时的四步引导看这两样；本页已经读着，不让它另读一遍。
  const setupFacts = useMemo(
    () => ({ gateway: g, cursorAccounts: live.length, totalAccounts }),
    [g, live.length, totalAccounts],
  );

  // 目录：按类型数。
  const catalog = useMemo(() => {
    const acc = { total: 0, chat: 0, image: 0, video: 0 };
    for (const m of relay.local ?? []) {
      acc.total += 1;
      if (m.modality === "image") acc.image += 1;
      else if (m.modality === "video") acc.video += 1;
      else acc.chat += 1;
    }
    return acc;
  }, [relay.local]);

  // 通道：本地就绪的（Cursor 号池须有可用候选才计入）+ 接进来的 Mesh 设备。
  const localReady =
    (g?.channels ?? []).filter((c) => c.ready).length +
    (!g?.cursorInferenceUnavailableReason && (g?.lane?.candidates ?? []).some((c) => c.state && usableCandidate(c)) ? 1 : 0);
  const remote = snap?.mesh?.peers?.length ?? 0;

  // 请求记录里的通道写名字（「Cursor」「ChatGPT」），不写账本里的 id。
  const channelNames = useMemo(() => new Map(localChannels(g).map((c) => [String(c.id), c.label])), [g]);
  const channelLabel = useCallback((id: string) => channelNames.get(id) ?? id, [channelNames]);

  const channels = useMemo(() => g?.channels ?? [], [g?.channels]);
  const readyChannelCount = useMemo(() => channels.filter((c) => c.ready).length, [channels]);

  const modelsSub =
    relay.local == null
      ? "读取中…"
      : [catalog.chat ? `对话 ${catalog.chat}` : "", catalog.image ? `图片 ${catalog.image}` : "", catalog.video ? `视频 ${catalog.video}` : ""].filter(Boolean).join(" · ") || "网关还没给目录";

  return (
    <div className="ovw">
      {cursorMissing ? (
        <Banner
          tone="bad"
          title="没找到本机的 Cursor"
          action={
            <button type="button" className="ti-key is-sm" onClick={() => onGo(go("settings", { tab: "advanced" }))}>
              设置路径
            </button>
          }
        />
      ) : null}

      {/* 状态带：一张卡四格，格与格之间一道发丝线。 */}
      <section className="ovw-strip" aria-label="状态">
        <div className="ovw-cell is-gw">
          <div className="ovw-cell-k">
            本地网关
            {g ? (
              <Switch checked={running} disabled={busy} label={running ? T.gatewayStop : T.gatewayStart} onChange={(next) => void toggleGateway(next)} />
            ) : null}
          </div>
          <div className="ovw-cell-v">
            <span className={`ovw-dot${running ? " is-on" : ""}`} aria-hidden />
            {g ? (running ? T.gatewayRunning : T.gatewayStopped) : "—"}
          </div>
          <div className="ovw-cell-sub">
            {/* 地址用等宽字；停着时只写端口，「端口」两个字仍是正文字，不让等宽的空格撑出一道缝。 */}
            {!g ? (
              <span>读取中…</span>
            ) : running ? (
              <span className="mono truncate">{g.running?.addr ?? "127.0.0.1"}</span>
            ) : (
              <span className="truncate">
                端口 <span className="num">{g.settings?.port ?? 8787}</span>
              </span>
            )}
            <button type="button" className="ti-key is-sm is-icon is-quiet ovw-cell-gear" onClick={() => setGatewayModalOpen(true)} disabled={!g} aria-label="网关设置" data-tip="网关设置">
              <Icon name="settings" size={13} />
            </button>
          </div>
        </div>

        {/* 只数此刻能接请求的：通道页的「全部」还包括没号可用的，两处的数不是一回事，标签得说清。 */}
        <CellLink
          label="可用通道"
          value={g ? String(localReady + remote) : "—"}
          sub={g ? `本地 ${localReady} · 远端 ${remote}` : "读取中…"}
          onClick={() => onGo(go("connect", { connectTab: "pool" }))}
        />

        <CellLink
          label="全平台账号"
          value={hasAnyCount ? String(totalAccounts) : "—"}
          sub={
            !hasAnyCount ? (
              "读取中…"
            ) : totalAccounts === 0 ? (
              "还没有账号"
            ) : (
              <>
                {activePlatformCount > 0 ? `${activePlatformCount} 个平台` : null}
                {summary.total > 0 ? `${activePlatformCount > 0 ? " · " : ""}Cursor ${usable} 可用` : null}
                {otherAccountsCount > 0 && summary.total === 0 ? ` · ${otherAccountsCount} 个号源` : null}
                {needsLogin > 0 ? <span className="is-warn"> · {needsLogin} 待登录</span> : null}
              </>
            )
          }
          onClick={() => onGo(go("accounts"))}
        />

        <CellLink label="模型" value={relay.local == null ? "—" : String(catalog.total)} sub={modelsSub} onClick={() => onGo(go("models"))} />
      </section>

      {channels.length > 0 ? (
        <section className="ovw-channels-strip" aria-label="实时通道健康">
          <div className="ovw-channels-head">
            <span className="ovw-channels-title">实时通道健康</span>
            <span className="ovw-channels-fraction num">
              {readyChannelCount} / {channels.length} 就绪
            </span>
          </div>
          <div className="ovw-channels-pills">
            {channels.map((ch) => {
              const candidates = ch.lane?.candidates ?? [];
              const missingCount = ch.lane?.missing?.length ?? 0;
              const totalCount = candidates.length + missingCount || ch.members?.length || 0;
              const cooledCount = candidates.filter((c) => c.state?.kind === "cooled").length;
              const readyCount = candidates.filter(
                (c) => c.state?.kind === "ready" || c.state?.kind === "current",
              ).length;
              const tone = !ch.ready ? "is-bad" : cooledCount > 0 ? "is-warn" : "is-ok";
              const countText =
                cooledCount > 0 && readyCount === 0 ? "冷却中" : `${readyCount}/${totalCount}`;
              const tip = `${ch.label}（${ch.id}/）· ${ch.ready ? "就绪" : "不可用"} · 可用 ${readyCount}/${totalCount}${cooledCount > 0 ? ` · ${cooledCount} 冷却中` : ""}`;
              return (
                <button
                  key={ch.id}
                  type="button"
                  className={`ovw-ch-pill ${tone}`}
                  title={tip}
                  onClick={() => onGo(routeForHealthChannel(ch))}
                >
                  <i className={`ovw-ch-dot ${tone}`} aria-hidden />
                  <span className="ovw-ch-name truncate">{ch.label}</span>
                  <span className="ovw-ch-count mono">{countText}</span>
                </button>
              );
            })}
          </div>
        </section>
      ) : null}

      <UsagePanel
        range={range}
        onRange={setRange}
        gatewayRunning={running}
        reloadKey={tick}
        setup={setupFacts}
        startingGateway={busy}
        onStartGateway={() => void toggleGateway(true)}
        onGo={onGo}
        onDataLoaded={onUsageLoaded}
      />

      <RequestStreamTable
        requests={usageData?.recent ?? []}
        channelLabel={channelLabel}
        gatewayBaseUrl={
          g?.running?.baseUrl ??
          (g?.settings?.publicUrl?.trim() || `http://127.0.0.1:${g?.settings?.port ?? 8787}`)
        }
      />

      {gatewayModalOpen ? (
        <GatewayInspectorModal
          status={relay.gateway}
          usage={usageData}
          onClose={() => setGatewayModalOpen(false)}
          onReload={async () => {
            await relay.reload();
            setTick((n) => n + 1);
          }}
          onGo={onGo}
        />
      ) : null}
    </div>
  );
}

/** 状态带里能点进去的一格：标签 + 一个大数 + 一行注。右上角一枚小箭头，指上去才亮。 */
function CellLink({ label, value, sub, onClick }: { label: string; value: string; sub: ReactNode; onClick: () => void }) {
  return (
    <button type="button" className="ovw-cell is-link" onClick={onClick}>
      <span className="ovw-cell-k">
        {label}
        <Icon name="chevron" size={12} className="ovw-cell-go" />
      </span>
      <span className="ovw-cell-v num">{value}</span>
      <span className="ovw-cell-sub truncate">{sub}</span>
    </button>
  );
}
