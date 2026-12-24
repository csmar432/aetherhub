/**
 * 设备类平台（Grok Build / Kiro / ZCode / Qoder / Claude / Antigravity）列表页共用的一套。
 *
 * 六个平台的号长得各不相同（周期额度、点数、分组配额、只有一把 Key），但在列表上要说的是
 * 同一件事：能不能用、在哪几条通道里、哪几个该去重新授权。所以写成一份：
 *
 * - `useDevicePage`：读列表和网关状态（网关开着时每 5 秒跟一次，轮询不回到骨架）、状态三档与搜索、
 *   刷新用量 / 重置接力状态 / 抽屉里那些动作的反馈（成功失败都是 toast；`drawerProps` 把它们拼成
 *   抽屉要的 props）、加号之后放进通道；
 * - `DeviceList`：工具栏、通道提示、骨架 / 空态 / 卡片网格；
 * - `DeviceCard`：卡片骨架。头（点 · 身份 · 档位 · 至多一枚中性小标）、身（用量，或统一的空态）、
 *   尾（账期之类的一句 · 取数时刻；最后一行通道小标 + 刷新 / 授权）。
 *
 * 平台各自只管「用量长什么样」、抽屉和添加弹窗里的那几条路。
 */
import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { laneOf } from "../../gateway/channels";
import { gateway } from "../../ipc/api";
import type { DeviceAccount, GatewayCandidate, GatewayChannelId, GatewayStatus } from "../../ipc/types";
import { gatewayChanged, onGatewayChanged } from "../../relay/gatewayBus";
import type { RailTone } from "../../ui/AccountLine";
import { confirm } from "../../ui/confirm";
import { timeAgo } from "../../ui/format";
import { Empty, ErrorNote, Icon } from "../../ui/primitives";
import { shownEmail, useEmailMask } from "../../ui/privacy";
import { toast } from "../../ui/toast";
import { usageTone } from "../../ui/usage";
import { AccountsToolbar, type MenuItem, type StatusPillItem } from "./AccountsToolbar";
import { ChannelChips, type ChannelPick } from "./ChannelChips";
import { channelsOfAccount, isCurrentIn, placeAndToast } from "./channelPlacement";
import { eachLimit, SkeletonCards } from "./ChatGptProviderParts";
import type { DeviceDrawerBase } from "./DeviceDrawer";
import { GatewayCard, type GatewayEmptyState, type GatewayQuotaRow } from "./GatewayCard";
import { accountsChanged } from "./platformCounts";
import { exportAccountsJson } from "./jsonExport";
import { AccountRiskBadges, useAccountRiskMap } from "./RiskPreselectRow";
import "./acct-device.css";

// ── 号的状态 ─────────────────────────────────────────────────────────────

type Creds = Pick<DeviceAccount, "hasToken" | "hasRefresh" | "hasApiKey" | "hasJwt">;

/**
 * 手里还有没有能出流量的凭证。各平台只给其中几样：OAuth 号看 refresh token，Qoder 看 PAT，
 * Claude 另有 setup-token 和 Console Key，ZCode 是永久 key / 体验 JWT —— 有任何一样就算。
 *
 * 以前是「有 refresh 这一位就只看它」，Claude 的 Console Key 号（没有 refresh、有 key）因此被算成了
 * 掉登录。
 */
export function deviceCanServe(a: Creds): boolean {
  return Boolean(a.hasToken || a.hasRefresh || a.hasApiKey || a.hasJwt);
}

/** 上游拒了这个号（Antigravity 回 403）：凭证还在，但网关不再调度它。 */
export function deviceRejected(a: Pick<DeviceAccount, "antigravityUsage">): boolean {
  return a.antigravityUsage?.lastStatus === "forbidden";
}

/** 这个号此刻能不能出流量。暂停与否另算：暂停是用户自己按的，号本身是好的。 */
export function deviceUsable(a: Pick<DeviceAccount, "status" | "antigravityUsage"> & Creds): boolean {
  return a.status === "active" && deviceCanServe(a) && !deviceRejected(a);
}

