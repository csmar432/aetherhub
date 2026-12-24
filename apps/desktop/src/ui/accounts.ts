/**
 * 「我的账号」列表的筛选 / 搜索 / 排序。纯函数，页面只负责把结果画出来。
 *
 * 手里几十个号时，用户来这一页多半带着一个具体问题：「哪个还能用」「哪个余量最多」
 * 「哪个快重置了」。这些答案不该靠肉眼逐行比，所以排序按这几个问题来设。
 */
import type { Account, Availability } from "../ipc/types";
import { overallPercent, planGroup, usageTone, type PlanGroup } from "./usage";

/**
 * 一个号的**额度**状态：最紧的那个桶用到哪一档了（与卡片上额度条的配色同一套阈值）。
 *
 * 它只回答「还剩多少」。以前这里把凭证问题（失效 / 待登录）也折进「告警 / 已满」，
 * 结果一个 access 早就过期、但没刷过的号还顶着旧用量待在「正常」里 —— 用户想把
 * 「掉登录的」从「正常可用的」里排除掉，做不到。现在凭证归 `availability`（Rust 侧算好），
 * 额度归这里，两维各自筛，互不遮蔽。
 *
 * `unknown` 是「还没查过用量」：它不该混进「正常」里冒充一个已核实的号。
 */
export type QuotaState = "ok" | "warn" | "full" | "unknown";

export const QUOTA_LABEL: Record<QuotaState, string> = {
  ok: "额度充足",
  warn: "额度告警",
  full: "额度已满",
  unknown: "未查用量",
};

export const QUOTA_ORDER: QuotaState[] = ["ok", "warn", "full", "unknown"];

export function quotaState(a: Pick<Account, "usage">): QuotaState {
  const pct = overallPercent(a.usage);
  if (pct == null) return "unknown";
  // 和条、点同一套档（`usageTone`）：琥珀的号在「额度告警」里，红的（用尽）在「额度已满」里。
  const tone = usageTone(pct);
  return tone === "bad" ? "full" : tone;
}

export type QuotaFilter = "all" | QuotaState;

export function applyQuotaFilter<T extends Pick<Account, "usage">>(list: T[], filter: QuotaFilter): T[] {
  if (filter === "all") return list;
  return list.filter((a) => quotaState(a) === filter);
}

/* ── 可用性（此刻能不能用） ───────────────────────────────────────────────── */

/**
 * 分布条与主筛子走这一维。答案由 Rust 的 `Account::availability` 给，前端不再自己拼：
 * 以前卡片看 status、筛子看 hasRefresh + access 到期，两套口径打架。
 */
export type AvailFilter = "all" | Availability;

export const AVAIL_LABEL: Record<Availability, string> = {
  long_lived: "长期可用",
  ide_session: "IDE 会话",
  web_session: "网页会话",
  api_key: "仅 API Key",
  logged_out: "掉登录",
  dead: "已失效",
};

/** 从好到坏。分布条与图例按这个顺序画。 */
export const AVAIL_ORDER: Availability[] = [
  "long_lived",
  "ide_session",
  "web_session",
  "api_key",
  "logged_out",
  "dead",
];

export function applyAvailFilter<T extends Pick<Account, "availability">>(list: T[], filter: AvailFilter): T[] {
  if (filter === "all") return list;
  return list.filter((a) => a.availability === filter);
}

/* ── 按档筛选 ─────────────────────────────────────────────────────────────── */

/** `paid` = 除 Free / 未知之外的所有档：「把 Free 去掉」是最常下的一个筛子，不该让人逐档点。 */
export type PlanFilter = "all" | "paid" | PlanGroup;

export const PLAN_FILTER_LABEL: Record<PlanFilter, string> = {
  all: "全部档位",
  paid: "付费档",
  ultra: "Ultra",
  super: "Super",
  premium: "Premium",
  proplus: "Pro+",
  pro: "Pro",
  plus: "Plus",
  team: "Team",
  free: "Free",
  unknown: "未知",
};

/** 下拉里的固定顺序：从高到低，「未知」垫底 —— 和卡片徽章的配色同一套次序感。 */
export const PLAN_FILTER_ORDER: PlanGroup[] = [
  "ultra",
  "super",
  "premium",
  "proplus",
  "pro",
  "plus",
  "team",
  "free",
  "unknown",
];

/** 一个号归哪一档：用量里的 plan 优先，其次入库时记下的 membership —— 与卡片徽章同一口径。 */
export function accountPlanGroup(a: Account): PlanGroup {
  return planGroup(a.usage?.plan ?? a.membership ?? "");
}

export function isPaidPlan(g: PlanGroup): boolean {
  return g !== "free" && g !== "unknown";
}

export function applyPlanFilter(list: Account[], filter: PlanFilter): Account[] {
  if (filter === "all") return list;
  if (filter === "paid") return list.filter((a) => isPaidPlan(accountPlanGroup(a)));
  return list.filter((a) => accountPlanGroup(a) === filter);
}

