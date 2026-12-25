/**
 * 我的账号（ARCHITECTURE §5.1）。
 *
 * 顶部按**平台**分页签：Cursor、ChatGPT、Kiro、ZCode、Qoder、Claude、Antigravity，外加供应商（API Key）。号形状不同（Cursor 的能切进 IDE、
 * 进三种池；其余只喂本机网关），混在一列里两边都看不懂，所以各占一页签。
 * 地址是 `#accounts` / `#accounts/chatgpt` / `#accounts/kiro`。
 *
 * Cursor 那一页签：一列账号卡负责「扫」，右侧抽屉负责「看」。几十个号的时候，用户进来通常带着一个
 * 具体问题 ——「哪个还能用」「哪个快重置了」「哪些掉了登录」—— 所以工具栏（`AccountsToolbar`）左边是
 * 一排按**可用性**分档的胶囊（每一枚既是计数也是筛子），右边是常驻的搜索和「筛选与排序」浮层
 * （档位 / 所在池 / 分组 / 排序 / 视图）。数字不单独摆一排：它们长在各自的筛子上，数的都是
 * 「点下去会剩几个」（见 `applyFacets`）。筛选 / 排序的组合会记住，也能起名存成视图
 * （`accounts/views.ts`），常问的问题一键就回到那一组筛子。
 *
 * 归档：多选几个号「归档」，它们就从默认列表消失、不进网关候选；切到「已归档」还能看、
 * 能取回、也能刷用量。凭证一个字节不动。
 *
 * 动作的结果一律是 toast（归档 / 取回、放进网关号池都带 5 秒「撤销」）；页面上的横幅只留两种：
 * 列表读不出来、刚导出的文件里是明文凭证。
 */
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { AccountCard } from "../accounts/AccountCard";
import { AccountInspector } from "../accounts/AccountInspector";
import { createCursorAccountView } from "../accounts/model";
import { PoolChips } from "../accounts/PoolChips";
import {
  matchesPoolFilter,
  POOL_FILTER_LABEL,
  POOL_FILTER_ORDER,
  usePools,
  type PoolFilter,
} from "../accounts/pools";
import {
  accounts,
  backup,
  gateway,
  onAccountProvisioned,
  onAccountRefreshed,
  onOauthState,
  switcher,
} from "../ipc/api";
import type {
  Account,
  ExportOutcome,
  KeepaliveStatus,
  ProvisionPlan,
  ProvisionReport,
} from "../ipc/types";
import { go, type AccountPlatform, type CursorSubTab, type ProviderCategory, type Route } from "../shell/nav";
import { ProviderAccounts } from "./accounts/ProviderAccounts";
import { GrokBotSwitchPage } from "./accounts/GrokBotSwitchPage";
import { CursorPanelPage } from "./CursorPanelPage";
import { SwitcherPage } from "./SwitcherPage";
import {
  isDefaultView,
  loadSavedViews,
  loadSpec,
  matchView,
  persistSavedViews,
  saveSpec,
  upsertView,
  type SavedView,
  type ViewSpec,
} from "../accounts/views";

import { COPY_EXTRAS, COPY_FORMATS, copyInfoMap, loadCopyChoice, saveCopyChoice, type CopyChoice } from "../accounts/copy";
import { loadProvisionPlan, saveProvisionPlan } from "../accounts/provision";
import { looksLikeLookupPaste, matchLookup } from "../accounts/lookup";
import {
  accountPlanGroup,
  applyFacets,
  AVAIL_LABEL,
  AVAIL_ORDER,
  canQueryUsage,
  canServeTraffic,
  isPaidPlan,
  matchesQuery,
  PLAN_FILTER_LABEL,
  PLAN_FILTER_ORDER,
  QUOTA_LABEL,
  QUOTA_ORDER,
  SORT_LABEL,
  sortAccounts,
  summarize,
  type AccountFacets,
  type AccountSort,
  type AvailFilter,
  type PlanFilter,
  type QuotaFilter,
} from "../ui/accounts";
import { Banner, Empty, ErrorNote, Icon, Spinner } from "../ui/primitives";
import { Select } from "../ui/Select";
import { toast } from "../ui/toast";
import { gatewayChanged, onGatewayChanged } from "../relay/gatewayBus";
import { ChannelLogo } from "../relay/ChannelPicker";
import { AccountsToolbar, FilterRow, type MenuItem, type StatusPillItem } from "./accounts/AccountsToolbar";
import { SkeletonCards } from "./accounts/ChatGptProviderParts";
import { CursorSaveViewModal } from "./accounts/CursorSaveViewModal";
import { AddAccountModal } from "./accounts/AddAccountModal";
import { AuthorizeModal } from "./accounts/AuthorizeModal";
import { CopySelectedModal } from "./accounts/CopySelectedModal";
import { BundleModal } from "./accounts/BundleModal";
import { KeepaliveModal } from "./accounts/KeepaliveModal";
import { ProxyNodesModal } from "./accounts/ProxyNodesModal";
import { LookupModal } from "./accounts/LookupModal";
import { ProvisionModal } from "./accounts/ProvisionModal";
import { ChatGptAccounts } from "./accounts/ChatGptAccounts";
import { ClaudeAccounts, KiroAccounts, QoderAccounts, ZcodeAccounts } from "./accounts/DeviceAccounts";
import { AntigravityAccounts } from "./accounts/AntigravityAccounts";
import { accountsChanged, useAccountCounts } from "./accounts/platformCounts";
import { AccountRiskBadges, useAccountRiskMap } from "./accounts/RiskPreselectRow";
import {
  ALL_BRANDS,
  BRAND_GROUPS,
  type BrandTabMeta,
  type ChannelGroupId as BrandGroupId,
} from "../registry/channels";
import { Segmented } from "../ui/Segmented";
import { shownEmail, useEmailMask } from "../ui/privacy";
import "./accounts/accounts.css";
import "./accounts/acct-cursor.css";

const SORTS: AccountSort[] = ["added", "reset", "botReset", "checked"];
const RAIL_STORAGE_KEY = "aetherhub:acct-rail-collapsed";

function loadRailCollapsed(): boolean {
  try {
    return window.localStorage.getItem(RAIL_STORAGE_KEY) === "1";
  } catch {
    return false;
  }
}

interface IsolationShieldState {
  strictOn: boolean;
  unboundCount: number;
  hasBindings: boolean;
}