/** API Key 号没有套餐用量：卡上不画用量条，也不给刷新。 */
export function deviceIsApiKey(a: Pick<DeviceAccount, "authKind" | "hasApiKey" | "hasRefresh" | "hasToken">): boolean {
  return a.authKind === "api_key" || (a.hasApiKey === true && !a.hasRefresh && !a.hasToken);
}

/**
 * 工具栏状态胶囊的三档，互斥、加起来就是「全部」。和 ChatGPT 页同一个分法：暂停排在最前 ——
 * 那是用户自己关的，网关反正不碰它，好坏都不急；「需重新授权」只数开着却用不了的号。
 */
export type DeviceBucket = "ok" | "attention" | "paused";
export type DeviceView = "all" | DeviceBucket;

export function deviceBucket(a: Parameters<typeof deviceUsable>[0] & Pick<DeviceAccount, "enabled">): DeviceBucket {
  if (!a.enabled) return "paused";
  return deviceUsable(a) ? "ok" : "attention";
}

/** 搜索框：显示名、邮箱、备注（Qoder 还有上游给的名字），不分大小写。 */
export function deviceMatches(
  a: Pick<DeviceAccount, "label" | "email" | "displayName" | "note">,
  query: string,
  name: string,
): boolean {
  const q = query.trim().toLowerCase();
  if (!q) return true;
  return [name, a.label, a.email, a.displayName, a.note].some((s) => s?.toLowerCase().includes(q));
}

/** 状态胶囊。数的是「点下去会剩几个」（搜索照旧生效）；非「全部」的档只在有数、或正选着时出现。 */
export function deviceStatusItems(list: DeviceAccount[], view: DeviceView): StatusPillItem<DeviceView>[] {
  const by: Record<DeviceBucket, number> = { ok: 0, attention: 0, paused: 0 };
  for (const a of list) by[deviceBucket(a)] += 1;
  const items: StatusPillItem<DeviceView>[] = [{ value: "all", label: "全部", count: list.length }];
  // 正选着的那一档数到 0 也留着，不然胶囊会在手底下消失。
  if (by.ok || view === "ok") items.push({ value: "ok", label: "可用", count: by.ok, dot: "long_lived" });
  if (by.attention || view === "attention") {
    items.push({
      value: "attention",
      label: "需重新授权",
      count: by.attention,
      dot: "logged_out",
      title: "开着却用不了：登录态掉了、凭证失效，或被上游拒绝",
    });
  }
  if (by.paused || view === "paused") {
    items.push({ value: "paused", label: "已暂停", count: by.paused, icon: "power", title: "暂停的号留在通道里，但不接请求" });
  }
  return items;
}

/**
 * 左上那颗点。失效 / 被拒是红，掉登录是琥珀；其余看最紧的那条用量（`worst`，已用百分比）。
 * 还没查过用量是空心圈；没有用量这回事的号（API Key、ZCode，`metered = false`）能用就是实心。
 */
export function deviceTone(
  a: Parameters<typeof deviceUsable>[0],
  worst: number | null | undefined,
  metered = true,
): RailTone {
  if (a.status === "dead" || deviceRejected(a)) return "bad";
  if (!deviceUsable(a)) return "warn";
  if (!metered) return "ok";
  if (worst == null) return "none";
  // 和条、数字同一套档（`usageTone`）：80% 起琥珀，用尽才红。
  return usageTone(worst);
}

/**
 * 卡上提示条那一句人话。后端给的是一句短中文（「Qoder 拒绝了这把登录态。」）就用它的头一句；
 * 一长串英文报错、内部代号不上卡，放到悬停里（`GatewayCard` 的 `problemDetail`）。
 */