/* ── 五个筛子一起下 ───────────────────────────────────────────────────────── */

/**
 * 列表上此刻生效的一整组筛子。五维互不相干，同时下。
 *
 * 「所在池」和「分组」给的是判定函数而不是枚举值：前者要查切号池 / 网关的名单（在 `usePools`
 * 里，不该拖进这个纯模块），后者的候选是用户自己起的标签名。
 */
export interface AccountFacets {
  avail: AvailFilter;
  quota: QuotaFilter;
  plan: PlanFilter;
  inPool: (a: Account) => boolean;
  hasTag: (a: Account) => boolean;
}

export type FacetDim = "avail" | "quota" | "plan" | "pool" | "tag";

/**
 * 下筛子。`except` 指定的那一维**跳过**，这是各个筛子上的计数要的形状。
 *
 * 计数必须是「点下去会剩几个」，否则筛了一轮之后顶上那排数字还是筛之前的底数，
 * 和眼前的列表对不上 —— 数字一旦对不上就再也没人信它。而自己那一维要跳过：
 * 把它也算上，选中一档后其余各档就全成 0，想换一档得先清筛，兜一圈。
 */
export function applyFacets(list: Account[], f: AccountFacets, except?: FacetDim): Account[] {
  let out = list;
  if (except !== "avail") out = applyAvailFilter(out, f.avail);
  if (except !== "quota") out = applyQuotaFilter(out, f.quota);
  if (except !== "plan") out = applyPlanFilter(out, f.plan);
  if (except !== "pool") out = out.filter(f.inPool);
  if (except !== "tag") out = out.filter(f.hasTag);
  return out;
}

/* ── 凭证 ─────────────────────────────────────────────────────────────────── */

/** 手上那把 access 还没过期（留 60 秒余量，与 Rust 侧 `session_expired` 同口径）。 */
export function hasLiveAccess(a: Pick<Account, "hasAccess" | "accessExpiresAt">, now = Date.now()): boolean {
  if (!a.hasAccess || !a.accessExpiresAt) return false;
  const at = Date.parse(a.accessExpiresAt);
  return Number.isFinite(at) && at > now + 60_000;
}

/** 只靠 session token（桌面 IDE 或网页会话）撑着、没有 refresh 的号。到期就得重新粘一份或转长期号。 */
export function sessionOnly(
  a: Pick<Account, "hasRefresh" | "hasAccess"> & Partial<Pick<Account, "availability">>,
): boolean {
  if (a.availability === "ide_session" || a.availability === "web_session") return true;
  return !a.hasRefresh && a.hasAccess;
}

export function isIdeSession(a: Pick<Account, "availability">): boolean {
  return a.availability === "ide_session";
}

export function isWebSession(a: Pick<Account, "availability">): boolean {
  return a.availability === "web_session";
}

/**
 * 能不能查用量。有 refresh 永远行；没 refresh 看 access 还活着没；再不行还有 crsr_，
 * 只能拉逐条花费，没有额度百分比。
 */
export function canQueryUsage(a: Account, now = Date.now()): boolean {
  return a.hasRefresh || hasLiveAccess(a, now) || a.hasApiKey;
}

/** cookie dashboard 那条路：账单、踢会话、按需、会话 cookie。crsr_ 走不通。 */
export function canUseDashboard(a: Account, now = Date.now()): boolean {
  return a.hasRefresh || hasLiveAccess(a, now);
}

/**
 * 这个号此刻能不能替网关出流量 —— 放进网关号池之前问的就是这一句。
 *
 * 掉登录、已失效的号放进去也只会被接力跳过；归档的号不进网关候选。仅会话、仅 Key 的号
 * 在有效期内都接得了请求，算能。
 */
export function canServeTraffic(a: Pick<Account, "availability" | "archivedAt">): boolean {
  return !a.archivedAt && a.availability !== "dead" && a.availability !== "logged_out";
}

/**
 * 四种排序。曾经还有「按状态」和「余量最多」，都撤了：状态那一维已经由分布条 + 额度筛子
 * 回答（筛出来比排出来直接）；「余量最多」按最紧的桶排，可卡上并排摆着三个桶的数字，
 * 排出来的第一名常常不是人眼看到的「最空的那张」，解释不清的排序不如没有。
 */
export type AccountSort = "added" | "reset" | "botReset" | "checked";

/**
 * 默认按**加入的先后**排，新加的在最上面。
 *
 * 这一条比它看起来重要：列表的顺序是用户的肌肉记忆，「顶上那个是我刚加的号」这种
 * 认知一旦被打乱，每次回到这一页都得重新找。而其余几种排序的依据（重置时刻、检查时间）
 * **都会被一次刷新用量改写** —— 那意味着点一下刷新，整列就重排了。
 * 所以它们只作为可选项，默认永远是那个不会动的。
 */
export const DEFAULT_SORT: AccountSort = "added";