export function AccountsPage({ route, onGo }: { route: Route; onGo: (r: Route) => void }) {
  const platform: AccountPlatform = route.platform ?? "cursor";
  const providerCategory: ProviderCategory | undefined = platform === "provider" ? (route.category ?? "presets") : undefined;
  const activeBrand: BrandTabMeta["id"] =
    platform === "provider" ? `brand:${providerCategory ?? "presets"}` : platform;
  const activePlatformId =
    providerCategory && providerCategory !== "presets" ? providerCategory : platform;
  const cursorSub: CursorSubTab =
    platform === "cursor"
      ? route.section === "switcher"
        ? "switcher"
        : route.section === "panel"
          ? "panel"
          : (route.accountTab ?? "library")
      : "library";
  const { counts, providerCats } = useAccountCounts();
  const [masked, setMasked] = useEmailMask();
  const [railCollapsed, setRailCollapsed] = useState<boolean>(loadRailCollapsed);
  const [brandQuery, setBrandQuery] = useState("");
  const [groupOpen, setGroupOpen] = useState<Record<BrandGroupId, boolean>>({
    subscriptions: true,
    pools: true,
    api: true,
  });
  const [keepaliveOpen, setKeepaliveOpen] = useState(false);
  const [bundleOpen, setBundleOpen] = useState(false);
  const [proxyNodesOpen, setProxyNodesOpen] = useState(false);
  const [bundleSeq, setBundleSeq] = useState(0);
  const [kaStatus, setKaStatus] = useState<KeepaliveStatus | null>(null);
  const [shield, setShield] = useState<IsolationShieldState>({
    strictOn: false,
    unboundCount: 0,
    hasBindings: false,
  });

  const refreshShield = useCallback(async () => {
    try {
      const [policy, pools, bindings] = await Promise.all([
        gateway.getRoutingPolicy().catch(() => null),
        gateway.poolOverview().catch(() => []),
        gateway.accountProxyBindingsList().catch(() => []),
      ]);
      const strictOn = Boolean(policy?.strictProxyIsolation);
      const bindingSet = new Set(
        bindings.map((b) => `${b.platform.toLowerCase()}:${b.accountId}`),
      );
      let unboundCount = 0;
      for (const pool of pools) {
        const plat = pool.platform.toLowerCase();
        for (const acct of pool.accounts) {
          if (!acct.enabled) continue;
          const hasProxy =
            Boolean(acct.boundProxyNodeId) ||
            bindingSet.has(`${plat}:${acct.id}`) ||
            bindingSet.has(`provider:${acct.id}`);
          if (!hasProxy) unboundCount += 1;
        }
      }
      setShield({
        strictOn,
        unboundCount,
        hasBindings: bindings.length > 0,
      });
    } catch {
      // 保持上一次状态，避免顶栏闪烁
    }
  }, []);

  useEffect(() => {
    void refreshShield();
  }, [refreshShield, bundleSeq]);

  useEffect(() => {
    let alive = true;
    const poll = () => {
      void gateway
        .keepaliveStatus()
        .then((st) => {
          if (alive) setKaStatus(st);
        })
        .catch(() => {});
    };
    poll();
    const timer = window.setInterval(poll, 30_000);
    return () => {
      alive = false;
      window.clearInterval(timer);
    };
  }, [bundleSeq]);

  useEffect(() => {
    const offGateway = onGatewayChanged(() => void refreshShield());
    const onAccounts = () => void refreshShield();
    window.addEventListener("aetherhub:accounts-changed", onAccounts);
    return () => {
      offGateway();
      window.removeEventListener("aetherhub:accounts-changed", onAccounts);
    };
  }, [refreshShield]);

  const openCircuitPlatforms = useMemo(() => {
    const set = new Set<string>();
    for (const ch of kaStatus?.channels ?? []) {
      if (ch.circuitBreaker?.state === "open") {
        set.add(ch.platform.toLowerCase());
      }
    }
    return set;
  }, [kaStatus]);

  const countOfBrand = (b: BrandTabMeta): number => {
    if (b.category) return providerCats[b.category] ?? 0;
    return counts[b.platform] ?? 0;
  };

  const activeBrandMeta = useMemo(
    () => ALL_BRANDS.find((b) => b.id === activeBrand) ?? ALL_BRANDS[0]!,
    [activeBrand],
  );
  const activeBrandCount = countOfBrand(activeBrandMeta);

  const filteredGroups = useMemo(() => {
    const q = brandQuery.trim().toLowerCase();
    if (!q) return BRAND_GROUPS;
    return BRAND_GROUPS.map((g) => ({
      ...g,
      items: g.items.filter(
        (b) =>
          b.label.toLowerCase().includes(q) ||
          b.id.toLowerCase().includes(q) ||
          (b.keywords?.toLowerCase().includes(q) ?? false),
      ),
    })).filter((g) => g.items.length > 0);
  }, [brandQuery]);

  function toggleRail() {
    setRailCollapsed((prev) => {
      const next = !prev;
      try {
        window.localStorage.setItem(RAIL_STORAGE_KEY, next ? "1" : "0");
      } catch {
        // ignore storage errors
      }
      return next;
    });
  }

  function toggleGroup(id: BrandGroupId) {
    setGroupOpen((prev) => ({ ...prev, [id]: !prev[id] }));
  }

  function goBrand(b: BrandTabMeta) {
    if (b.platform === "cursor") {
      onGo(go("accounts"));
    } else if (b.platform === "provider") {
      onGo(go("accounts", { platform: "provider", category: b.category }));
    } else {
      onGo(go("accounts", { platform: b.platform }));
    }
  }

  return (
    <div className="acct-page">
      <div className="acct-shell">
        {!railCollapsed ? (
          <aside className="acct-brand-rail" aria-label="账号品牌导航">
            <div className="acct-rail-search">
              <Icon name="search" size={12} className="acct-rail-search-ico" />
              <input
                type="text"
                className="acct-rail-search-input"
                value={brandQuery}
                onChange={(e) => setBrandQuery(e.target.value)}
                placeholder="搜索品牌…"
                aria-label="搜索品牌"
                spellCheck={false}
              />
              {brandQuery ? (
                <button
                  type="button"
                  className="acct-rail-search-clear"
                  aria-label="清空品牌搜索"
                  onClick={() => setBrandQuery("")}
                >
                  <Icon name="close" size={11} />
                </button>
              ) : null}
            </div>
            <div className="acct-rail-groups">
              {filteredGroups.length === 0 ? (
                <div className="acct-rail-empty">无匹配品牌</div>
              ) : (
                filteredGroups.map((group) => {
                  const isOpen = brandQuery.trim() !== "" || groupOpen[group.id];
                  const groupTotal = group.items.reduce((sum, b) => sum + countOfBrand(b), 0);
                  return (
                    <div key={group.id} className="acct-rail-group">
                      <button
                        type="button"
                        className="acct-rail-group-hd"
                        aria-expanded={isOpen}
                        onClick={() => toggleGroup(group.id)}
                      >
                        <Icon
                          name="chevron"
                          size={10}
                          className={`acct-rail-chev${isOpen ? " is-open" : ""}`}
                        />
                        <span className="acct-rail-group-title">{group.label}</span>
                        {groupTotal > 0 ? (
                          <span className="acct-rail-group-n">{groupTotal}</span>
                        ) : null}
                      </button>
                      {isOpen ? (
                        <div className="acct-rail-list" role="tablist" aria-label={group.label}>
                          {group.items.map((b) => {
                            const n = countOfBrand(b);
                            const isActive = b.id === activeBrand;
                            const kaKey = (
                              b.category && b.category !== "presets" ? b.category : b.platform
                            ).toLowerCase();
                            const circuitOpen = openCircuitPlatforms.has(kaKey);
                            return (
                              <button
                                key={b.id}
                                type="button"
                                role="tab"
                                aria-selected={isActive}
                                className={`acct-rail-item${isActive ? " is-active" : ""}`}
                                onClick={() => goBrand(b)}
                              >
                                <span className="acct-rail-logo">
                                  <ChannelLogo id={b.logoId} size={15} />
                                </span>
                                <span className="acct-rail-label truncate" title={b.label}>
                                  {b.label}
                                </span>
                                {circuitOpen || n > 0 ? (
                                  <span className="acct-rail-meta">
                                    {circuitOpen ? (
                                      <span
                                        className="acct-rail-circuit-dot"
                                        title="保活已熔断"
                                        aria-label="保活已熔断"
                                      />
                                    ) : (
                                      <span className="acct-rail-dot" aria-hidden />
                                    )}
                                    {n > 0 ? <span className="acct-rail-count">{n}</span> : null}
                                  </span>
                                ) : null}
                              </button>
                            );
                          })}
                        </div>
                      ) : null}
                    </div>
                  );
                })
              )}
            </div>
          </aside>
        ) : null}

        <div className="acct-main-pane">
          <div className="page-head acct-head">
            <div className="acct-head-brand">
              <button
                type="button"
                className="ti-key is-icon is-quiet acct-rail-toggle"
                aria-expanded={!railCollapsed}
                aria-label={railCollapsed ? "展开品牌导航栏" : "收起品牌导航栏"}
                data-tip={railCollapsed ? "展开品牌栏" : "收起品牌栏"}
                onClick={toggleRail}
              >
                <Icon name="list" size={14} />
              </button>
              <span className="acct-active-logo">
                <ChannelLogo id={activeBrandMeta.logoId} size={18} />
              </span>
              <span className="acct-active-title truncate">{activeBrandMeta.label}</span>
              {activeBrandCount > 0 ? (
                <span className="acct-active-count">{activeBrandCount}</span>
              ) : null}
            </div>
            <div className="acct-head-actions">
              <button
                type="button"
                className={`ti-key acct-bundle-btn acct-shield-pill${
                  (kaStatus?.openCircuitCount ?? 0) > 0
                    ? " is-bad"
                    : kaStatus?.enabled
                      ? " is-ok"
                      : " is-quiet"
                }`}
                title="全渠道个性化后台保活守护与每日签到：临期静默续期、滑动心跳、自动签到领奖、免打扰时段与自动熔断保护"
                onClick={() => setKeepaliveOpen(true)}
              >
                {kaStatus?.sweeping ? (
                  <Spinner />
                ) : (
                  <Icon
                    name={(kaStatus?.openCircuitCount ?? 0) > 0 ? "alert" : "shield"}
                    size={13}
                  />
                )}
                <span>
                  {kaStatus?.sweeping
                    ? "保活巡检中…"
                    : (kaStatus?.openCircuitCount ?? 0) > 0
                      ? `保活 · ${kaStatus!.openCircuitCount} 熔断`
                      : kaStatus?.enabled
                        ? (kaStatus.todayCheckinsDone ?? 0) > 0
                          ? `保活守护 · 已签 ${kaStatus.todayCheckinsDone}`
                          : "保活守护中"
                        : "保活已暂停"}
                </span>
              </button>
              <button
                type="button"
                className={`ti-key acct-bundle-btn acct-shield-pill${
                  shield.strictOn
                    ? shield.unboundCount > 0
                      ? " is-warn"
                      : " is-ok"
                    : " is-quiet"
                }`}
                title="管理代理节点池、强隔离策略、账号固定出口线路与出口 IP 风控体检"
                onClick={() => setProxyNodesOpen(true)}
              >
                <Icon name={shield.strictOn ? "shield" : "gateway"} size={13} />
                <span>
                  {shield.strictOn
                    ? shield.unboundCount > 0
                      ? `强隔离 · ${shield.unboundCount} 号未绑线路`
                      : "强隔离已保护"
                    : "线路与体检"}
                </span>
                {!shield.strictOn && shield.hasBindings ? (
                  <span className="acct-shield-dot" aria-hidden />
                ) : null}
              </button>
              <button
                type="button"
                className="ti-key is-quiet acct-bundle-btn"
                title="本机收割雷达、离线防封号 JSON 导入与跨平台导出"
                onClick={() => setBundleOpen(true)}
              >
                <Icon name="export" size={13} />
                <span>导入 / 导出</span>
              </button>
              <button
                type="button"
                className="ti-key is-icon acct-mask tip-end"
                aria-pressed={masked}
                data-tip={masked ? "显示邮箱" : "隐藏邮箱"}
                aria-label={masked ? "显示邮箱" : "隐藏邮箱"}
                onClick={() => setMasked(!masked)}
              >
                <Icon name={masked ? "eyeOff" : "eye"} size={15} />
              </button>
            </div>
          </div>

          <div key={bundleSeq}>
            {platform === "chatgpt" ? (
              <ChatGptAccounts />
            ) : platform === "kiro" ? (
              <KiroAccounts onGo={onGo} />
            ) : platform === "zcode" ? (
              <ZcodeAccounts onGo={onGo} />
            ) : platform === "qoder" ? (
              <QoderAccounts onGo={onGo} />
            ) : platform === "claude" ? (
              <ClaudeAccounts onGo={onGo} />
            ) : platform === "antigravity" ? (
              <AntigravityAccounts tabs={null} onGo={onGo} />
            ) : platform === "provider" ? (
              <ProviderAccounts initialCategory={providerCategory ?? "presets"} onGo={onGo} />
            ) : (
              <>
                <div className="acct-cursor-subbar">
                  <Segmented<CursorSubTab>
                    label="Cursor 账号与工具"
                    value={cursorSub}
                    onChange={(next) =>
                      onGo(
                        go("accounts", {
                          platform: "cursor",
                          accountTab: next === "library" ? undefined : next,
                        }),
                      )
                    }
                    items={[
                      { value: "library", label: "账号库" },
                      { value: "switcher", label: "IDE 切号" },
                      { value: "grokbot", label: "Grok Bot 切号" },
                      { value: "panel", label: "API 注入" },
                    ]}
                  />
                  <span className="acct-cursor-subhint">
                    {cursorSub === "library"
                      ? "管理 Cursor / Grok Bot 同号一体凭证与额度"
                      : cursorSub === "switcher"
                        ? "热切 / 冷切本机 Cursor IDE 登录态与机器码"
                        : cursorSub === "grokbot"
                          ? "将 Cursor 账号直接注入登录到本机 Grok Bot 客户端"
                          : "管理 CRSR 本地计费补丁与一键无损回退"}
                  </span>
                </div>
                {cursorSub === "switcher" ? (
                  <SwitcherPage route={route} onGo={onGo} embedded />
                ) : cursorSub === "grokbot" ? (
                  <GrokBotSwitchPage onGo={onGo} />
                ) : cursorSub === "panel" ? (
                  <CursorPanelPage route={route} onGo={onGo} embedded />
                ) : (
                  <CursorAccounts onGo={onGo} />
                )}
              </>
            )}
          </div>
        </div>
      </div>

      {keepaliveOpen ? (
        <KeepaliveModal
          initialChannel={activePlatformId}
          onClose={() => setKeepaliveOpen(false)}
          onUpdated={(st) => setKaStatus(st)}
        />
      ) : null}
      {bundleOpen ? (
        <BundleModal
          currentPlatform={activePlatformId}
          initialTab="import"
          onClose={() => setBundleOpen(false)}
          onImported={() => setBundleSeq((n) => n + 1)}
        />
      ) : null}
      {proxyNodesOpen ? (
        <ProxyNodesModal
          currentPlatform={activePlatformId}
          onClose={() => setProxyNodesOpen(false)}
        />
      ) : null}
    </div>
  );
}