export function deviceProblem(a: Parameters<typeof deviceUsable>[0] & Pick<DeviceAccount, "lastError">): string {
  if (deviceRejected(a)) return "上游拒绝了这个号";
  const said = a.lastError?.trim().split(/[\n。]/)[0]?.trim();
  if (said && /[\u4e00-\u9fff]/.test(said) && said.length <= 32) return said;
  if (a.status === "dead") return "凭证已失效";
  if (a.status === "active" && !deviceCanServe(a)) return "本机的凭证不在了";
  return "登录态已失效";
}

/** 已用百分比收进 0–100 的整数。 */
export function pct100(n: number): number {
  return Math.max(0, Math.min(100, Math.round(n)));
}

/** 额度窗口的说法，和 ChatGPT 的「5 小时 / 7 天」一致（`QuotaRows` 会把它画成窗口小标）。 */
export function windowLabel(periodType: string | null | undefined): string {
  if (periodType === "five_hour") return "5 小时";
  if (periodType === "monthly") return "30 天";
  return "7 天";
}

/** 「20 天前添加」「刚刚更新」。超过一个月 `timeAgo` 给的是日期，日期和后面的字之间补一个空格。 */
export function stampText(iso: string | null | undefined, verb: string): string | null {
  if (!iso) return null;
  const t = timeAgo(iso);
  if (t === "—") return null;
  return /\d$/.test(t) ? `${t} ${verb}` : `${t}${verb}`;
}

// ── 列表页的数据与动作 ─────────────────────────────────────────────────────

/** 抽屉、工具栏会用到的那几个后端动作。各平台的 `api` 对象都长这样。 */
export interface DeviceActionsApi {
  remove: (id: string) => Promise<void>;
  setEnabled: (id: string, enabled: boolean) => Promise<unknown>;
  setNote?: (id: string, note: string | null) => Promise<unknown>;
  /** 回的是改完之后的网关状态：「用这个」靠它说清网关有没有真换过去。 */
  setCurrent: (label: string) => Promise<GatewayStatus>;
  resetLane: () => Promise<GatewayStatus>;
  /** 有它的平台才有「刷新用量」。 */
  refreshQuota?: (id: string) => Promise<unknown>;
}

/** 添加弹窗交回来的结果：这次新进来的号（加之前、加之后各读一次列表做差），和「同时放入通道」那一行。 */
export interface DeviceAdded {
  ids: string[];
  /** 重新授权时没有这一行。 */
  pick: ChannelPick | null;
  reauth: boolean;
}

export interface DevicePageOptions {
  platform: GatewayChannelId;
  /** 平台名（「Kiro」「Grok Build」），toast、空态、通道提示里说给人听。 */
  title: string;
  list: () => Promise<DeviceAccount[]>;
  /** 每次重读列表时顺带做的事（Kiro 读本机 IDE 此刻登着哪个号）。会跟着轮询一起跑，别放贵的。 */
  also?: () => Promise<void>;
  /** 号的显示名，**同时是网关接力队里的键**。 */
  nameOf: (a: DeviceAccount) => string;
  /** 卡上画的那个名字（Qoder 先给邮箱）。toast、确认框里用它说「哪个号」。默认同 `nameOf`。 */
  titleOf?: (a: DeviceAccount) => string;
  api: DeviceActionsApi;
}

// 切页签回来先画上次的数据，不闪成骨架再跳出来。
const listCache = new Map<string, DeviceAccount[]>();
let statusCache: GatewayStatus | null = null;