export const SORT_LABEL: Record<AccountSort, string> = {
  added: "添加时间 · 新→旧",
  reset: "月账期最快重置",
  botReset: "Bot 最快重置",
  checked: "最近查过",
};

/** 邮箱、备注、标签都搜；大小写不敏感。空串匹配一切。 */
export function matchesQuery(a: Account, query: string): boolean {
  const q = query.trim().toLowerCase();
  if (!q) return true;
  if (a.email.toLowerCase().includes(q)) return true;
  if ((a.note ?? "").toLowerCase().includes(q)) return true;
  return a.tags.some((t) => t.toLowerCase().includes(q));
}

/**
 * 排序。
 *
 * - 添加时间：新加的在前。同一秒入库的一批（批量导入）按 `seq`（rowid）倒排，等于导入清单
 *   的逆序；**刷新用量不改任何一项**，这正是它当默认的理由。
 * - 月账期最快重置：`cycleEnd` 越近越靠前；不知道的排最后。**只看月账期，不看「最紧的桶」**：
 *   以前按最紧的桶的重置时刻排，可 Bot 桶按周、其余按月，一个号最紧的是 Bot、另一个最紧的是 API，
 *   两个号就在拿周和月比 —— 卡上写着「月账期 20 天后重置」的排到了「3 天后」的前面，看着就是排错了。
 * - Bot 最快重置：**只看 Bot 周额**那一个桶。它按周重置、跟月账期分开计量，
 *   「哪个号的 Bot 快回来了」是个独立的问题，所以单独一档。
 * - 最近查过：lastCheckedAt 越新越靠前；没查过的排最后。
 *
 * 同分时按 `seq` 再按 id 兜底，**不按后端给的顺序**，保证同一批数据无论怎么来结果都一样。
 */
export function sortAccounts(list: Account[], by: AccountSort, now = Date.now()): Account[] {
  const keyed = list.map((a) => ({ a, k: sortKey(a, by, now) }));
  keyed.sort((x, y) => {
    // 失效的号在「重置 / 查过」里垫底：它的额度再快回来也用不上，摆在头一个是误导。
    // 但「添加时间」里不挪 —— 那一档承诺的就是顺序不变，一个号今天失效了也不该换位置。
    if (by !== "added") {
      const dx = deadRank(x.a) - deadRank(y.a);
      if (dx !== 0) return dx;
    }
    if (x.k !== y.k) return x.k - y.k;
    if (x.a.seq !== y.a.seq) return y.a.seq - x.a.seq;
    return x.a.id < y.a.id ? -1 : x.a.id > y.a.id ? 1 : 0;
  });
  return keyed.map((k) => k.a);
}

function deadRank(a: Account): number {
  return a.availability === "dead" ? 1 : 0;
}

/** 越小越靠前。`Infinity` 表示「没有这项数据」，自然沉底。 */
function sortKey(a: Account, by: AccountSort, now: number): number {
  switch (by) {
    case "added": {
      const t = Date.parse(a.createdAt);
      return Number.isFinite(t) ? -t : Number.POSITIVE_INFINITY;
    }
    case "reset": {
      const at = a.usage?.cycleEnd;
      if (at == null || !Number.isFinite(at)) return Number.POSITIVE_INFINITY;
      // 已经过了重置点的（用量数据旧了），视为「现在就是新的」，排最前 —— 卡上也写着「已重置」。
      return Math.max(0, at - now);
    }
    case "botReset": {
      // 没有 Bot 通道、或没拿到重置时刻的沉底：它们回答不了「Bot 什么时候回来」。
      const at = a.usage?.bot?.resetAt;
      if (at == null || !Number.isFinite(at)) return Number.POSITIVE_INFINITY;
      return Math.max(0, at - now);
    }
    case "checked": {
      const t = a.lastCheckedAt ? Date.parse(a.lastCheckedAt) : Number.NaN;
      return Number.isFinite(t) ? -t : Number.POSITIVE_INFINITY;
    }
  }
}

export interface AccountSummary {
  total: number;
  /** 各种可用性的数量。相加必然等于 total —— 顶部那条分布条就是照它画的。 */
  by: Record<Availability, number>;
  /** 各种额度状态的数量，给「额度」筛子的计数用。 */
  quota: Record<QuotaState, number>;
  /** 此刻能刷用量的号（有 refresh、还活着的 session，或 crsr_ API Key）。 */
  refreshable: number;
}

export function summarize(list: Account[]): AccountSummary {
  const by: Record<Availability, number> = {
    long_lived: 0,
    ide_session: 0,
    web_session: 0,
    api_key: 0,
    logged_out: 0,
    dead: 0,
  };
  const quota: Record<QuotaState, number> = { ok: 0, warn: 0, full: 0, unknown: 0 };
  let refreshable = 0;
  for (const a of list) {
    by[a.availability] += 1;
    quota[quotaState(a)] += 1;
    if (canQueryUsage(a)) refreshable += 1;
  }
  return { total: list.length, by, quota, refreshable };
}