let cachedCursorAccounts: Account[] | null = null;
let cachedInCursor: string | null = null;

/** 状态胶囊的取值：可用性的几档，或者「已归档」那一堆。 */
type StatusValue = AvailFilter | "archived";

/**
 * 一张查过用量的 Cursor 卡的高度：头一行、三条额度、末行三行（倒计时 / 按需 / 所在池与动作）。
 * 骨架照它画，加载完不跳。
 */
const CARD_HEIGHT = 235;

function CursorAccounts({ onGo }: { onGo: (r: Route) => void }) {
  // 打码是全应用一份开关（页头右上角那枚眼睛），这里只读。
  const [masked] = useEmailMask();
  const [list, setList] = useState<Account[]>(() => cachedCursorAccounts ?? []);
  /** 最新一次读到的列表。加号之后要拿刚读回来的那份找邮箱，等不到下一次渲染。 */
  const listRef = useRef<Account[]>(list);
  /** Cursor 此刻登录的邮箱（小写）：卡片高亮「当前登录」，抽屉里禁用切号。 */
  const [inCursor, setInCursor] = useState<string | null>(() => cachedInCursor);
  /** 只装「列表读不出来」：动作失败一律 toast，不再顶成一条页面级的红横幅。 */
  const [error, setError] = useState<unknown>(null);
  const [loading, setLoading] = useState(() => cachedCursorAccounts === null);
  const [refreshing, setRefreshing] = useState<Set<string>>(new Set());
  const [exporting, setExporting] = useState(false);
  /** 最近一次导出。不自动消失：这条状态条上写着「文件里是明文凭证」，得让人看见。 */
  const [exported, setExported] = useState<ExportOutcome | null>(null);

  const [query, setQuery] = useState("");
  // 批量查找：`lookup` 是正在生效的邮箱清单（替代关键字搜索），`lookingUp` 是弹窗（带预填文本）。
  const [lookup, setLookup] = useState<string[] | null>(null);
  const [lookingUp, setLookingUp] = useState<{ text: string } | null>(null);
  const [missingOpen, setMissingOpen] = useState(false);
  /**
   * 筛选 + 排序的当前组合。几个筛子各管一维（可用性 / 额度 / 所在池 / 档位 / 分组），互不相干，可以同时下；
   * 整组落盘，下次进来还在原地。
   */
  const [spec, setSpecState] = useState<ViewSpec>(loadSpec);
  const [savedViews, setSavedViews] = useState<SavedView[]>(loadSavedViews);
  /** 「存为视图」弹窗开着。 */
  const [namingView, setNamingView] = useState(false);
  const { avail, quota, pool, plan, tag = "all", sort, archived } = spec;
  /** 多选：只在按下「选择」后出现，选完做一件事（归档 / 取回 / 刷新）就退出。 */
  const [selecting, setSelecting] = useState(false);
  const [selected, setSelected] = useState<Set<string>>(new Set());
  /** 只看已选：把列表收成选中的那几个。挑一批出来截图时，别把没选的也拍进去。 */
  const [previewOnly, setPreviewOnly] = useState(false);
  const [archiving, setArchiving] = useState(false);
  // 复制弹窗：开着时记着上次选的格式与附加项；复制中禁掉按钮，别连点两次。
  const [copying, setCopying] = useState(false);
  const [copyBusy, setCopyBusy] = useState(false);
  const [copyChoice, setCopyChoice] = useState<CopyChoice>(loadCopyChoice);
  /**
   * 自动配置弹窗。`provisionIds` 是这一轮要配的号（多选那批，或刚导入那批），`provisionReports`
   * 是后端逐个推回来的结果。跑起来后弹窗不换界面，原地长出进度。
   */
  const [provisionIds, setProvisionIds] = useState<string[] | null>(null);
  const [provisionBusy, setProvisionBusy] = useState(false);
  const [provisionReports, setProvisionReports] = useState<ProvisionReport[]>([]);
  const [provisionPlan, setProvisionPlan] = useState<ProvisionPlan>(loadProvisionPlan);

  const setSpec = useCallback((patch: Partial<ViewSpec>) => {
    setSpecState((prev) => {
      const next = { ...prev, ...patch };
      saveSpec(next);
      return next;
    });
  }, []);

  /** 名字在弹窗里已经核过（不空、不撞内建视图、不和已存的重名）。 */
  function saveView(name: string) {
    const next = upsertView(savedViews, name, spec);
    persistSavedViews(next);
    setSavedViews(next);
    setNamingView(false);
    toast.ok(`已存为视图「${name}」`);
  }

  /** 删一个自己存的视图。删得太顺手，给 5 秒撤销：放回原来的位置。 */
  function removeView(view: SavedView) {
    const at = savedViews.findIndex((v) => v.id === view.id);
    const next = savedViews.filter((v) => v.id !== view.id);
    persistSavedViews(next);
    setSavedViews(next);
    toast.ok(`已删除视图「${view.label}」`, {
      duration: 5000,
      action: {
        label: "撤销",
        onClick: () => {
          // 从盘上读：这 5 秒里别处也可能动过视图，以落盘的那份为准。
          const cur = loadSavedViews();
          if (cur.some((v) => v.id === view.id)) return;
          const restored = [...cur];
          restored.splice(Math.min(Math.max(at, 0), restored.length), 0, view);
          persistSavedViews(restored);
          setSavedViews(restored);
        },
      },
    });
  }

  /** 抽屉里打开的那个号。存 id 不存对象 —— 刷完用量后抽屉要跟着更新。 */
  const [openId, setOpenId] = useState<string | null>(null);
  const [adding, setAdding] = useState(false);
  const [authorizing, setAuthorizing] = useState<Account | null>(null);
  /** 切号池 / 网关号池的名单：卡片末行那几枚「所在池」小标靠它。 */
  const pools = usePools();
  const risk = useAccountRiskMap();

  const reload = useCallback(async () => {
    try {
      // 拷一份再放：同一个数组原地改过再递回来时（预览里的假后端就这样），setList 认不出变化，
      // 归档、取回之后卡片会停在原地。
      const res = [...(await accounts.list())];
      cachedCursorAccounts = res;
      listRef.current = res;
      setList(res);
      setError(null);
    } catch (err) {
      setError(err);
    } finally {
      setLoading(false);
    }
    // 拿不到就当不知道：这只影响一个按钮的措辞，不值得把整页顶成错误态。
    try {
      const cur = (await switcher.overview()).current?.email?.toLowerCase() ?? null;
      cachedInCursor = cur;
      setInCursor(cur);
    } catch {
      setInCursor(null);
    }
    await pools.reload();
  }, [pools.reload]);

  useEffect(() => {
    void reload();
  }, [reload]);

  // 批量自动配置：逐个把结果填进弹窗。列表统一在整批跑完后刷一次——每个号都 reload 一遍，
  // 几十个号就是几十次全量查库，弹窗那边已经在实时显示了。
  useEffect(() => {
    const off = onAccountProvisioned((r) => {
      setProvisionReports((prev) => [...prev, r]);
    });
    return () => void off.then((fn) => fn());
  }, []);

  // 批量刷用量时逐个亮起来，而不是整片转圈。
  useEffect(() => {
    const off = onAccountRefreshed((r) => {
      setRefreshing((prev) => {
        const next = new Set(prev);
        next.delete(r.id);
        return next;
      });
      void reload();
    });
    return () => void off.then((fn) => fn());
  }, [reload]);

  // 授权是后台任务：弹窗关掉之后 token 才到是常事（§2.3 就是这么承诺的）。
  useEffect(() => {
    const off = onOauthState((s) => {
      if (s.state === "succeeded") void reload();
    });
    return () => void off.then((fn) => fn());
  }, [reload]);

  /**
   * 这一页此刻在看的那一堆：没归档的（默认）或已归档的。两堆从不混在一列里 ——
   * 除了批量查找：清单上的号在哪堆都得找出来，归档的在卡上另标一枚「已归档」。
   */
  const shelf = useMemo(
    () => (lookup ? list : list.filter((a) => Boolean(a.archivedAt) === archived)),
    [list, archived, lookup],
  );
  const lookupResult = useMemo(() => (lookup ? matchLookup(list, lookup) : null), [list, lookup]);
  const searched = useMemo(
    () => (lookupResult ? lookupResult.found : shelf.filter((a) => matchesQuery(a, query))),
    [shelf, query, lookupResult],
  );
  const allTags = useMemo(() => {
    const set = new Set<string>();
    for (const a of list) {
      for (const t of a.tags ?? []) {
        if (t && t.trim()) set.add(t.trim());
      }
    }
    return Array.from(set).sort();
  }, [list]);

  /**
   * 五个筛子拢成一组。「所在池」要查两份名单、「分组」的候选是用户自己起的标签名，
   * 所以这两维给的是判定函数（`ui/accounts.ts` 的 `AccountFacets`）。
   */
  const facets = useMemo<AccountFacets>(
    () => ({
      avail,
      quota,
      plan,
      inPool: (a) => matchesPoolFilter(pools.membership(a.email), pool),
      hasTag: (a) => {
        if (!tag || tag === "all") return true;
        if (tag === "_untagged") return !a.tags || a.tags.length === 0;
        return a.tags?.includes(tag) ?? false;
      },
    }),
    [avail, quota, plan, pool, tag, pools],
  );

  const shown = useMemo(() => {
    const filtered = applyFacets(searched, facets);
    // 批量查找的结果按清单的顺序排，不套排序：对着自己手里那份一行行核对，顺序一乱就对不上。
    return lookup ? filtered : sortAccounts(filtered, sort);
  }, [searched, facets, sort, lookup]);

  /**
   * 真正铺在页面上的那几张卡。开着「只看已选」时是选中的那批，否则就是 `shown`。
   *
   * 这一层只管显示，`shown` 仍是「筛完之后的全集」：操作条上的 x / y、全选的目标、
   * 以及选中集的剪枝都还照着全集算 —— 否则一开预览，count 就等于 total，「全选」当场
   * 变成「清空」，按下去列表直接空掉。
   */
  const visible = useMemo(
    () => (selecting && previewOnly ? shown.filter((a) => selected.has(a.id)) : shown),
    [shown, selecting, previewOnly, selected],
  );

  /*
   * 每个筛子上的数都是「点下去会剩几个」：其余几维照旧下上，自己那一维跳过
   * （`applyFacets` 的 except）。这排数字以前数的是搜索之后、筛子之前的底数，
   * 于是下了额度或档位的筛子之后，顶上写着 40 个、眼前只剩 6 张卡 —— 对不上的数字没人信。
   *
   * 状态胶囊数的始终是没归档的那一堆：不管此刻是不是正看着「已归档」，「全部 / 可用 / 仅会话」
   * 这几枚上的数都稳定不跳。
   */
  const activeSearched = useMemo(() => {
    if (lookupResult) return lookupResult.found.filter((a) => !a.archivedAt);
    return list.filter((a) => !a.archivedAt && matchesQuery(a, query));
  }, [list, query, lookupResult]);
  const stats = useMemo(() => summarize(applyFacets(activeSearched, facets, "avail")), [activeSearched, facets]);
  /** 档位下拉。选中的那档即使此刻一个号都没有也留着，否则按钮上会突然改口叫「档位」。 */
  const planOptions = useMemo(() => {
    const candidates = applyFacets(searched, facets, "plan");
    const counts = new Map<PlanFilter, number>();
    let paid = 0;
    for (const a of candidates) {
      const g = accountPlanGroup(a);
      counts.set(g, (counts.get(g) ?? 0) + 1);
      if (isPaidPlan(g)) paid += 1;
    }
    const groups = PLAN_FILTER_ORDER.filter((g) => counts.has(g) || g === plan);
    return [
      { value: "all" as PlanFilter, label: PLAN_FILTER_LABEL.all, meta: candidates.length },
      { value: "paid" as PlanFilter, label: PLAN_FILTER_LABEL.paid, meta: paid },
      ...groups.map((g) => ({ value: g as PlanFilter, label: PLAN_FILTER_LABEL[g], meta: counts.get(g) ?? 0 })),
    ];
  }, [searched, facets, plan]);
  const poolOptions = useMemo(() => {
    const candidates = applyFacets(searched, facets, "pool");
    return POOL_FILTER_ORDER.map((p) => ({
      value: p,
      // 面板里这一行左边已经写着「所在池」，不用再说一遍。
      label: p === "any" ? "全部" : POOL_FILTER_LABEL[p],
      meta: candidates.filter((a) => matchesPoolFilter(pools.membership(a.email), p)).length,
    }));
  }, [searched, facets, pools]);
  const quotaOptions = useMemo(() => {
    const candidates = applyFacets(searched, facets, "quota");
    const by = summarize(candidates).quota;
    return [
      { value: "all" as QuotaFilter, label: "全部", meta: candidates.length },
      ...QUOTA_ORDER.map((q) => ({ value: q as QuotaFilter, label: QUOTA_LABEL[q], meta: by[q] })),
    ];
  }, [searched, facets]);
  const tagOptions = useMemo(() => {
    const candidates = applyFacets(searched, facets, "tag");
    return [
      { value: "all", label: "全部", meta: candidates.length },
      ...allTags.map((t) => ({
        value: t,
        label: t,
        meta: candidates.filter((a) => a.tags?.includes(t)).length,
      })),
      { value: "_untagged", label: "未分组", meta: candidates.filter((a) => !a.tags || a.tags.length === 0).length },
    ];
  }, [searched, facets, allTags]);
  /**
   * 「已归档」那一枚上的数：点下去会看到几个。归档的号是另一堆（`shelf` 二选一），
   * 所以单独数一次；点它会把可用性复位成「全部」，这里也就跳过那一维。
   */
  const archivedCount = useMemo(() => {
    if (lookupResult) return lookupResult.archived.length;
    const box = list.filter((a) => Boolean(a.archivedAt) && matchesQuery(a, query));
    return applyFacets(box, facets, "avail").length;
  }, [list, query, facets, lookupResult]);

  const statusItems = useMemo(() => {
    const items: StatusPillItem<StatusValue>[] = [{ value: "all", label: "全部", count: stats.total }];
    // 一档一枚，顺序照 AVAIL_ORDER（从好到坏）。「可用」总在；别的档有号才出现，正选着的那档数到 0 也留着。
    for (const k of AVAIL_ORDER) {
      if (stats.by[k] > 0 || k === "long_lived" || (!archived && avail === k)) {
        items.push({ value: k, label: AVAIL_LABEL[k], count: stats.by[k], dot: k });
      }
    }
    if (archivedCount > 0 || archived) {
      items.push({
        value: "archived",
        label: "已归档",
        count: archivedCount,
        icon: "archive",
        sep: true,
        title: "归档的号不进网关候选，凭证原样留着，随时能取回",
      });
    }
    return items;
  }, [stats, archivedCount, archived, avail]);

  const activeView = useMemo(() => matchView(spec, savedViews), [spec, savedViews]);
  /** 当前组合正好是一个自己存的视图：面板里给「删除这个视图」。 */
  const customView = activeView && !activeView.builtin ? activeView : null;
  const openAccount = useMemo(() => list.find((a) => a.id === openId) ?? null, [list, openId]);
  const openView = useMemo(
    () =>
      openAccount
        ? createCursorAccountView({
            label: openAccount.email,
            managed: openAccount,
            placement: { kind: "library", label: "账号库" },
          })
        : null,
    [openAccount],
  );
  // 刷的是眼前这批：筛子 / 搜索 / 归档视图下只动看得见的号，别把别的档也带上。
  const refreshTargets = useMemo(() => visible.filter((a) => canQueryUsage(a)).map((a) => a.id), [visible]);
  const refreshable = refreshTargets.length;
  /** 下了筛子没有（不算排序，也不算看的是哪一堆）。 */
  const filtering =
    query.trim() !== "" ||
    lookup != null ||
    avail !== "all" ||
    quota !== "all" ||
    pool !== "any" ||
    plan !== "all" ||
    tag !== "all";
  /** 「筛选与排序」键上的数：面板里那几个筛子有几个不在默认档。排序不算，可用性在胶囊上也不算。 */
  const filterActive =
    (plan !== "all" ? 1 : 0) + (pool !== "any" ? 1 : 0) + (tag !== "all" ? 1 : 0) + (quota !== "all" ? 1 : 0);

  // 选中的号按列表顺序排：复制出来的顺序就是眼前看到的顺序。
  const selectedAccounts = useMemo(() => shown.filter((a) => selected.has(a.id)), [shown, selected]);

  /**
   * 弹窗里要配的那几个号。从**全量列表**里找而不是 `shown`：刚导入的那批很可能被当前筛子
   * 挡着（正看着「已归档」、或搜索框里还有字），但它们确实是要配的那几个。
   */
  const provisionAccounts = useMemo(() => {
    if (!provisionIds) return null;
    const want = new Set(provisionIds);
    return list.filter((a) => want.has(a.id));
  }, [provisionIds, list]);

  /** 按清单找号。找到的替代关键字搜索；要刷新就把库里有的、能查的那几个一起刷。 */
  function runLookup(emails: string[], refresh: boolean) {
    setLookingUp(null);
    setQuery("");
    setMissingOpen(false);
    setLookup(emails);
    if (refresh) {
      const ids = matchLookup(list, emails)
        .found.filter((a) => canQueryUsage(a))
        .map((a) => a.id);
      if (ids.length) void refreshIds(ids);
    }
  }
  function clearLookup() {
    setLookup(null);
    setMissingOpen(false);
  }
  /** 把眼前这批查找结果全部选上，进多选：接着复制 / 归档 / 刷新都是一步。 */
  function selectLookupResults() {
    setSelecting(true);
    setSelected(new Set(shown.map((a) => a.id)));
  }
  function clearFilters() {
    setQuery("");
    clearLookup();
    setSpec({ avail: "all", quota: "all", pool: "any", plan: "all", tag: "all" });
  }

  async function copySelected(choice: CopyChoice) {
    if (!selectedAccounts.length) return;
    setCopyBusy(true);
    try {
      const ids = selectedAccounts.map((a) => a.id);
      const info = copyInfoMap(selectedAccounts, choice.extras);
      const text = await accounts.copySelected(ids, choice.format, info);
      await navigator.clipboard.writeText(text);
      saveCopyChoice(choice);
      setCopyChoice(choice);
      const label = COPY_FORMATS.find((f) => f.id === choice.format)?.label ?? "信息";
      const extras = COPY_EXTRAS.filter((e) => choice.extras.includes(e.id)).map((e) => e.label);
      toast.ok(`已复制 ${ids.length} 个账号的${label}`, {
        detail: extras.length ? `每个号下面另起一行：${extras.join("、")}` : undefined,
      });
      setCopying(false);
    } catch (err) {
      toast.error("没能复制", { detail: err });
    } finally {
      setCopyBusy(false);
    }
  }

  // 列表变了（刷新、归档、删除），选中集只留还在眼前的那些。
  useEffect(() => {
    setSelected((prev) => {
      const visible = new Set(shown.map((a) => a.id));
      const next = new Set([...prev].filter((id) => visible.has(id)));
      return next.size === prev.size ? prev : next;
    });
  }, [shown]);

  function toggleSelect(id: string) {
    setSelected((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  }
  function exitSelecting() {
    setSelecting(false);
    setSelected(new Set());
    setPreviewOnly(false);
  }

  /** 归档 / 取回一批号，然后让列表和页签上的数都跟上。 */
  async function setArchivedNow(ids: string[], toArchive: boolean) {
    await accounts.setArchived(ids, toArchive);
    accountsChanged();
    await reload();
  }

  /**
   * 归档 / 取回选中的号。当前看的是没归档的那堆就是归档，看的是已归档那堆就是取回。
   * 只是收起来、凭证不动，所以不先问一句；按错了 5 秒内能撤销（反向再调一次）。
   */
  async function archiveSelected(toArchive: boolean) {
    const ids = [...selected];
    if (!ids.length) return;
    setArchiving(true);
    try {
      await setArchivedNow(ids, toArchive);
      exitSelecting();
      toast.ok(toArchive ? `已归档 ${ids.length} 个账号` : `已取回 ${ids.length} 个账号`, {
        duration: 5000,
        action: {
          label: "撤销",
          onClick: () =>
            void (async () => {
              try {
                await setArchivedNow(ids, !toArchive);
                toast.info(toArchive ? `已取回 ${ids.length} 个账号` : `已重新归档 ${ids.length} 个账号`);
              } catch (err) {
                toast.error("撤销没成功", { detail: err });
              }
            })(),
        },
      });
    } catch (err) {
      toast.error(toArchive ? "没能归档" : "没能取回", { detail: err });
    } finally {
      setArchiving(false);
    }
  }

  /**
   * 卡上那枚虚线「+ 放进网关号池」。放进去就是改本机网关的一份名单，不碰账号本身，
   * 所以不先问；5 秒内能撤销。
   */
  async function enrollOne(a: Account) {
    try {
      await gateway.enroll([a.email]);
      await pools.reload();
      gatewayChanged();
      toast.ok("已放进本地网关的 Cursor 号池", {
        detail: shownEmail(a.email, masked),
        duration: 5000,
        action: {
          label: "撤销",
          onClick: () =>
            void (async () => {
              try {
                await gateway.unenroll(a.email);
                await pools.reload();
                gatewayChanged();
                toast.info("已从网关号池拿出来");
              } catch (err) {
                toast.error("撤销没成功", { detail: err });
              }
            })(),
        },
      });
    } catch (err) {
      toast.error("没能放进网关号池", { detail: err });
    }
  }

  /**
   * 号加进来之后：重读、页签上的数、一句话；勾了「同时放进网关号池」就接着放。
   *
   * 只放此刻出得了流量的那几个（掉登录、已失效的放进去也只会被接力跳过）。放不进去只报错、
   * 不回滚：号已经在库里了，放进号池是另一件事，卡上那枚「+ 放进网关号池」随时能补。
   */
  async function afterAdd(ids: string[], title: string, enroll: boolean) {
    await reload();
    accountsChanged();
    if (!enroll || ids.length === 0) {
      toast.ok(title);
      return;
    }
    const want = new Set(ids);
    const added = listRef.current.filter((a) => want.has(a.id));
    const ready = added.filter(canServeTraffic);
    const left = added.length - ready.length;
    const leftText = left > 0 ? `${left} 个掉登录或已失效的先没放，授权后在卡上补一下` : "";
    if (ready.length === 0) {
      toast.ok(title, { detail: leftText || undefined });
      return;
    }
    try {
      await gateway.enroll(ready.map((a) => a.email));
      await pools.reload();
      gatewayChanged();
      const done = added.length > 1 ? `其中 ${ready.length} 个已放进本地网关的 Cursor 号池` : "已放进本地网关的 Cursor 号池";
      toast.ok(title, { detail: left > 0 ? `${done}；${leftText}` : done });
    } catch (err) {
      toast.ok(title);
      toast.error("号已加好，但没能放进网关号池", { detail: err });
    }
  }

  /**
   * 给一批号跑自动配置。
   *
   * 逐个结果走 `accounts://provisioned` 事件填进弹窗（见上面那个 effect），所以这里只管起头、
   * 收尾、和整批级别的错误（闸被占着、计划全空）。跑完统一 `reload()`：这几步改的是 has_refresh /
   * has_api_key / 用量，全都是卡片上显示的东西。
   */
  async function provisionIdsNow(ids: string[], plan: ProvisionPlan) {
    if (!ids.length) return;
    saveProvisionPlan(plan);
    setProvisionPlan(plan);
    setProvisionBusy(true);
    setProvisionReports([]);
    try {
      await accounts.provisionAll(ids, plan);
    } catch (err) {
      toast.error("自动配置没能开始", { detail: err });
      setProvisionIds(null);
    } finally {
      setProvisionBusy(false);
      await reload();
    }
  }

  async function refreshSelected() {
    const ids = [...selected].filter((id) => shown.some((a) => a.id === id && canQueryUsage(a)));
    if (!ids.length) return;
    exitSelecting();
    await refreshIds(ids);
  }

  /**
   * 刷一批号的用量。调用方负责挑出能查的那几个。
   * 后端回的是刷成了几个；没刷成的那几个，原因记在各自的卡上（上次错误），这里只报个数。
   */
  async function refreshIds(ids: string[]) {
    if (!ids.length) return;
    setRefreshing(new Set(ids));
    try {
      const ok = await accounts.refreshAll(ids);
      const failed = typeof ok === "number" ? Math.max(0, ids.length - ok) : 0;
      if (failed === 0) toast.ok(ids.length > 1 ? `已刷新 ${ids.length} 个账号的用量` : "已刷新用量");
      else
        toast.error(failed === ids.length ? "用量没刷成" : `${failed} 个账号的用量没刷成`, {
          detail: "原因写在各自的卡上",
        });
    } catch (err) {
      toast.error("用量没刷成", { detail: err });
    } finally {
      setRefreshing(new Set());
      await reload();
    }
  }

  async function refreshOne(a: Account) {
    setRefreshing((p) => new Set(p).add(a.id));
    try {
      await accounts.refreshUsage(a.id);
      toast.ok(`已刷新 ${shownEmail(a.email, masked)} 的用量`);
    } catch (err) {
      toast.error("用量没刷成", { detail: err });
    } finally {
      setRefreshing((p) => {
        const next = new Set(p);
        next.delete(a.id);
        return next;
      });
      await reload();
    }
  }

  async function refreshAll() {
    await refreshIds(refreshTargets);
  }

  /**
   * 把全部账号连凭证导出成一份清单文件。与「批量粘贴」是同一种文件的两个方向：
   * 换台机器，把这份文件粘进去就回来了。
   */
  async function exportAll() {
    if (exporting) return;
    setExporting(true);
    try {
      setExported(await accounts.exportDump());
    } catch (err) {
      toast.error("没能导出", { detail: err });
    } finally {
      setExporting(false);
    }
  }

  async function revealExport(path: string) {
    try {
      await backup.reveal(path);
    } catch (err) {
      toast.error("没能打开文件所在的文件夹", { detail: err });
    }
  }

  function openSaveView() {
    setNamingView(true);
  }

  const more: MenuItem[] = [
    {
      label: "批量查找…",
      hint: "粘一份邮箱清单，列表只留这几个号",
      icon: "clipboard",
      onSelect: () => setLookingUp({ text: lookup?.join("\n") ?? "" }),
    },
    ...(list.length > 0
      ? [
          {
            label: exporting ? "正在导出…" : "导出全部账号",
            hint: "连凭证导出成清单文件，能原样粘回来",
            icon: "export",
            disabled: exporting,
            onSelect: () => void exportAll(),
          },
        ]
      : []),
  ];

  // 读回来了、库是空的：不摆工具栏（没有可筛、可选、可刷的），空态里那枚主键就是唯一的动作。
  const showBar = loading || list.length > 0;
  const statusValue: StatusValue = archived ? "archived" : avail;
  const cantSaveView = isDefaultView(spec)
    ? "先下几个筛子，或者换个排序"
    : activeView
      ? `现在这一组就是视图「${activeView.label}」`
      : undefined;

  const lookupChip =
    lookup && lookupResult ? (
      <div className="ti-search cur-lookup" role="status" aria-label="批量查找中">
        <Icon name="clipboard" size={14} />
        <button
          type="button"
          className="search-lookup"
          onClick={() => setLookingUp({ text: lookup.join("\n") })}
          title="批量查找中 · 点一下改清单"
        >
          清单 <b className="num">{lookup.length}</b> · 找到 <b className="num">{lookupResult.found.length}</b>
        </button>
        <button type="button" className="ti-search-x" onClick={clearLookup} aria-label="清除批量查找">
          <Icon name="close" size={12} />
        </button>
      </div>
    ) : undefined;

  return (
    <div className="acct-cursor">
      {showBar ? (
        <AccountsToolbar<StatusValue>
          status={
            loading
              ? undefined
              : {
                  value: statusValue,
                  items: statusItems,
                  label: "按可用性筛选",
                  onChange: (v) =>
                    v === "archived" ? setSpec({ archived: true, avail: "all" }) : setSpec({ avail: v, archived: false }),
                }
          }
          search={{
            value: query,
            onChange: setQuery,
            placeholder: "搜索邮箱、备注、标签",
            onPaste: (e) => {
              // 粘进来的像一份清单（两个以上邮箱）：不当关键字搜，直接转去批量查找。
              const text = e.clipboardData.getData("text");
              if (looksLikeLookupPaste(text)) {
                e.preventDefault();
                setLookingUp({ text });
              }
            },
            replace: lookupChip,
          }}
          filter={
            loading
              ? undefined
              : {
                  active: filterActive,
                  onClear: () => setSpec({ plan: "all", pool: "any", tag: "all", quota: "all" }),
                  // 先收起面板再开弹窗：面板挂在 body 上、层级比弹窗遮罩高，不收会一直浮在弹窗上面。
                  footer: (close) => (
                    <button
                      type="button"
                      className="ti-key is-sm"
                      disabled={cantSaveView != null}
                      title={cantSaveView ?? "把现在的状态、筛选和排序存成一个视图"}
                      onClick={() => {
                        close();
                        openSaveView();
                      }}
                    >
                      <Icon name="bookmark" size={12} />
                      存为视图…
                    </button>
                  ),
                  children: (
                    <>
                      <FilterRow label="档位">
                        <Select<PlanFilter> value={plan} options={planOptions} onChange={(p) => setSpec({ plan: p })} label="档位" size="sm" />
                      </FilterRow>
                      <FilterRow label="所在池">
                        <Select<PoolFilter> value={pool} options={poolOptions} onChange={(p) => setSpec({ pool: p })} label="所在池" size="sm" />
                      </FilterRow>
                      {/* 额度这一维平时不摆（卡上的条子已经在说）；旧版存下的组合里还带着它时才露出来，
                          否则列表被它筛掉了一截，却找不到是哪个筛子。 */}
                      {quota !== "all" ? (
                        <FilterRow label="额度">
                          <Select<QuotaFilter> value={quota} options={quotaOptions} onChange={(q) => setSpec({ quota: q })} label="额度" size="sm" />
                        </FilterRow>
                      ) : null}
                      {allTags.length > 0 ? (
                        <FilterRow label="分组">
                          <Select<string> value={tag} options={tagOptions} onChange={(t) => setSpec({ tag: t })} label="分组" size="sm" />
                        </FilterRow>
                      ) : null}
                      <FilterRow label="排序">
                        <Select<AccountSort>
                          value={sort}
                          options={SORTS.map((s) => ({ value: s, label: SORT_LABEL[s] }))}
                          onChange={(s) => setSpec({ sort: s })}
                          label="排序"
                          size="sm"
                        />
                      </FilterRow>
                      {savedViews.length > 0 ? (
                        <FilterRow label="视图">
                          <Select<string>
                            value={customView?.id ?? null}
                            options={savedViews.map((v) => ({ value: v.id, label: v.label }))}
                            onChange={(id) => {
                              const v = savedViews.find((x) => x.id === id);
                              if (v) setSpec(v.spec);
                            }}
                            label="视图"
                            placeholder="选一个已存的视图"
                            size="sm"
                          />
                          {customView ? (
                            <button
                              type="button"
                              className="ti-key is-sm is-icon is-quiet"
                              title="删除这个视图"
                              aria-label={`删除视图「${customView.label}」`}
                              onClick={() => removeView(customView)}
                            >
                              <Icon name="trash" size={13} />
                            </button>
                          ) : null}
                        </FilterRow>
                      ) : null}
                    </>
                  ),
                }
          }
          select={
            loading
              ? undefined
              : {
                  on: selecting,
                  onToggle: () => (selecting ? exitSelecting() : setSelecting(true)),
                  disabled: shelf.length === 0,
                }
          }
          refresh={
            loading
              ? undefined
              : {
                  busy: refreshing.size > 0,
                  onClick: () => void refreshAll(),
                  label:
                    filtering || archived || (selecting && previewOnly)
                      ? `刷新当前 ${refreshable} 个账号的用量`
                      : `刷新全部 ${refreshable} 个账号的用量`,
                  disabled: refreshable === 0,
                }
          }
          more={loading ? [] : more}
          add={{ label: "添加账号", onClick: () => setAdding(true) }}
        >
          {lookup && lookupResult ? (
            <LookupBar
              total={lookup.length}
              found={lookupResult.found.length}
              shown={shown.length}
              refreshable={shown.filter((a) => canQueryUsage(a)).length}
              archived={lookupResult.archived.length}
              missing={lookupResult.missing}
              missingOpen={missingOpen}
              masked={masked}
              busy={refreshing.size > 0}
              onToggleMissing={() => setMissingOpen((v) => !v)}
              onCopyMissing={async () => {
                try {
                  await navigator.clipboard.writeText(lookupResult.missing.join("\n"));
                  toast.ok(`已复制 ${lookupResult.missing.length} 个未找到的邮箱`);
                } catch (err) {
                  toast.error("没能复制", { detail: err });
                }
              }}
              onSelectAll={selecting ? undefined : selectLookupResults}
              onRefresh={() => void refreshIds(shown.filter((a) => canQueryUsage(a)).map((a) => a.id))}
              onClear={clearLookup}
            />
          ) : null}
          {selecting ? (
            <SelectBar
              count={selected.size}
              total={shown.length}
              refreshable={shown.filter((a) => selected.has(a.id) && canQueryUsage(a)).length}
              archived={archived}
              busy={archiving}
              previewOnly={previewOnly}
              onTogglePreview={() => setPreviewOnly((v) => !v)}
              onAll={() => setSelected(new Set(shown.map((a) => a.id)))}
              onNone={() => setSelected(new Set())}
              onArchive={() => void archiveSelected(!archived)}
              onRefresh={() => void refreshSelected()}
              onCopy={() => setCopying(true)}
              onProvision={() => setProvisionIds([...selected])}
              onExit={exitSelecting}
            />
          ) : null}
        </AccountsToolbar>
      ) : null}

      <ErrorNote error={error} onRetry={() => void reload()} />
      {exported ? (
        <div className="cur-notes">
          <Banner
            tone="warn"
            title={`已导出 ${exported.count} 个账号，文件里是明文凭证`}
            hint={
              <>
                <span className="cur-export-path mono selectable">{exported.path}</span>
                含 refresh_token 和密码，只有你这个用户能读。用完删掉，或放进密码管理器。
              </>
            }
            action={
              <span className="row" style={{ gap: 6 }}>
                <button type="button" className="btn btn-sm" onClick={() => void revealExport(exported.path)}>
                  显示文件
                </button>
                <button type="button" className="btn btn-sm btn-quiet" onClick={() => setExported(null)}>
                  知道了
                </button>
              </span>
            }
          />
        </div>
      ) : null}

      {loading ? (
        <SkeletonCards count={6} height={CARD_HEIGHT} />
      ) : list.length === 0 ? (
        // 读失败时上面那条错误已经说了，别再补一句「还没有账号」：那是另一件事。
        error ? null : (
          <Empty
            title="还没有 Cursor 账号"
            action={
              <button type="button" className="btn btn-primary" onClick={() => setAdding(true)}>
                <Icon name="plus" size={14} />
                添加账号
              </button>
            }
          >
            能一个个填，也能把一整份清单粘进来。
          </Empty>
        )
      ) : visible.length === 0 ? (
        <EmptyShelf
          previewOnly={selecting && previewOnly}
          lookupFound={lookupResult ? lookupResult.found.length : null}
          archived={archived}
          filtering={filtering}
          allArchived={!archived && !lookup && shelf.length === 0}
          onShowAll={() => setPreviewOnly(false)}
          onClear={clearFilters}
          onShelf={(toArchived) => setSpec({ archived: toArchived, avail: "all" })}
        />
      ) : (
        <div className="accts">
          {visible.map((a) => {
            const refreshingAccount = refreshing.has(a.id);
            const picked = selected.has(a.id);
            const usingCursor = Boolean(inCursor && a.email.toLowerCase() === inCursor);
            return (
              <AccountCard
                key={a.id}
                view={createCursorAccountView({
                  label: a.email,
                  displayLabel: shownEmail(a.email, masked),
                  managed: a,
                  placement: { kind: "library", label: "账号库" },
                })}
                highlighted={selecting ? picked : a.id === openId}
                current={usingCursor}
                onOpen={selecting ? () => toggleSelect(a.id) : () => setOpenId(a.id)}
                riskBadge={
                  <AccountRiskBadges {...risk.getRiskInfo("cursor", a.id, a.email)} />
                }
                chips={
                  <span className="acct-chips" aria-label="所在池">
                    {/* 批量查找把两堆混在一列里了，归档的那几个得标出来。 */}
                    {lookup && a.archivedAt ? (
                      <span className="use-chip" title="这个号在「已归档」里">
                        <Icon name="archive" size={10} />
                        已归档
                      </span>
                    ) : null}
                    <PoolChips
                      membership={pools.membership(a.email)}
                      addable={canServeTraffic(a)}
                      // 网关状态还没读到时不给：读到之前每张卡都会像「没进号池」。多选时也不给，免得点卡时误按。
                      onEnroll={!selecting && pools.gateway ? () => enrollOne(a) : undefined}
                    />
                  </span>
                }
                actions={
                  selecting ? (
                    <button
                      type="button"
                      role="checkbox"
                      aria-checked={picked}
                      aria-label={picked ? `取消选择 ${shownEmail(a.email, masked)}` : `选择 ${shownEmail(a.email, masked)}`}
                      className={`acct-pick${picked ? " is-on" : ""}`}
                      onClick={() => toggleSelect(a.id)}
                    >
                      {picked ? <Icon name="check" size={11} /> : null}
                    </button>
                  ) : canQueryUsage(a) ? (
                    // 一屏几十张卡就是几十枚这个键。做成实键，卡的右下角全是小方块；
                    // 它平时只是一个灰图标，停上去才显出边框。
                    <button
                      type="button"
                      className="ibtn"
                      disabled={refreshingAccount}
                      onClick={() => void refreshOne(a)}
                      aria-label={refreshingAccount ? "刷新中…" : "刷新用量"}
                    >
                      <Icon name="refresh" size={13} className={refreshingAccount ? "is-spinning" : undefined} />
                    </button>
                  ) : (
                    <button type="button" className="ti-key is-sm" onClick={() => setAuthorizing(a)}>
                      授权
                    </button>
                  )
                }
              />
            );
          })}
        </div>
      )}

      {openView ? (
        <AccountInspector
          view={openView}
          inCursor={openView.label.toLowerCase() === inCursor}
          onClose={() => setOpenId(null)}
          onChanged={reload}
          onSwitch={() => onGo(go("switcher", { email: openView.label }))}
        />
      ) : null}

      {adding ? (
        <AddAccountModal
          existingTags={allTags}
          onClose={() => {
            setAdding(false);
            // 批量导入有几条没进去时弹窗会留着；那时已经进去的号要在关掉之后出现在列表里。
            void reload();
          }}
          onAdded={async (added) => {
            setAdding(false);
            await afterAdd(
              added ? [added.account.id] : [],
              added ? `已添加 ${shownEmail(added.account.email, masked)}` : "已添加账号",
              added?.enroll ?? false,
            );
          }}
          onImported={async (outcome, provision, after) => {
            // 勾了「顺手配置」就直接开跑，不再让人确认一遍：勾的时候已经是确认了。
            const provisioning = provision && outcome.ids.length > 0;
            // 有几条没导进去时弹窗留着、把原因摆在里面；要接着配置的话弹窗得让位，原因改用 toast 说。
            if (!after?.keepOpen || provisioning) setAdding(false);
            await afterAdd(outcome.ids, `已导入 ${outcome.imported} 个账号`, after?.enroll ?? false);
            if (provisioning) {
              if (outcome.failures.length) {
                toast.error(`${outcome.failures.length} 条没导进去`, { detail: outcome.failures.slice(0, 3).join("；") });
              }
              setProvisionIds(outcome.ids);
              void provisionIdsNow(outcome.ids, provisionPlan);
            }
          }}
        />
      ) : null}

      {authorizing ? (
        <AuthorizeModal
          account={authorizing}
          onClose={() => {
            setAuthorizing(null);
            void reload();
          }}
        />
      ) : null}

      {lookingUp ? (
        <LookupModal initialText={lookingUp.text} onClose={() => setLookingUp(null)} onLookup={runLookup} />
      ) : null}

      {namingView ? (
        <CursorSaveViewModal spec={spec} saved={savedViews} onClose={() => setNamingView(false)} onSave={saveView} />
      ) : null}

      {provisionAccounts ? (
        <ProvisionModal
          accounts={provisionAccounts}
          initial={provisionPlan}
          running={provisionBusy}
          reports={provisionReports}
          onClose={() => {
            // 跑完了才允许关（弹窗自己 disable 了取消键），这里顺手把上一轮的结果清掉。
            setProvisionIds(null);
            setProvisionReports([]);
            if (selecting) exitSelecting();
          }}
          onStart={(plan) => void provisionIdsNow(provisionAccounts.map((a) => a.id), plan)}
        />
      ) : null}

      {copying ? (
        <CopySelectedModal
          accounts={selectedAccounts}
          initial={copyChoice}
          busy={copyBusy}
          onClose={() => setCopying(false)}
          onCopy={(choice) => void copySelected(choice)}
        />
      ) : null}
    </div>
  );
}

/* ── 列表为空的几种说法 ───────────────────────────────────────────────────── */

/**
 * 库里有号、眼前一张卡都没有。原因不同，下一步也不同：只看已选却一个没选、清单找到的都被筛子
 * 挡住、清单上的一个都不在库里、归档那一堆是空的、号全归档了、筛子太紧。各说各的，各给一个出路。
 */
function EmptyShelf({
  previewOnly,
  lookupFound,
  archived,
  filtering,
  allArchived,
  onShowAll,
  onClear,
  onShelf,
}: {
  previewOnly: boolean;
  /** 批量查找生效时在库里找到了几个；没在查找时是 null。 */
  lookupFound: number | null;
  archived: boolean;
  filtering: boolean;
  /** 没在看「已归档」，可没归档的一个都不剩了。 */
  allArchived: boolean;
  onShowAll: () => void;
  onClear: () => void;
  onShelf: (archived: boolean) => void;
}) {
  const act = (label: string, onClick: () => void) => (
    <button type="button" className="ti-key is-sm" onClick={onClick}>
      {label}
    </button>
  );
  if (previewOnly) {
    return (
      <Empty icon={null} title="一个号都还没选" action={act("显示全部", onShowAll)}>
        点卡片把号选上，或者把没选的也显示回来。
      </Empty>
    );
  }
  if (lookupFound != null) {
    return lookupFound > 0 ? (
      <Empty icon={null} title="找到的号都被筛子挡住了" action={act("清除筛选", onClear)}>
        清单上的号在库里，只是不在眼前这几档里。
      </Empty>
    ) : (
      <Empty icon={null} title="清单上的号一个都不在库里" action={act("清除批量查找", onClear)}>
        核对一下邮箱，或者把它们添加进来。
      </Empty>
    );
  }
  if (allArchived && !filtering) {
    return (
      <Empty icon={null} title="账号都收进「已归档」了" action={act("看已归档的", () => onShelf(true))}>
        取回之后它们才回到这里，重新进网关候选。
      </Empty>
    );
  }
  if (archived && !filtering) {
    return (
      <Empty icon={null} title="没有归档的账号" action={act("回到账号列表", () => onShelf(false))}>
        多选几个号「归档」，它们就收到这里，凭证原样留着。
      </Empty>
    );
  }
  return (
    <Empty icon={null} title="没有对得上的账号" action={act("清除筛选", onClear)}>
      换个关键词，或者放宽筛选。
    </Empty>
  );
}

/* ── 批量查找结果栏 ─────────────────────────────────────────────────────── */

/**
 * 清单生效时挂在工具栏下面：清单几个、找到几个、几个已归档、几个没找到。
 * 没找到的能展开看、能整份复制 —— 那份名单往往要回去问人「这几个号是不是给错了」。
 * 动作：全选这些（进多选，接着复制 / 归档一步到位）、刷新用量、清除。
 */
function LookupBar({
  total,
  found,
  shown,
  refreshable,
  archived,
  missing,
  missingOpen,
  masked,
  busy,
  onToggleMissing,
  onCopyMissing,
  onSelectAll,
  onRefresh,
  onClear,
}: {
  total: number;
  found: number;
  /** 找到之后又被筛子筛剩的数：和 found 不一样时提醒一句。 */
  shown: number;
  refreshable: number;
  archived: number;
  missing: string[];
  missingOpen: boolean;
  masked: boolean;
  busy: boolean;
  onToggleMissing: () => void;
  onCopyMissing: () => void;
  onSelectAll?: () => void;
  onRefresh: () => void;
  onClear: () => void;
}) {
  const allFound = missing.length === 0;
  return (
    <div className={`lookupbar${allFound ? " is-complete" : ""}`} role="region" aria-label="批量查找结果">
      <div className="lookupbar-row">
        <span className="lookupbar-n">
          清单 <b className="num">{total}</b> 个 · 找到 <b className="num">{found}</b>
          {archived > 0 ? (
            <>
              {" "}
              · <span className="faint">{archived} 个已归档</span>
            </>
          ) : null}
          {shown !== found ? (
            <>
              {" "}
              · <span className="faint">筛子留下 {shown}</span>
            </>
          ) : null}
        </span>
        {missing.length > 0 ? (
          <button type="button" className="lookupbar-missing" aria-expanded={missingOpen} onClick={onToggleMissing}>
            <i className="status-dot is-logged_out" />
            {missing.length} 个未找到
            <i className={`lookupbar-caret${missingOpen ? " is-open" : ""}`} aria-hidden />
          </button>
        ) : (
          <span className="lookupbar-ok">
            <i className="status-dot is-long_lived" />
            全部找到
          </span>
        )}

        <span className="grow" />

        {onSelectAll && shown > 0 ? (
          <button type="button" className="ti-key is-sm" onClick={onSelectAll}>
            <Icon name="check" size={13} />
            全选这些
          </button>
        ) : null}
        {shown > 0 ? (
          <button type="button" className="ti-key is-sm" disabled={busy || refreshable === 0} onClick={onRefresh}>
            <Icon name="refresh" size={13} className={busy ? "is-spinning" : undefined} />
            刷新用量
          </button>
        ) : null}
        <button
          type="button"
          className="ti-key is-sm is-icon is-quiet"
          onClick={onClear}
          aria-label="清除批量查找"
          title="清除批量查找"
        >
          <Icon name="close" size={12} />
        </button>
      </div>

      {missingOpen && missing.length > 0 ? (
        <div className="lookupbar-list">
          <div className="lookupbar-emails mono">
            {missing.map((m) => (
              <span key={m}>{shownEmail(m, masked)}</span>
            ))}
          </div>
          <button type="button" className="ti-key is-sm is-quiet" onClick={onCopyMissing} title="把没找到的邮箱复制成一行一个">
            <Icon name="copy" size={12} />
            复制这 {missing.length} 个
          </button>
        </div>
      ) : null}
    </div>
  );
}

/* ── 多选操作条 ───────────────────────────────────────────────────────────── */

/**
 * 按下「选择」后出现在工具栏下面：选了几个、全选 / 清空，以及能对这一批做的事。
 * 动作是复制、配置、刷新用量、归档（或取回）。归档视图里也能刷用量——收起来不等于用量过期了。
 * 删除故意不放：它不可逆，一个个删让人多想一秒。
 *
 * 这一页唯一的墨色键是工具栏上的「添加账号」，所以这里一律是次要键：归档带撤销，不需要更重的样子。
 */
function SelectBar({
  count,
  total,
  refreshable,
  archived,
  busy,
  previewOnly,
  onTogglePreview,
  onAll,
  onNone,
  onArchive,
  onRefresh,
  onCopy,
  onProvision,
  onExit,
}: {
  count: number;
  total: number;
  refreshable: number;
  archived: boolean;
  busy: boolean;
  previewOnly: boolean;
  onTogglePreview: () => void;
  onAll: () => void;
  onNone: () => void;
  onArchive: () => void;
  onRefresh: () => void;
  onCopy: () => void;
  onProvision: () => void;
  onExit: () => void;
}) {
  const allSelected = total > 0 && count === total;
  return (
    <div className="selbar" role="toolbar" aria-label="批量操作">
      <span className="selbar-n">
        已选 <b className="num">{count}</b> / {total}
      </span>
      <button type="button" className="ti-key is-sm is-quiet" disabled={total === 0} onClick={allSelected ? onNone : onAll}>
        {allSelected ? "清空" : "全选"}
      </button>
      {/* 挑一批出来截图时，把没选中的收起来。只改显示，选中集和上面那个 x / y 都不动。 */}
      <button
        type="button"
        className="ti-key is-sm is-quiet"
        aria-pressed={previewOnly}
        disabled={count === 0 && !previewOnly}
        onClick={onTogglePreview}
        title={previewOnly ? "把没选中的账号也显示回来" : "列表里只留下选中的账号，方便截图"}
      >
        <Icon name={previewOnly ? "eyeOff" : "eye"} size={13} />
        只看已选
      </button>

      <span className="grow" />

      {/* 格式和附带说明在弹窗里选：操作条上放一个下拉，选项一多就挤不下、也讲不清。 */}
      <button
        type="button"
        className="ti-key is-sm"
        disabled={count === 0 || busy}
        onClick={onCopy}
        title="选择格式与附带说明后复制到剪贴板"
      >
        <Icon name="copy" size={13} />
        复制…
      </button>

      {/* 铸 key / 换 session / 开按需 / 数据保留 / 刷用量。哪几件在弹窗里勾：
          这批号新旧不一，需要的步骤本来就不一样，操作条上放不下也讲不清。 */}
      <button
        type="button"
        className="ti-key is-sm"
        disabled={count === 0 || busy}
        onClick={onProvision}
        title="铸 crsr_ Key、换桌面 session、按需开到不封顶、开数据保留、刷用量"
      >
        <Icon name="settings" size={13} />
        配置…
      </button>

      <button type="button" className="ti-key is-sm" disabled={count === 0 || refreshable === 0 || busy} onClick={onRefresh}>
        <Icon name="refresh" size={13} />
        刷新用量
      </button>
      <button type="button" className="ti-key is-sm" disabled={count === 0 || busy} onClick={onArchive}>
        {busy ? <Spinner /> : <Icon name={archived ? "undo" : "archive"} size={13} />}
        {archived ? "取回" : "归档"}
      </button>
      <button
        type="button"
        className="ti-key is-sm is-icon is-quiet"
        onClick={onExit}
        aria-label="退出选择"
        title="退出选择"
      >
        <Icon name="close" size={12} />
      </button>
    </div>
  );
}