export function useDevicePage(opts: DevicePageOptions) {
  const { platform, title, api } = opts;
  // 这几个函数页面可能每次渲染都新建一个：放进 ref，免得 `reload` 跟着变、effect 一直重跑。
  const fetchRef = useRef(opts.list);
  fetchRef.current = opts.list;
  const alsoRef = useRef(opts.also);
  alsoRef.current = opts.also;
  const nameRef = useRef(opts.nameOf);
  nameRef.current = opts.nameOf;
  const titleRef = useRef(opts.titleOf ?? opts.nameOf);
  titleRef.current = opts.titleOf ?? opts.nameOf;

  const [masked] = useEmailMask();
  const risk = useAccountRiskMap();
  const [accounts, setAccounts] = useState<DeviceAccount[] | null>(() => listCache.get(platform) ?? null);
  const [status, setStatusState] = useState<GatewayStatus | null>(() => statusCache);
  const [error, setError] = useState<unknown>(null);
  const [view, setView] = useState<DeviceView>("all");
  const [query, setQuery] = useState("");
  const [refreshing, setRefreshing] = useState<Set<string>>(() => new Set());
  const [bulk, setBulk] = useState(false);

  const setStatus = useCallback((st: GatewayStatus | null) => {
    if (st) statusCache = st;
    setStatusState(st);
  }, []);

  const reloadStatus = useCallback(async () => {
    // 网关状态只为拿通道和接力位置；读不到不该把账号列表一起拖倒。
    try {
      setStatus(await gateway.status());
    } catch {
      setStatus(null);
    }
  }, [setStatus]);

  const reload = useCallback(async () => {
    const [res] = await Promise.allSettled([fetchRef.current(), reloadStatus(), alsoRef.current?.()]);
    if (res.status === "fulfilled") {
      listCache.set(platform, res.value);
      // 拷一份再放：同一个数组原地改过再递回来时，下面的 useMemo 认不出变化。
      setAccounts([...res.value]);
      setError(null);
    } else {
      setError(res.reason);
      setAccounts((prev) => prev ?? []);
    }
  }, [platform, reloadStatus]);

  useEffect(() => {
    void reload();
  }, [reload]);

  // 别处动了网关（抽屉里放进 / 拿出通道、侧栏开关网关），卡上的通道小标跟着变。
  useEffect(() => onGatewayChanged(() => void reloadStatus()), [reloadStatus]);

  // 网关开着时接力状态和用量会随请求变，每 5 秒跟一次。只换数据，不回到骨架。
  useEffect(() => {
    if (!status?.running) return;
    const t = window.setInterval(() => void reload(), 5000);
    return () => window.clearInterval(t);
  }, [status?.running, reload]);

  const all = useMemo(() => accounts ?? [], [accounts]);

  const lanes = useMemo(() => {
    const m = new Map<string, GatewayCandidate>();
    for (const c of laneOf(status, platform).candidates) m.set(c.label.toLowerCase(), c);
    return m;
  }, [status, platform]);
  const laneFor = useCallback((a: DeviceAccount) => lanes.get(nameRef.current(a).toLowerCase()) ?? null, [lanes]);

  const searched = useMemo(() => all.filter((a) => deviceMatches(a, query, nameRef.current(a))), [all, query]);
  const shown = useMemo(() => (view === "all" ? searched : searched.filter((a) => deviceBucket(a) === view)), [searched, view]);
  const statusItems = useMemo(() => deviceStatusItems(searched, view), [searched, view]);
  const narrowed = query.trim() !== "" || view !== "all";
  const canRefresh = Boolean(api.refreshQuota);
  // 刷的是眼前这批：筛子 / 搜索下只动看得见、查得了的号（ZCode CodingPlan 同样支持只读余额查询）。
  const targets = useMemo(
    () => (canRefresh ? shown.filter((a) => deviceUsable(a) && (platform === "zcode" || !deviceIsApiKey(a))) : []),
    [shown, canRefresh, platform],
  );

  const who = (a: DeviceAccount) => shownEmail(titleRef.current(a), masked);

  function marking(id: string, on: boolean) {
    setRefreshing((prev) => {
      const next = new Set(prev);
      if (on) next.add(id);
      else next.delete(id);
      return next;
    });
  }

  async function refreshOne(a: DeviceAccount) {
    const refresh = api.refreshQuota;
    if (!refresh) return;
    marking(a.id, true);
    try {
      await refresh(a.id);
      await reload();
      toast.ok(`已刷新 ${who(a)} 的用量`);
    } catch (err) {
      toast.error("用量没刷成", { detail: err });
    } finally {
      marking(a.id, false);
    }
  }

  async function refreshShown() {
    const refresh = api.refreshQuota;
    const ids = targets.map((a) => a.id);
    if (!refresh || ids.length === 0) return;
    setBulk(true);
    setRefreshing(new Set(ids));
    const failed: unknown[] = [];
    // 三个一起：一个一个来几十个号要等很久，一下子全发又是几十个请求同时打上游。
    await eachLimit(ids, 3, async (id) => {
      try {
        await refresh(id);
      } catch (err) {
        failed.push(err);
      } finally {
        marking(id, false);
      }
    });
    setBulk(false);
    await reload();
    if (failed.length === 0) toast.ok(ids.length > 1 ? `已刷新 ${ids.length} 个账号的用量` : "已刷新用量");
    else toast.error(failed.length === ids.length ? "用量没刷成" : `${failed.length} 个账号的用量没刷成`, { detail: failed[0] });
  }

  async function resetLane() {
    try {
      setStatus(await api.resetLane());
      gatewayChanged();
      toast.ok("已重置接力状态");
    } catch (err) {
      toast.error("没能重置接力状态", { detail: err });
    }
  }

  /**
   * 抽屉里的动作（暂停 / 启用、备注）：做完重读，成败各一句 —— 抽屉那边不再报第二遍。
   * 失败不往外抛 —— 抽屉那边没有接，抛出去就成了没人管的 rejection。
   */
  async function run(fail: string, action: () => Promise<unknown>, ok?: string) {
    try {
      await action();
      await reload();
      if (ok) toast.ok(ok);
    } catch (err) {
      toast.error(fail, { detail: err });
    }
  }

  const toggle = (a: DeviceAccount, on: boolean) =>
    run(
      on ? `没能启用 ${who(a)}` : `没能暂停 ${who(a)}`,
      async () => {
        await api.setEnabled(a.id, on);
        gatewayChanged();
      },
      on ? `已启用 ${who(a)}` : `已暂停 ${who(a)}`,
    );

  const saveNote = (a: DeviceAccount, note: string | null) =>
    api.setNote ? run("备注没保存上", () => api.setNote!(a.id, note), note ? "已保存备注" : "已清空备注") : Promise.resolve();

  /**
   * 「用这个」：让网关在它所在的每条通道里先用它。号此刻接不了请求（冷却、额度到线）时网关不会
   * 真换过去 —— 照后端回来的状态说实话，不报一句假的「已改用」。
   */
  async function use(a: DeviceAccount) {
    try {
      const next = await api.setCurrent(nameRef.current(a));
      gatewayChanged();
      await reload();
      if (channelsOfAccount(next, platform, a.id).some((c) => isCurrentIn(c, a.id))) {
        toast.ok(`网关现在用 ${who(a)}`);
      } else {
        toast.info("网关这会儿还在用别的号", { detail: "它此刻接不了请求（冷却或额度到线），恢复后才会轮到它。" });
      }
    } catch (err) {
      toast.error("没能让网关改用它", { detail: err });
    }
  }

  /**
   * 删除：先确认（正被网关用着的多说一句后果），删完 toast、页签上的数跟着变。
   * 抽屉里的两步删除本身就是确认，传 `confirmed` 跳过这一问 —— 不然要点两回，在确认框里点取消抽屉还会关。
   * 失败时 toast 之后再抛出去：两步删除接得住，会停在「再试一次」而不是自己关掉。
   */
  async function remove(a: DeviceAccount, opts: { confirmed?: boolean } = {}): Promise<boolean> {
    const name = who(a);
    if (!opts.confirmed) {
      const current = laneFor(a)?.state.kind === "current";
      const ok = await confirm(
        `本机保存的凭证一起删除。${current ? "它正在被网关使用，进行中的对话会换号并丢上游缓存。" : ""}`,
        { title: `删除 ${name}？`, okLabel: "删除", danger: true },
      );
      if (!ok) return false;
    }
    try {
      await api.remove(a.id);
    } catch (err) {
      toast.error(`没能删除 ${name}`, { detail: err });
      throw err;
    }
    accountsChanged();
    // 号从它所在的通道里一起没了：别处（侧栏底座、通道页）跟着重读。
    gatewayChanged();
    toast.ok(`已删除 ${name}`);
    await reload();
    return true;
  }

  /** 抽屉里动了通道之后：卡上的通道小标跟着变，再告诉别处网关变了。 */
  async function statusChanged() {
    await reloadStatus();
    gatewayChanged();
  }

  /**
   * 设备抽屉（`DeviceDrawer`）要的那几样，动作都接在上面这些上：成败各一句 toast，抽屉那边不再报。
   * 删除不再弹确认框 —— 抽屉里的两步删除就是确认；删成了才关抽屉，失败照旧抛出去，两步删除停在
   * 「再试一次」，抽屉留着。
   */
  function drawerProps(
    a: DeviceAccount,
    ctx: {
      /** 号没有名字时拼显示名用的前缀，和卡片同一个。 */
      prefix: string;
      onClose: () => void;
      /** 关掉抽屉、打开「重新授权」那个添加弹窗。 */
      onRelogin: () => void;
    },
  ): DeviceDrawerBase {
    return {
      account: a,
      status,
      prefix: ctx.prefix,
      onClose: ctx.onClose,
      onRefresh: api.refreshQuota ? () => refreshOne(a) : undefined,
      onRelogin: ctx.onRelogin,
      onToggle: (on) => toggle(a, on),
      onUse: () => use(a),
      onNote: api.setNote ? (note) => saveNote(a, note) : undefined,
      onRemove: async () => {
        await remove(a, { confirmed: true });
        ctx.onClose();
      },
      onStatusChanged: statusChanged,
    };
  }

  /** 加好（或重新授权好）之后：重读、页签上的数、一句话，再按「同时放入通道」放进去。 */
  async function afterAdd({ ids, pick, reauth }: DeviceAdded) {
    await reload();
    accountsChanged();
    toast.ok(
      reauth && ids.length === 0
        ? "已重新授权"
        : ids.length > 1
          ? `已添加 ${ids.length} 个 ${title} 账号`
          : ids.length === 1
            ? `${title} 账号已添加`
            : `${title} 账号的凭证已更新`,
    );
    if (pick?.on && ids.length > 0) {
      // 放之前重读一次：放进已有通道是「整份换掉」它的通道集合，拿旧快照会把别处刚加的冲掉。
      const fresh = await gateway.status().catch(() => statusCache);
      await placeAndToast({ status: fresh, platform, accountIds: ids, target: pick.target, onChanged: reloadStatus });
    }
  }

  /** 卡片末行左边：它在哪几条通道里 + 专属节点与机器码风控标签。 */
  const chips = (a: DeviceAccount) => (
    <span className="prov-card-chips">
      <ChannelChips
        status={status}
        platform={platform}
        platformLabel={title}
        accountId={a.id}
        addable={a.enabled && deviceUsable(a)}
        onChanged={reloadStatus}
      />
      <AccountRiskBadges
        {...risk.getRiskInfo(platform, a.id, nameRef.current(a), a.email, a.label, a.accountRef)}
      />
    </span>
  );

  return {
    platform,
    title,
    masked,
    accounts,
    all,
    status,
    error,
    reload,
    reloadStatus,
    laneFor,
    view,
    setView,
    query,
    setQuery,
    shown,
    statusItems,
    narrowed,
    clearFilters: () => {
      setQuery("");
      setView("all");
    },
    canRefresh,
    targets,
    refreshing,
    bulk,
    refreshOne,
    refreshShown,
    resetLane,
    toggle,
    saveNote,
    use,
    remove,
    statusChanged,
    drawerProps,
    afterAdd,
    chips,
    who,
  };
}

export type DevicePage = ReturnType<typeof useDevicePage>;

// ── 列表页的骨架 ─────────────────────────────────────────────────────────

/**
 * 工具栏（状态胶囊 · 搜索 · 刷新用量 · 更多 · 添加账号）、通道提示、然后是骨架 / 空态 / 卡片网格。
 * 页头（平台页签）由 `AccountsPage` 画，这里从工具栏开始。
 */
export function DeviceList({
  page,
  emptyBody,
  cardHeight,
  onAdd,
  children,
}: {
  page: DevicePage;
  /** 空态那一句说明。六个平台同一个句式：「X 都行，凭证只存在这台电脑上，放进通道后……」。 */
  emptyBody: ReactNode;
  /** 一张卡大概多高。骨架照它画，加载完不跳。 */
  cardHeight: number;
  onAdd: () => void;
  children: (a: DeviceAccount) => ReactNode;
}) {
  const loaded = page.accounts !== null;
  // 没有号时整条工具栏都不画：空态里那枚「添加」就是这一页唯一的主键。
  const showBar = !loaded || page.all.length > 0;
  const more: MenuItem[] = [
    {
      label: "导出全部 JSON",
      hint: `导出当前 ${page.title} 账号为标准 JSON 文件`,
      icon: "export",
      disabled: page.all.length === 0,
      onSelect: () => void exportAccountsJson({ platform: page.platform, format: "nexus" }),
    },
    {
      label: "重置接力状态",
      hint: "清掉耗尽 / 冷却记录，号会重新参与接力",
      icon: "undo",
      sep: true,
      onSelect: () => void page.resetLane(),
    },
  ];

  return (
    <div className="acct-dev">
      {showBar ? (
        <AccountsToolbar<DeviceView>
          status={loaded ? { value: page.view, items: page.statusItems, onChange: page.setView } : undefined}
          search={{ value: page.query, onChange: page.setQuery, placeholder: "搜索名称、邮箱、备注" }}
          refresh={
            loaded && page.canRefresh
              ? {
                  busy: page.bulk,
                  onClick: () => void page.refreshShown(),
                  label: page.narrowed ? `刷新当前 ${page.targets.length} 个账号的用量` : "刷新用量",
                  disabled: page.targets.length === 0,
                }
              : undefined
          }
          more={loaded ? more : []}
          add={{ label: "添加账号", onClick: onAdd }}
        />
      ) : null}

      <ErrorNote error={page.error} onRetry={() => void page.reload()} />

      {!loaded ? (
        <SkeletonCards height={cardHeight} count={2} />
      ) : page.all.length === 0 ? (
        // 读失败时上面那条错误已经说了，别再补一句「还没有账号」：那是另一件事。
        page.error ? null : (
          <Empty
            title={`还没有 ${page.title} 账号`}
            action={
              <button type="button" className="btn btn-primary" onClick={onAdd}>
                <Icon name="plus" size={14} />
                添加 {page.title} 账号
              </button>
            }
          >
            {emptyBody}
          </Empty>
        )
      ) : page.shown.length === 0 ? (
        <Empty
          icon={null}
          title="没有对得上的账号"
          action={
            <button type="button" className="btn btn-sm" onClick={page.clearFilters}>
              清除筛选
            </button>
          }
        >
          换个关键词，或者放宽筛选。
        </Empty>
      ) : (
        <div className="accts">{page.shown.map(children)}</div>
      )}
    </div>
  );
}

// ── 卡片 ─────────────────────────────────────────────────────────────────

/** 六张卡都从页面拿这几样。 */
export interface DeviceCardBase {
  account: DeviceAccount;
  lane: GatewayCandidate | null;
  /** 末行左边的通道小标（`page.chips(a)`）。 */
  chips?: ReactNode;
  /** 抽屉正开着的那一张。 */
  highlighted?: boolean;
  refreshing?: boolean;
  onOpen?: () => void;
  onRefresh?: () => void;
  onRelogin?: () => void;
}

/** 用不了的号：上面那条提示已经说了为什么，这一块只说用量这头的后果。 */
const CANT_CHECK: GatewayEmptyState = { title: "查不到用量", hint: "重新授权后才查得到" };

/**
 * 一张设备类平台的卡。各平台只给「身」（`rows` / `customQuota` / `kv`）和头上那一枚小标，
 * 其余 —— 打码、点的颜色、正在用、暂停、掉登录提示、末行 —— 在这里统一。
 */
export function DeviceCard({
  account: a,
  lane,
  chips,
  highlighted,
  refreshing,
  onOpen,
  onRefresh,
  onRelogin,
  title,
  logo,
  plan,
  planClass,
  tag,
  rows,
  customQuota,
  kv,
  empty,
  worst,
  metered = true,
  meta,
  checkedAt,
  checkedVerb = "更新",
  problem,
  reloginLabel = "授权",
}: DeviceCardBase & {
  /** 身份（邮箱 / 名称）。按全局「隐藏邮箱」打码。 */
  title: string;
  logo: ReactNode;
  plan?: string | null;
  planClass?: string;
  /** 头上那一枚中性小标（地区、客户端在用、Argon 4）。暂停的号换成「已暂停」，至多一枚。 */
  tag?: ReactNode;
  rows?: GatewayQuotaRow[];
  customQuota?: ReactNode;
  kv?: ReactNode;
  /** 没有用量时那一块。不给就照状态说：能用是「还没查过」，用不了是「查不到」。 */
  empty?: GatewayEmptyState;
  /** 最紧那条的已用百分比，决定点的颜色。 */
  worst?: number | null;
  /** 有没有用量这回事。API Key、ZCode 没有：能用就是实心点，空着也不说「还没查过」。 */
  metered?: boolean;
  /** 末行左边、添加时间前面的那一句（账期、GCP 项目）。 */
  meta?: ReactNode;
  /** 用量是什么时候取的。 */
  checkedAt?: string | null;
  /** 取数时刻后面那个字：用量是「更新」，ZCode 只验凭证是「检查」。 */
  checkedVerb?: string;
  /** 掉登录时提示条那一句；不给按状态说。 */
  problem?: string;
  reloginLabel?: string;
}) {
  const [masked] = useEmailMask();
  const usable = deviceUsable(a);
  const hasBody = Boolean(rows?.length || customQuota || kv);
  const added = stampText(a.createdAt, "添加");
  // 还没查过：刷新键就在这张卡的右下角（平台没有刷新时就不指给人看）。
  const fallback: GatewayEmptyState = usable
    ? { title: "还没查过用量", hint: onRefresh ? "点右下角的刷新拉一次" : undefined }
    : CANT_CHECK;

  return (
    <GatewayCard
      logo={logo}
      title={shownEmail(title, masked)}
      plan={plan}
      planClass={planClass}
      badges={!a.enabled ? <span className="pill pill-quiet">已暂停</span> : tag}
      tone={deviceTone(a, worst, metered)}
      current={lane?.state.kind === "current"}
      currentLabel="正在用"
      dimmed={!a.enabled || !usable}
      highlighted={highlighted}
      rows={rows}
      customQuota={customQuota}
      kv={kv}
      emptyState={hasBody || !metered ? undefined : (empty ?? fallback)}
      spend={
        meta || added ? (
          <span className="qf-meta">
            {meta}
            {meta && added ? <i className="qf-sep">·</i> : null}
            {added ? <span className="qf-stamp">{added}</span> : null}
          </span>
        ) : undefined
      }
      stamp={stampText(checkedAt, checkedVerb)}
      problem={usable ? null : (problem ?? deviceProblem(a))}
      problemDetail={usable ? null : a.lastError}
      needsLogin={!usable}
      refreshing={refreshing}
      reloginLabel={reloginLabel}
      chips={chips}
      onOpen={onOpen}
      onRefresh={usable ? onRefresh : undefined}
      onRelogin={onRelogin}
    />
  );
}
