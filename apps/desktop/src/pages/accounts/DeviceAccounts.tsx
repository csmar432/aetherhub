/**
 * 账号 · Kiro / ZCode / Qoder / Claude —— 「号只喂本机网关」的平台共用这一页。
 * Antigravity 另有一页（多一个本机客户端切号），但列表、卡片、添加弹窗和这里是同一套。
 *
 * 和 ChatGPT 页签同一套心智（号只喂本机网关、凭证不进前端、接力状态来自网关）。列表那一套 ——
 * 工具栏、状态三档、卡片骨架、动作的反馈 —— 写在 `DeviceListParts`，几个平台共用；这里只剩
 * 各平台的说法（`Spec`）、卡片 / 抽屉的分派，和怎么把号弄进来：
 *
 * - Kiro 走 OIDC **设备码**（AWS Builder ID）或 Google / GitHub 社交登录（回调是 `kiro://`，没弹回来时贴地址）。
 * - Claude / Antigravity 走 PKCE：本机回调口在听时同意后自动完成，口被占了再贴回调地址。
 * - ZCode **没有授权登录**：官方客户端登录后把凭证写在本机一个加密 JSON 里，
 *   用户在那边登录一次，这里直接读。`spec.api.loginStart` 缺席就是这个意思，
 *   「授权登录」页签会整个消失。
 * - Qoder 只有「粘贴」：一把 Personal Access Token。
 */
import { useCallback, useEffect, useRef, useState, type ReactNode } from "react";
import {
  accounts as accountsApi,
  antigravity,
  claude,
  gateway,
  kiro,
  onAntigravityLogin,
  onClaudeLogin,
  onKiroLogin,
  onWebviewLoginUpdate,
  qoder,
  zcode,
} from "../../ipc/api";
import type {
  DailyActionLedgerEntry,
  DeviceAccount,
  DeviceLoginHandle,
  DeviceLoginState,
  GatewayChannelId,
  GatewayStatus,
} from "../../ipc/types";
import type { Route } from "../../shell/nav";
import { Banner, CopyButton, Icon, Modal, Spinner } from "../../ui/primitives";
import { Segmented } from "../../ui/Segmented";
import { toast } from "../../ui/toast";
import { ChannelPickRow, initialChannelPick, type ChannelPick } from "./ChannelChips";
import { loadAutoPlace, saveAutoPlace } from "./channelPlacement";
import { ClaudeAccountCard } from "./ClaudeAccountCard";
import { ClaudeDrawer } from "./ClaudeDrawer";
import { DeviceList, useDevicePage, type DeviceAdded, type DeviceCardBase } from "./DeviceListParts";
import { KiroAccountCard } from "./KiroAccountCard";
import { KiroDrawer } from "./KiroDrawer";
import { qoderTitle } from "./qoder";
import { QoderAccountCard } from "./QoderAccountCard";
import { QoderDrawer } from "./QoderDrawer";
import { ZcodeAccountCard } from "./ZcodeAccountCard";
import { ZcodeDrawer } from "./ZcodeDrawer";
import {
  applyIsolationBatch,
  DEFAULT_RISK_PRESELECT,
  RiskPreselectRow,
  useAccountRiskMap,
  type RiskPreselectValue,
} from "./RiskPreselectRow";
import "./acct-device.css";

type ImportRiskOpts = { proxyNodeId?: string | null; autoPinMachineId?: boolean };

type DeviceApi = {
  list: () => Promise<DeviceAccount[]>;
  /** 走设备码授权的平台才有。缺席时「授权登录」页签不出现（ZCode）。 */
  loginStart?: (
    note?: string,
    opts?: { proxyNodeId?: string | null; openBrowser?: boolean },
  ) => Promise<DeviceLoginHandle>;
  loginCancel?: (sessionId: string) => Promise<void>;
  /**
   * 从本机装着的那个客户端导入（Kiro IDE / Claude Code / Antigravity / ZCode 桌面端）。
   *
   * 回值只用来认「一个号都没进来」：进来了哪几个，弹窗在导入前后各读一次列表做差。
   * ZCode 一次能带回好几个号，所以不限定成单个。
   */
  importLocal?: (opts?: ImportRiskOpts) => Promise<unknown>;
  importText: (
    text: string,
    note?: string,
    backend?: string,
    opts?: ImportRiskOpts,
  ) => Promise<unknown>;
  remove: (id: string) => Promise<void>;
  setEnabled: (id: string, enabled: boolean) => Promise<DeviceAccount>;
  setNote?: (id: string, note: string | null) => Promise<DeviceAccount>;
  setCurrent: (label: string) => Promise<GatewayStatus>;
  resetLane: () => Promise<GatewayStatus>;
  /** 有它才有「刷新用量」（ZCode 没有可查的用量）。 */
  refreshQuota?: (id: string) => Promise<DeviceAccount>;
  setMediaOverride?: (id: string, value: boolean | null) => Promise<DeviceAccount>;
};

interface Spec {
  id: GatewayChannelId;
  title: string;
  /** 空态那一句。几个平台同一个句式：「X 都行，凭证只存在这台电脑上，放进通道后……」。 */
  emptyBody: string;
  addSubtitle: string;
  oauthHint: string;
  waitingHint: string;
  cliTab: string;
  cliHint: ReactNode;
  pastePlaceholder: string;
  /** 粘贴时要先选一边（Qoder 国际 / 国内）。没有就不出。 */
  pasteBackends?: { id: string; label: string }[];
  labelPrefix: string;
  api: DeviceApi;
  /** 设备码授权的进度事件。和 `api.loginStart` 同进同退。 */
  listen?: (cb: (s: DeviceLoginState) => void) => Promise<() => void>;
  /**
   * PKCE 授权：先打开授权页。本机回调口在听时同意后自动完成；
   * 口被占了再把地址栏贴回来。和设备码二选一。
   * 返回的地址由弹窗自己打开；取消时调 `api.loginCancel`。
   */
  prepareOauth?: (
    note?: string,
    proxyNodeId?: string | null,
  ) => Promise<{
    authorizeUrl: string;
    loginId?: string;
    callbackListening?: boolean;
  }>;
  /** PKCE 授权进度事件（Claude / Antigravity）。 */
  listenPkce?: (cb: (st: any) => void) => Promise<() => void>;
  /** 本机那个客户端在不在。给了就在「从本机导入」页签上先说清楚，
   * 而不是让用户点一下再吃一个「读不到文件」。
   */
  probeLocal?: () => Promise<{ present: boolean; path: string; also?: string | null }>;
  /** 授权渠道列表（例如 Kiro 支持 Google、GitHub、AWS Builder ID）。 */
  oauthProviders?: { id: string; label: string; desc?: string }[];
  /** PKCE 回调落在本机哪个口、跳转后的地址长什么样。口被占时提示里要写对。 */
  callbackPort?: number;
  callbackExample?: string;
}

/** 空态那一句的后半截，各平台一字不差。 */
const EMPTY_TAIL = "凭证只存在这台电脑上，放进通道后接入里的客户端就能用它。";

const KIRO: Spec = {
  id: "kiro",
  title: "Kiro",
  emptyBody: `Google、GitHub 或 AWS Builder ID 登录的 Kiro 订阅都行，${EMPTY_TAIL}`,
  // 副标题说「能从哪进来」，渠道下面那行说「哪个渠道对应哪种订阅」，这一句只说「点了之后会发生什么」。
  addSubtitle: "用 Google、GitHub 或 AWS Builder ID 登录，也可以导入本机 Kiro IDE 的登录态。凭证只存在这台电脑上。",
  oauthHint:
    "GitHub 与 AWS Builder ID 将在内置隔离代理窗口打开（自动拦截 kiro:// 回调并走所选节点）；Google 授权受 Google 安全策略限制，将自动在系统无痕浏览器打开防串号。",
  waitingHint: "在隔离窗口里输入这串码，用 AWS Builder ID 登录并同意。",
  cliTab: "从本机 Kiro IDE",
  cliHint: (
    <>
      读取 <code className="mono">~/.aws/sso/cache/kiro-auth-token.json</code>，也就是 Kiro IDE 留下的登录态。文件不动，只把凭证收进 AetherHub。
    </>
  ),
  pastePlaceholder:
    "五种写法都认：\n· kiro://kiro.kiroAgent/authenticate-success?code=… 重定向链接\n· kiro-auth-token.json 的原文\n· sub2api 导出的 accounts JSON\n· CLIProxyAPI 的 JSON\n· access_token----refresh_token",
  labelPrefix: "kiro",
  api: {
    list: kiro.list,
    loginStart: kiro.loginStart,
    loginCancel: kiro.loginCancel,
    importLocal: (opts) => kiro.importLocal(opts),
    importText: (text, note, _backend, opts) => kiro.importText(text, note, opts),
    refreshQuota: kiro.refreshQuota,
    remove: kiro.remove,
    setEnabled: kiro.setEnabled,
    setNote: kiro.setNote,
    setCurrent: kiro.setCurrent,
    resetLane: kiro.resetLane,
  },
  listen: onKiroLogin,
  oauthProviders: [
    { id: "Google", label: "Google", desc: "Kiro 官网的 Pro+、Pro、Power 等个人付费订阅，本机不用装 Kiro。" },
    { id: "Github", label: "GitHub", desc: "通过 GitHub 绑定的 Kiro 个人付费订阅，本机不用装 Kiro。" },
    { id: "builder-id", label: "AWS Builder ID", desc: "只有 Free 免费额度，50 次请求。" },
  ],
};

const ZCODE: Spec = {
  id: "zcode",
  title: "ZCode",
  emptyBody: `在官方 ZCode 客户端登录一次就能导入，${EMPTY_TAIL}`,
  addSubtitle:
    "ZCode 没有单独的授权流程：在官方客户端里登录一次，这里直接读它留下的凭证。也可以自己贴一把 API key。",
  // 没有 loginStart，这两条用不上，但 Spec 要求非空。
  oauthHint: "",
  waitingHint: "",
  cliTab: "从本机 ZCode 客户端",
  cliHint: (
    <>
      读取 <code className="mono">~/.zcode/v2/credentials.json</code>，也就是官方客户端登录后留下的态。文件不动，只把凭证收进 AetherHub。一次会把里面所有套餐都收进来——个人版、团队版各算一个号，额度是分开的。
      <br />
      这个文件的加密密钥绑了本机用户名与主目录，<strong>不能从别的电脑拷过来</strong>。
    </>
  ),
  pastePlaceholder:
    "支持多行批量导入或 JSON 数组，每行一条 Key / 备注----Key：\n· 一行 {apiKeyId}.{apiKeySecret}（或 备注----{apiKeyId}.{apiKeySecret}）\n· 多条组成的 JSON 数组 / 一整份 credentials.json 原文\n· 体验套餐的 JWT",
  pasteBackends: [
    { id: "zai", label: "Z.AI 国际" },
    { id: "bigmodel", label: "智谱国内" },
  ],
  labelPrefix: "zcode",
  api: {
    list: zcode.list,
    importLocal: (opts) => zcode.importLocal(undefined, opts),
    importText: (text, note, backend, opts) => zcode.importText(text, note, backend, opts),
    refreshQuota: async (id: string) => {
      const rep = await gateway.keepaliveRunDailyNow("zcode", "credits_sync", id);
      const entry = rep.entries.find((e) => e.accountId === id) ?? rep.entries[0];
      if (rep.failed > 0 || (rep.done === 0 && rep.alreadyDone === 0)) {
        throw new Error(entry?.summary || "ZCode 额度同步失败");
      }
      const refreshed = (await zcode.list()).find((a) => a.id === id);
      if (refreshed) return refreshed;
      throw new Error("未找到刷新后的 ZCode 账号");
    },
    remove: zcode.remove,
    setEnabled: zcode.setEnabled,
    setNote: zcode.setNote,
    setCurrent: zcode.setCurrent,
    resetLane: zcode.resetLane,
  },
  probeLocal: zcode.probeClient,
};

const QODER: Spec = {
  id: "qoder",
  title: "Qoder",
  emptyBody: `贴一把 Qoder 的 Personal Access Token 就行，${EMPTY_TAIL}`,
  addSubtitle: "在 Qoder 的集成页创建一把 Personal Access Token。国际版和国内版要分开贴，各算一个号。",
  oauthHint: "",
  waitingHint: "",
  cliTab: "",
  cliHint: null,
  pastePlaceholder: "一行一把 Personal Access Token。\n某一行想换边，写成 cn pt-… 或 global pt-…",
  pasteBackends: [
    { id: "global", label: "国际版" },
    { id: "cn", label: "国内版" },
  ],
  labelPrefix: "qoder",
  api: {
    list: qoder.list,
    importText: (text, note, backend, opts) =>
      qoder.importText(text, note, backend, opts?.proxyNodeId, opts?.autoPinMachineId),
    refreshQuota: qoder.refreshQuota,
    remove: qoder.remove,
    setEnabled: qoder.setEnabled,
    setNote: qoder.setNote,
    setCurrent: qoder.setCurrent,
    resetLane: qoder.resetLane,
  },
};

const CLAUDE: Spec = {
  id: "claude",
  title: "Claude",
  emptyBody: `Claude Pro / Max / Team 订阅或一把 Console API Key 都行，${EMPTY_TAIL}`,
  addSubtitle: "Pro / Max 走 Claude 的授权页；也可以导入本机 Claude Code 的凭证、setup-token，或贴一把 Console API Key。",
  oauthHint:
    "默认在内置隔离代理窗口打开 Claude 授权页（独立 Cookie + 所选节点），同意后自动捕获回调并入库；也可切换系统无痕浏览器打开。",
  waitingHint: "隔离授权窗口已打开。同意之后会自动捕获回调并完成入库。",
  cliTab: "从本机 Claude Code",
  cliHint: (
    <>
      读取 <code className="mono">~/.claude/.credentials.json</code>。macOS 上如果 token 只在钥匙串「Claude Code-credentials」里，导入时会再读那里，可能会弹一次钥匙串确认。文件和钥匙串都不动，只把凭证收进 AetherHub。
    </>
  ),
  pastePlaceholder:
    "这几种都认：\n· 授权完成后地址栏里的整段地址\n· ~/.claude/.credentials.json 的原文\n· claude setup-token 打出来的 sk-ant-oat…\n· Console 的 sk-ant-api…",
  labelPrefix: "claude",
  api: {
    list: claude.list,
    loginCancel: claude.loginCancel,
    importLocal: (opts) => claude.importLocal(undefined, opts),
    importText: (text, note, _backend, opts) =>
      claude.importText(text, note, opts?.proxyNodeId, opts?.autoPinMachineId),
    refreshQuota: claude.refreshQuota,
    remove: claude.remove,
    setEnabled: claude.setEnabled,
    setNote: claude.setNote,
    setCurrent: claude.setCurrent,
    resetLane: claude.resetLane,
  },
  prepareOauth: (note, proxyNodeId) => claude.loginStart(note, proxyNodeId),
  listenPkce: onClaudeLogin,
  callbackPort: 54545,
  callbackExample: "http://localhost:54545/callback?code=…&state=…",
  probeLocal: claude.probeLocal,
};

/** Antigravity 的说法。列表页在 `AntigravityAccounts`，这里给它的添加弹窗用。 */
export const ANTIGRAVITY: Spec = {
  id: "antigravity",
  title: "Antigravity",
  emptyBody: `用 Google 账号授权一次就行，${EMPTY_TAIL}`,
  addSubtitle: "在系统无痕浏览器用 Google 账号授权（防多号 Cookie 串号）；也可导入本机 Antigravity 登录态或粘贴凭证。",
  oauthHint:
    "因 Google OAuth 禁止内置 WebView 登录（403 disallowed_useragent），将自动通过系统无痕浏览器打开授权页防多号串号；令牌兑换会走下方所选代理节点。",
  waitingHint: "系统无痕浏览器已打开。用 Google 账号同意后会自动回到这里。",
  cliTab: "从本机 Antigravity",
  cliHint: (
    <>
      读取本机 Antigravity 的登录：macOS 钥匙串，或 <code className="mono">~/.gemini</code> 下的配置。原处不动，只把凭证收进 AetherHub。
    </>
  ),
  pastePlaceholder:
    "支持多行批量导入与 JSON 数组（多号池一次导入）：\n· 多行 1//… Google refresh token（每行一条，支持 备注----1//…）\n· 带 refresh_token / access_token 的单个 JSON 或 JSON 数组\n· 授权完成后地址栏里的回调地址 http://localhost:51121/oauth-callback?code=…",
  labelPrefix: "agy",
  api: {
    list: antigravity.list,
    loginCancel: antigravity.loginCancel,
    importLocal: (opts) => antigravity.importLocal(undefined, opts),
    importText: (text, note, _backend, opts) => antigravity.importText(text, note, opts),
    refreshQuota: antigravity.refreshQuota,
    remove: antigravity.remove,
    setEnabled: antigravity.setEnabled,
    setNote: antigravity.setNote,
    setCurrent: antigravity.setCurrent,
    resetLane: antigravity.resetLane,
  },
  prepareOauth: (note, proxyNodeId) => antigravity.loginStart(note, proxyNodeId),
  listenPkce: onAntigravityLogin,
  callbackPort: 51121,
  callbackExample: "http://localhost:51121/oauth-callback?code=…&state=…",
  probeLocal: antigravity.probeLocal,
};

export function ClaudeAccounts({ tabs, onGo }: { tabs?: ReactNode; onGo: (r: Route) => void }) {
  return <DeviceAccounts spec={CLAUDE} tabs={tabs} onGo={onGo} />;
}

export function QoderAccounts({ tabs, onGo }: { tabs?: ReactNode; onGo: (r: Route) => void }) {
  return <DeviceAccounts spec={QODER} tabs={tabs} onGo={onGo} />;
}

export function ZcodeAccounts({ tabs, onGo }: { tabs?: ReactNode; onGo: (r: Route) => void }) {
  return <DeviceAccounts spec={ZCODE} tabs={tabs} onGo={onGo} />;
}

export function KiroAccounts({ tabs, onGo }: { tabs?: ReactNode; onGo: (r: Route) => void }) {
  return <DeviceAccounts spec={KIRO} tabs={tabs} onGo={onGo} />;
}

/**
 * 号的显示名，**同时是网关接力队里的键**。
 *
 * 后端给了 `label` 就用它——ZCode 一个邮箱下有个人版 / 团队版 / 体验套餐三条号，
 * 光看邮箱三条长得一模一样，键就撞了。所以那边的名字由 Rust 拼好送来，前端不再推导。
 */
function labelOf(a: Pick<DeviceAccount, "email" | "accountRef" | "label">, prefix: string): string {
  const given = a.label?.trim();
  if (given) return given;
  const email = a.email?.trim();
  return email ? email : `${prefix}…${a.accountRef.slice(-6)}`;
}

/** 打开页面时要不要再问一次 Qoder。没有快照，或快照超过一刻钟。 */
function qoderUsageStale(a: DeviceAccount, now = Date.now()): boolean {
  const checked = a.qoderUsage?.checkedAt;
  if (!checked) return true;
  const t = Date.parse(checked);
  return !Number.isFinite(t) || now - t > 15 * 60_000;
}

/** 从 ZCode 账号对象或每日账本中提取实时余额文本。 */
function zcodeBalanceOf(
  a: DeviceAccount,
  ledger: DailyActionLedgerEntry[],
): { balance: string | null; summary: string | null } {
  const ext = a as DeviceAccount & {
    balanceText?: string | null;
    creditsAfter?: string | number | null;
    zcodeUsage?: {
      balanceText?: string | null;
      balance?: number | string | null;
      currency?: string | null;
      remaining?: number | string | null;
      summary?: string | null;
    } | null;
  };
  if (ext.balanceText?.trim()) return { balance: ext.balanceText.trim(), summary: null };
  if (ext.creditsAfter != null && String(ext.creditsAfter).trim()) {
    return { balance: String(ext.creditsAfter).trim(), summary: null };
  }
  if (ext.zcodeUsage) {
    const u = ext.zcodeUsage;
    if (u.balanceText?.trim()) return { balance: u.balanceText.trim(), summary: u.summary?.trim() ?? null };
    if (u.balance != null && String(u.balance).trim()) {
      const sym = u.currency === "USD" ? "$" : u.currency === "CNY" ? "¥" : "";
      return { balance: `${sym}${u.balance}`, summary: u.summary?.trim() ?? null };
    }
    if (u.remaining != null && String(u.remaining).trim()) {
      return { balance: `剩余 ${u.remaining}`, summary: u.summary?.trim() ?? null };
    }
    if (u.summary?.trim()) return { balance: null, summary: u.summary.trim() };
  }
  const aid = a.id.trim().toLowerCase();
  const alabel = (a.label || a.email || "").trim().toLowerCase();
  const matched = ledger.filter((e) => {
    const eid = e.accountId.trim().toLowerCase();
    const el = e.accountLabel.trim().toLowerCase();
    return eid === aid || (alabel !== "" && (eid === alabel || el === alabel));
  });
  for (const e of matched) {
    const raw = (e as DailyActionLedgerEntry & { creditsAfter?: string | number | null }).creditsAfter;
    const bal = (raw != null && String(raw).trim() ? String(raw).trim() : null) ?? e.balanceText?.trim() ?? null;
    if (bal) return { balance: bal, summary: e.summary?.trim() || null };
  }
  return { balance: null, summary: matched.find((e) => e.summary?.trim())?.summary?.trim() ?? null };
}

/** 一张卡多高（量过：带末行通道小标的那种）。骨架照它画，加载完不跳。 */
const CARD_HEIGHT: Record<string, number> = { kiro: 186, zcode: 161, qoder: 186, claude: 186 };

function DeviceAccounts({ spec }: { spec: Spec; tabs?: ReactNode; onGo: (r: Route) => void }) {
  const [kiroActiveId, setKiroActiveId] = useState<string | null>(null);
  const [zcodeLedger, setZcodeLedger] = useState<DailyActionLedgerEntry[]>([]);
  const page = useDevicePage({
    platform: spec.id,
    title: spec.title,
    list: spec.api.list,
    // Kiro：本机 IDE 此刻登着哪个号；ZCode：同步最新额度账本。
    also:
      spec.id === "kiro"
        ? async () => {
            try {
              setKiroActiveId((await kiro.activeClient())?.accountId ?? null);
            } catch {
              /* 读不到就当 IDE 没登着这里的号，卡上不标。 */
            }
          }
        : spec.id === "zcode"
          ? async () => {
              try {
                setZcodeLedger(await gateway.keepaliveDailyLedger("zcode"));
              } catch {
                /* 读不到账本不影响主列表。 */
              }
            }
          : undefined,
    nameOf: (a) => labelOf(a, spec.labelPrefix),
    titleOf: spec.id === "qoder" ? qoderTitle : undefined,
    api: spec.api,
  });
  const [selectedId, setSelectedId] = useState<string | null>(null);
  /** 添加弹窗。`reauth`：从卡上 / 抽屉里的「授权」打开的；`reauthAccount` 用于预填该号绑定的代理节点。 */
  const [adding, setAdding] = useState<{ reauth: boolean; reauthAccount?: DeviceAccount | null } | null>(null);
  /** 打开 Qoder 页时，缺快照或超过一刻钟的号静默问一次。每个挂载只问一轮。 */
  const usageWarmed = useRef(false);
  const alive = useRef(true);
  useEffect(
    () => () => {
      alive.current = false;
    },
    [],
  );

  const { accounts, reload } = page;
  useEffect(() => {
    if (spec.id !== "qoder" || usageWarmed.current || accounts === null || !spec.api.refreshQuota) return;
    if (accounts.length === 0) return;
    usageWarmed.current = true;
    const due = accounts.filter((a) => a.status === "active" && a.hasToken && qoderUsageStale(a));
    if (due.length === 0) return;
    const refresh = spec.api.refreshQuota;
    void (async () => {
      for (const a of due) {
        if (!alive.current) return;
        try {
          await refresh(a.id);
        } catch {
          /* 失败记在账号的 lastError 上，列表照常能看。 */
        }
      }
      if (alive.current) await reload();
    })();
  }, [accounts, spec.id, spec.api, reload]);

  const selected = page.all.find((a) => a.id === selectedId) ?? null;
  const openAdd = (reauth: boolean, reauthAccount?: DeviceAccount | null) =>
    setAdding({ reauth, reauthAccount: reauthAccount ?? null });
  const relogin = (account?: DeviceAccount | null) => {
    setSelectedId(null);
    openAdd(true, account ?? selected);
  };

  function card(a: DeviceAccount) {
    const base: DeviceCardBase = {
      account: a,
      lane: page.laneFor(a),
      chips: page.chips(a),
      highlighted: a.id === selectedId,
      refreshing: page.refreshing.has(a.id),
      onOpen: () => setSelectedId(a.id),
      onRefresh: spec.api.refreshQuota ? () => void page.refreshOne(a) : undefined,
      onRelogin: () => openAdd(true, a),
    };
    switch (spec.id) {
      case "kiro":
        return <KiroAccountCard key={a.id} {...base} prefix={spec.labelPrefix} isClientActive={kiroActiveId === a.id} />;
      case "zcode": {
        const zInfo = zcodeBalanceOf(a, zcodeLedger);
        const zRefreshing = page.refreshing.has(a.id);
        return (
          <ZcodeAccountCard
            key={a.id}
            {...base}
            chips={
              <span className="prov-card-chips">
                {base.chips}
                <span
                  className={`prov-risk-chip${zInfo.balance ? " is-daily" : ""}`}
                  title={zInfo.summary || (zInfo.balance ? `ZCode 实时余额：${zInfo.balance}` : "点击「刷新额度」查询实时计费余额")}
                >
                  {zInfo.balance ? `额度：${zInfo.balance}` : "额度：未检测"}
                </span>
                <button
                  type="button"
                  className="ti-key is-sm"
                  style={{ height: 20, padding: "0 7px", fontSize: 10.5, gap: 4 }}
                  disabled={zRefreshing || !a.enabled}
                  title={a.enabled ? "刷新该 ZCode 账号的实时计费余额" : "账号已暂停"}
                  onClick={(e) => {
                    e.stopPropagation();
                    void page.refreshOne(a);
                  }}
                >
                  <Icon name="refresh" size={10} className={zRefreshing ? "is-spinning" : undefined} />
                  <span>{zRefreshing ? "刷新中" : "刷新额度"}</span>
                </button>
              </span>
            }
            prefix={spec.labelPrefix}
          />
        );
      }
      case "qoder":
        return <QoderAccountCard key={a.id} {...base} />;
      case "claude":
        return <ClaudeAccountCard key={a.id} {...base} prefix={spec.labelPrefix} />;
      default:
        return null;
    }
  }

  // 抽屉里的动作都交给 `page`（`drawerProps`）：成败各一句 toast，抽屉不再报第二遍。删除只确认一次 ——
  // 抽屉里的两步删除就是确认，不再弹框；删成了才关抽屉，失败时两步删除停在「再试一次」。
  const base = selected
    ? page.drawerProps(selected, {
        prefix: spec.labelPrefix,
        onClose: () => setSelectedId(null),
        onRelogin: () => relogin(selected),
      })
    : null;

  return (
    <>
      <DeviceList page={page} emptyBody={spec.emptyBody} cardHeight={CARD_HEIGHT[spec.id] ?? 186} onAdd={() => openAdd(false)}>
        {card}
      </DeviceList>

      {selected && base && spec.id === "kiro" ? (
        <KiroDrawer {...base} clientActive={kiroActiveId === selected.id} onSwitchedClient={page.reload} />
      ) : null}

      {base && spec.id === "qoder" ? <QoderDrawer {...base} /> : null}

      {base && spec.id === "claude" ? <ClaudeDrawer {...base} /> : null}

      {base && selected && spec.id === "zcode" ? (
        <ZcodeDrawer
          {...base}
          balanceText={zcodeBalanceOf(selected, zcodeLedger).balance}
          balanceSummary={zcodeBalanceOf(selected, zcodeLedger).summary}
        />
      ) : null}

      {adding ? (
        <AddModal
          key={adding.reauthAccount?.id ?? (adding.reauth ? "reauth" : "add")}
          spec={spec}
          status={page.status}
          known={page.all.map((a) => a.id)}
          reauth={adding.reauth}
          reauthAccount={adding.reauthAccount ?? null}
          onClose={() => setAdding(null)}
          onAdded={async (result) => {
            setAdding(null);
            await page.afterAdd(result);
          }}
        />
      ) : null}
    </>
  );
}

// ── 添加 / 重新授权 ──────────────────────────────────────────────────────────

type Mode = "oauth" | "cli" | "paste";

/** 授权失败的事件带着一句原因和一句下一步：拼成和别处报错一样的形状交给 toast。 */
function loginError(message: string, hint?: string | null) {
  return { code: "upstream", message, hint: hint ?? undefined };
}

/**
 * 导入回的是一份报告（ZCode / Qoder / Claude）时：一个号都没进来就当没成，把跳过的原因说出来。
 * 回的是单个号（别的平台）就当成功 —— 认不出的凭证后端会直接报错。
 */
function importedNothing(r: unknown): string | null {
  if (!r || typeof r !== "object" || !("accounts" in r)) return null;
  const report = r as { accounts?: unknown; skipped?: unknown };
  if (!Array.isArray(report.accounts) || report.accounts.length > 0) return null;
  const skipped = Array.isArray(report.skipped) ? report.skipped.filter((s): s is string => typeof s === "string") : [];
  return skipped.length > 0 ? skipped.slice(0, 3).join("；") : "没认出能用的凭证";
}

/**
 * 几条进来的路放一个弹窗里：授权登录（设备码 / PKCE / Kiro 社交登录）、从本机客户端导入、
 * 粘贴凭证、Grok 的 API Key。底部「同时放入通道」：新加的号默认不进任何通道，勾着它加完就能用。
 * 重新授权也用它（凭证按账号合并），只是不出那一行 —— 号早就在库里了。
 */
export function AddModal({
  spec,
  status,
  known,
  reauth = false,
  reauthAccount = null,
  onClose,
  onAdded,
}: {
  spec: Spec;
  /** 页面拉着的网关状态：「同时放入通道」的候选从这里来。 */
  status: GatewayStatus | null;
  /** 打开时库里已有的号。加之前读列表失败时拿它垫底，免得把老号当成新号放进通道。 */
  known: string[];
  /** 从卡片 / 抽屉上的「授权」打开：标题照实说，流程和添加一样（凭证按账号合并）。 */
  reauth?: boolean;
  /** 正在重新授权的具体账号：预填它已绑定的代理出口节点。 */
  reauthAccount?: DeviceAccount | null;
  onClose: () => void;
  /** 号进来了。`ids` 是这次新进来的（加之前、加之后各读一次列表做差）。 */
  onAdded: (result: DeviceAdded) => Promise<void>;
}) {
  const isReauth = Boolean(reauth || reauthAccount);
  const canOauth = (!!spec.api.loginStart && !!spec.listen) || !!spec.prepareOauth;
  const canCli = !!spec.api.importLocal;
  const [mode, setMode] = useState<Mode>(canOauth ? "oauth" : canCli ? "cli" : "paste");
  const [working, setWorking] = useState(false);
  const [handle, setHandle] = useState<DeviceLoginHandle | null>(null);
  const [waitSecs, setWaitSecs] = useState(0);
  const [paste, setPaste] = useState("");
  const [callback, setCallback] = useState("");
  const [pkceUrl, setPkceUrl] = useState<string | null>(null);
  const [pkceListening, setPkceListening] = useState(false);
  const [pkceId, setPkceId] = useState<string | null>(null);
  const [oauthProvider, setOauthProvider] = useState<string>(spec.oauthProviders?.[0]?.id ?? "Google");
  const [backend, setBackend] = useState(spec.pasteBackends?.[0]?.id ?? "global");
  const [note, setNote] = useState("");
  const [probe, setProbe] = useState<{ present: boolean; path: string; also?: string | null } | null>(null);
  const [pick, setPick] = useState<ChannelPick>(() => initialChannelPick(status, spec.id, loadAutoPlace()));
  const riskMap = useAccountRiskMap();
  const [risk, setRisk] = useState<RiskPreselectValue>(() => {
    if (reauthAccount) {
      const bound = riskMap.proxyBindings.find(
        (b) => b.accountId === reauthAccount.id && b.platform.toLowerCase() === spec.id.toLowerCase(),
      );
      if (bound?.nodeId) return { ...DEFAULT_RISK_PRESELECT, proxyNodeId: bound.nodeId };
    }
    return DEFAULT_RISK_PRESELECT;
  });
  const riskTouchedRef = useRef(false);
  const [wvActive, setWvActive] = useState(false);
  const [consoleOpening, setConsoleOpening] = useState(false);
  const riskRef = useRef(risk);
  riskRef.current = risk;

  useEffect(() => {
    if (!reauthAccount || riskTouchedRef.current) return;
    const bound = riskMap.proxyBindings.find(
      (b) => b.accountId === reauthAccount.id && b.platform.toLowerCase() === spec.id.toLowerCase(),
    );
    if (bound?.nodeId) {
      setRisk((prev) => (prev.proxyNodeId ? prev : { ...prev, proxyNodeId: bound.nodeId }));
    }
  }, [reauthAccount, riskMap.proxyBindings, spec.id]);
  const wvSessionRef = useRef<string | null>(null);
  const wvCompletingRef = useRef(false);
  const resolvedProxyRef = useRef<string | null>(null);
  const handleRef = useRef<DeviceLoginHandle | null>(null);
  handleRef.current = handle;
  const pkceRef = useRef<string | null>(null);
  pkceRef.current = pkceUrl;
  const pkceIdRef = useRef<string | null>(null);
  pkceIdRef.current = pkceId;
  /** 加之前库里有哪些号。和加之后的列表做差，就是这次新进来的（导入一份文件可能一次进好几个）。 */
  const before = useRef<Set<string> | null>(null);
  // 重新授权不动备注：那个号原来的备注留着。
  const noteArg = reauth ? undefined : note.trim() || undefined;
  const noteArgRef = useRef(noteArg);
  noteArgRef.current = noteArg;

  const closeWebview = useCallback(() => {
    const sid = wvSessionRef.current;
    if (sid) {
      wvSessionRef.current = null;
      setWvActive(false);
      void gateway.webviewLoginCancel(sid).catch(() => {});
    }
  }, []);

  const openIsolatedWebview = useCallback(
    async (opts: {
      platform: string;
      authorizeUrl?: string | null;
      realm?: string | null;
      oauthSessionId?: string | null;
    }) => {
      closeWebview();
      resolvedProxyRef.current = null;
      const proxyNodeId = riskRef.current.proxyNodeId.trim() || null;
      const wv = await gateway.webviewLoginStart({
        platform: opts.platform,
        authorizeUrl: opts.authorizeUrl ?? null,
        realm: opts.realm ?? null,
        proxyNodeId,
        autoPinMachineId: riskRef.current.autoPinMachineId,
        oauthSessionId: opts.oauthSessionId ?? null,
      });
      if (wv.proxyNodeId?.trim()) {
        resolvedProxyRef.current = wv.proxyNodeId.trim();
      }
      wvSessionRef.current = wv.sessionId;
      setWvActive(true);
      return wv;
    },
    [closeWebview],
  );

  async function snapshot() {
    try {
      before.current = new Set((await spec.api.list()).map((a) => a.id));
    } catch {
      before.current = new Set(known);
    }
  }

  /**
   * 号进来了（授权回调、导入、贴回调都走这里）。每次渲染重新指一次，读到的是最新的「放进哪条通道」。
   * 只走一次：Kiro 手贴回调完成的同时，`kiro://` 那边的成功事件也可能到，别加两遍、放两遍。
   */
  const finished = useRef(false);
  const finish = useRef<(resolvedProxyNodeId?: string | null) => Promise<void>>(async () => undefined);
  finish.current = async (resolvedProxyNodeId) => {
    if (finished.current) return;
    finished.current = true;
    closeWebview();
    const was = before.current ?? new Set(known);
    const after = await spec.api.list().catch(() => null);
    const added = after ? after.filter((a) => !was.has(a.id)) : [];
    const ids = added.map((a) => a.id);
    if (!reauth && added.length > 0) {
      const effectiveProxy =
        resolvedProxyNodeId?.trim() ||
        resolvedProxyRef.current ||
        riskRef.current.proxyNodeId.trim();
      await applyIsolationBatch(
        spec.id,
        added.map((a) => ({ id: a.id, label: labelOf(a, spec.labelPrefix) })),
        { ...riskRef.current, proxyNodeId: effectiveProxy },
      ).catch(() => {});
    }
    await onAdded({ ids, pick: reauth ? null : pick, reauth });
  };

  // 打开时先拍一次底；每条路开始前还会再拍一次（`snapshot`）。
  const snapshotRef = useRef(snapshot);
  snapshotRef.current = snapshot;
  useEffect(() => {
    void snapshotRef.current();
  }, []);

  useEffect(() => {
    return () => {
      closeWebview();
      if (spec.id === "kiro" && pkceIdRef.current) {
        void kiro.socialCancel(pkceIdRef.current).catch(() => {});
      } else if (pkceRef.current) {
        void spec.api.loginCancel?.("");
      }
      const h = handleRef.current;
      if (h) void spec.api.loginCancel?.(h.sessionId);
    };
  }, [spec.api, spec.id, closeWebview]);

  // 监听隔离 WebView 回调：自动拦截 Claude localhost:54545 与 Kiro GitHub kiro:// 回调并提交
  useEffect(() => {
    let unlisten: (() => void) | null = null;
    let alive = true;
    void onWebviewLoginUpdate((wv) => {
      if (!alive || !wvSessionRef.current || wv.sessionId !== wvSessionRef.current) return;
      if (wv.proxyNodeId?.trim()) {
        resolvedProxyRef.current = wv.proxyNodeId.trim();
      }
      if (wv.callbackUrl && !wvCompletingRef.current && !finished.current) {
        const proxyNodeId =
          wv.proxyNodeId?.trim() || resolvedProxyRef.current || riskRef.current.proxyNodeId.trim() || null;
        if (spec.id === "claude") {
          wvCompletingRef.current = true;
          wvSessionRef.current = null;
          setWvActive(false);
          setWorking(true);
          void claude
            .importText(wv.callbackUrl, noteArgRef.current, proxyNodeId, riskRef.current.autoPinMachineId)
            .then(async (report) => {
              const why = importedNothing(report);
              if (why) throw new Error(why);
              pkceRef.current = null;
              await finish.current(proxyNodeId);
            })
            .catch((err) => {
              wvCompletingRef.current = false;
              toast.error("自动完成 Claude 授权失败", { detail: err });
            })
            .finally(() => {
              if (alive) setWorking(false);
            });
        } else if (spec.id === "kiro" && pkceIdRef.current) {
          const sid = pkceIdRef.current;
          wvCompletingRef.current = true;
          wvSessionRef.current = null;
          setWvActive(false);
          setWorking(true);
          void kiro
            .socialComplete(sid, wv.callbackUrl, proxyNodeId)
            .then(async () => {
              pkceRef.current = null;
              await finish.current(proxyNodeId);
            })
            .catch((err) => {
              wvCompletingRef.current = false;
              toast.error("自动完成 Kiro 授权失败", { detail: err });
            })
            .finally(() => {
              if (alive) setWorking(false);
            });
        }
      } else if (wv.status === "failed") {
        wvSessionRef.current = null;
        setWvActive(false);
        toast.error("隔离窗口异常", { detail: wv.message });
      } else if (wv.status === "cancelled") {
        wvSessionRef.current = null;
        setWvActive(false);
      }
    }).then((u) => {
      if (alive) unlisten = u;
      else u();
    });
    return () => {
      alive = false;
      unlisten?.();
    };
  }, [spec.id]);

  useEffect(() => {
    const p = spec.probeLocal;
    if (!p) return;
    let alive = true;
    void p()
      .then((r) => {
        if (alive) setProbe(r);
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
  }, [spec]);

  useEffect(() => {
    if (!pkceListening || !pkceId) return;
    let unlisten: (() => void) | null = null;
    let alive = true;
    const listenPkce = spec.listenPkce ?? onClaudeLogin;
    void listenPkce((st: any) => {
      if (st.sessionId !== pkceId) return;
      if (st.state === "waiting") setWaitSecs(st.elapsedSecs);
      if (st.state === "succeeded") {
        pkceRef.current = null;
        setWorking(true);
        void finish.current();
      }
      if (st.state === "failed") {
        toast.error("授权没成功", { detail: loginError(st.message, st.hint) });
        setPkceUrl(null);
        setPkceListening(false);
      }
      if (st.state === "cancelled") {
        setPkceUrl(null);
        setPkceListening(false);
      }
    }).then((u) => {
      if (alive) unlisten = u;
      else u();
    });
    return () => {
      alive = false;
      unlisten?.();
    };
  }, [pkceId, pkceListening, spec.listenPkce]);

  useEffect(() => {
    const listen = spec.listen;
    if (!listen) return;
    let unlisten: (() => void) | null = null;
    let alive = true;
    void listen((st: DeviceLoginState) => {
      const h = handleRef.current;
      if (h && st.sessionId === h.sessionId) {
        if (st.state === "waiting") setWaitSecs(st.elapsedSecs);
        if (st.state === "succeeded") {
          // 先把会话放下：弹窗随后就关，卸载时不该再去取消一个已经成功的登录。
          handleRef.current = null;
          void finish.current();
        }
        if (st.state === "failed") {
          toast.error("授权没成功", { detail: loginError(st.message, st.hint) });
          setHandle(null);
        }
        if (st.state === "cancelled") setHandle(null);
      } else if (pkceRef.current && (st.sessionId === pkceIdRef.current || st.sessionId === "")) {
        if (st.state === "succeeded") {
          pkceRef.current = null;
          setWorking(true);
          void finish.current();
        }
        if (st.state === "failed") {
          toast.error("授权没成功", { detail: loginError(st.message, st.hint) });
          setWorking(false);
        }
      }
    }).then((u) => {
      if (alive) unlisten = u;
      else u();
    });
    return () => {
      alive = false;
      unlisten?.();
    };
  }, [spec.listen]);

  /** 动作失败一律 toast（带原因），弹窗留着，改一下再试。 */
  async function go(failTitle: string, action: () => Promise<unknown>) {
    setWorking(true);
    try {
      await action();
    } catch (err) {
      toast.error(failTitle, { detail: err });
    } finally {
      setWorking(false);
    }
  }

  /** 导入类的路：报告里一个号都没有时当没成。 */
  async function importing(work: () => Promise<unknown>) {
    resolvedProxyRef.current = null;
    await snapshot();
    const why = importedNothing(await work());
    if (why) throw new Error(why);
    await finish.current();
  }

  async function startKiroSocial() {
    await snapshot();
    wvCompletingRef.current = false;
    resolvedProxyRef.current = null;
    const proxyNodeId = risk.proxyNodeId.trim() || null;
    const started = await kiro.socialStart(oauthProvider, noteArg, {
      proxyNodeId,
      openBrowser: false,
    });
    setPkceUrl(started.authorizeUrl);
    setPkceId(started.sessionId);
    pkceIdRef.current = started.sessionId;
    setPkceListening(false);
    // Google OAuth 禁止嵌入式 WebView（403 disallowed_useragent），改走系统无痕浏览器；GitHub 走内置隔离代理窗口
    if (oauthProvider === "Google") {
      await accountsApi.openUrlIncognito(started.authorizeUrl);
    } else {
      await openIsolatedWebview({
        platform: "kiro",
        authorizeUrl: started.authorizeUrl,
        oauthSessionId: started.sessionId,
      });
    }
  }

  async function completeKiroSocial() {
    const effectiveProxyNodeId = resolvedProxyRef.current || risk.proxyNodeId.trim() || null;
    await kiro.socialComplete(pkceId ?? "", callback, effectiveProxyNodeId);
    pkceRef.current = null;
    await finish.current(effectiveProxyNodeId);
  }

  async function startPkce() {
    await snapshot();
    wvCompletingRef.current = false;
    resolvedProxyRef.current = null;
    const proxyNodeId = risk.proxyNodeId.trim() || null;
    const started = await spec.prepareOauth!(noteArg, proxyNodeId);
    setPkceUrl(started.authorizeUrl);
    setPkceId(started.loginId ?? null);
    pkceIdRef.current = started.loginId ?? null;
    setPkceListening(!!started.callbackListening);
    // Google Antigravity 受 Google 禁止 WebView 策略限制，使用系统无痕浏览器；Claude 使用内置隔离代理窗口
    if (spec.id === "antigravity") {
      await accountsApi.openUrlIncognito(started.authorizeUrl);
    } else {
      await openIsolatedWebview({
        platform: spec.id,
        authorizeUrl: started.authorizeUrl,
        oauthSessionId: started.loginId ?? null,
      });
    }
  }

  async function completePkce() {
    const effectiveProxyNodeId = resolvedProxyRef.current || risk.proxyNodeId.trim() || null;
    await spec.api.importText(callback, noteArg, undefined, {
      proxyNodeId: effectiveProxyNodeId,
      autoPinMachineId: risk.autoPinMachineId,
    });
    pkceRef.current = null;
    await finish.current(effectiveProxyNodeId);
  }

  async function startDeviceCode() {
    await snapshot();
    wvCompletingRef.current = false;
    resolvedProxyRef.current = null;
    setWaitSecs(0);
    const proxyNodeId = risk.proxyNodeId.trim() || null;
    const h = await spec.api.loginStart!(noteArg, { proxyNodeId, openBrowser: false });
    setHandle(h);
    handleRef.current = h;
    await openIsolatedWebview({
      platform: spec.id,
      authorizeUrl: h.authorizeUrl,
      oauthSessionId: h.sessionId,
    });
  }

  async function openAssistedConsole() {
    setConsoleOpening(true);
    try {
      const realm =
        spec.id === "qoder"
          ? backend === "cn"
            ? "cn"
            : "intl"
          : backend === "zai"
            ? "intl"
            : "cn";
      await openIsolatedWebview({
        platform: spec.id,
        realm,
      });
    } catch (err) {
      toast.error("打开官方隔离控制台失败", { detail: err });
    } finally {
      setConsoleOpening(false);
    }
  }

  async function pasteFromClipboard() {
    try {
      const text = await navigator.clipboard.readText();
      if (text.trim()) setCallback(text.trim());
      else toast.info("剪贴板是空的");
    } catch (err) {
      toast.error("读不到剪贴板", { detail: err });
    }
  }

  const code = handle?.userCode ?? "";
  const locked = working || !!handle || !!pkceUrl;
  const modes: Array<{ value: Mode; label: string }> = [
    ...(canOauth ? [{ value: "oauth" as Mode, label: "授权登录" }] : []),
    ...(canCli ? [{ value: "cli" as Mode, label: spec.cliTab }] : []),
    { value: "paste" as Mode, label: "粘贴凭证" },
  ];
  const kiroSocial = spec.id === "kiro" && oauthProvider !== "builder-id";
  const provider = spec.oauthProviders?.find((p) => p.id === oauthProvider);
  const port = spec.callbackPort ?? 54545;
  const waited = waitSecs > 0 ? <span className="faint tiny">已等 {waitSecs} 秒</span> : null;
  const noteInput = reauth ? null : (
    <input className="input" placeholder="备注，可不填" value={note} onChange={(e) => setNote(e.target.value)} />
  );
  const isGoogleIncognitoOnly =
    spec.id === "antigravity" || (spec.id === "kiro" && oauthProvider === "Google");
  const links = (url: string, lead = "没自动打开？") => (
    <div className="dev-add-links">
      <span className="faint tiny">{lead}</span>
      {!isGoogleIncognitoOnly && !wvActive ? (
        <button
          type="button"
          className="btn btn-sm"
          onClick={() =>
            void openIsolatedWebview({
              platform: spec.id,
              authorizeUrl: url,
              oauthSessionId: pkceIdRef.current ?? handleRef.current?.sessionId ?? null,
            }).catch((err) => toast.error("打开隔离窗口失败", { detail: err }))
          }
        >
          <Icon name="external" size={12} />
          隔离窗口打开
        </button>
      ) : null}
      <button
        type="button"
        className="btn btn-sm btn-quiet"
        onClick={() =>
          void accountsApi
            .openUrlIncognito(url)
            .catch((err) => toast.error("打开无痕浏览器失败", { detail: err }))
        }
      >
        <Icon name="external" size={12} />
        无痕浏览器打开
      </button>
      <CopyButton value={url} label="复制授权链接" />
    </div>
  );

  // 底部唯一的主键：这条路此刻该按的那一下。
  let primary: ReactNode = null;
  if (mode === "oauth" && !handle) {
    if (kiroSocial) {
      primary = pkceUrl ? (
        <PrimaryKey busy={working} busyText="正在完成授权…" disabled={!callback.trim()} onClick={() => void go("授权没成功", completeKiroSocial)}>
          完成授权
        </PrimaryKey>
      ) : (
        <PrimaryKey busy={working} busyText="正在启动授权…" icon="external" onClick={() => void go("没能打开授权页", startKiroSocial)}>
          {oauthProvider === "Google" ? "无痕浏览器授权" : "打开隔离窗口授权"}
        </PrimaryKey>
      );
    } else if (spec.prepareOauth) {
      primary =
        pkceUrl && !pkceListening ? (
          <PrimaryKey busy={working} busyText="正在完成授权…" disabled={!callback.trim()} onClick={() => void go("授权没成功", completePkce)}>
            完成授权
          </PrimaryKey>
        ) : pkceUrl ? null : (
          <PrimaryKey busy={working} busyText="正在启动授权…" icon="external" onClick={() => void go("没能打开授权页", startPkce)}>
            {spec.id === "antigravity" ? "无痕浏览器授权" : "打开隔离窗口授权"}
          </PrimaryKey>
        );
    } else if (spec.api.loginStart) {
      primary = (
        <PrimaryKey busy={working} busyText="正在启动授权…" icon="external" onClick={() => void go("没能打开授权页", startDeviceCode)}>
          打开隔离窗口授权
        </PrimaryKey>
      );
    }
  }
  if (mode === "cli" && spec.api.importLocal) {
    const importLocal = spec.api.importLocal;
    primary = (
      <PrimaryKey
        busy={working}
        busyText="正在导入并同步用量…"
        icon="download"
        disabled={probe != null && !probe.present && !probe.also}
        onClick={() =>
          void go(`没能${spec.cliTab}导入`, () =>
            importing(() =>
              importLocal({
                proxyNodeId: risk.proxyNodeId.trim() || null,
                autoPinMachineId: risk.autoPinMachineId,
              }),
            ),
          )
        }
      >
        导入
      </PrimaryKey>
    );
  }
  if (mode === "paste") {
    primary = (
      <PrimaryKey
        busy={working}
        busyText="正在校验导入…"
        disabled={!paste.trim()}
        onClick={() =>
          void go("没导入成功", () =>
            importing(() =>
              spec.api.importText(paste, noteArg, spec.pasteBackends ? backend : undefined, {
                proxyNodeId: risk.proxyNodeId.trim() || null,
                autoPinMachineId: risk.autoPinMachineId,
              }),
            ),
          )
        }
      >
        导入
      </PrimaryKey>
    );
  }

  let oauthBody: ReactNode = null;
  if (spec.prepareOauth) {
    // PKCE（Claude / Antigravity）：本机回调口在听就只等着；口被占了才露出「贴地址」。
    oauthBody = !pkceUrl ? (
      <div className="dev-add-sect">
        <p className="muted dev-add-p">{spec.oauthHint}</p>
        {noteInput}
      </div>
    ) : pkceListening ? (
      <div className="dev-add-sect">
        <p className="dev-add-wait">
          <Spinner />
          <span>{spec.waitingHint}</span>
          {waited}
        </p>
        {links(pkceUrl)}
      </div>
    ) : (
      <div className="dev-add-sect">
        <p className="muted dev-add-p">
          本机 {port} 端口被占着，没法自动收回调。浏览器跳到打不开的 localhost:{port} 之后，把地址栏整条复制过来。
        </p>
        <textarea
          className="textarea mono"
          rows={3}
          placeholder={spec.callbackExample ?? "http://localhost:54545/callback?code=…&state=…"}
          value={callback}
          onChange={(e) => setCallback(e.target.value)}
          spellCheck={false}
        />
        {links(pkceUrl)}
      </div>
    );
  } else if (handle) {
    // 设备码（Grok / Kiro Builder ID）：最显眼的是那串码。
    oauthBody = (
      <div className="dev-add-sect">
        <p className="dev-add-wait">
          <span className="muted">{spec.waitingHint}</span>
          {waited}
        </p>
        <div className="dev-add-code-row">
          <code className="mono selectable dev-add-code">{code}</code>
          <CopyButton value={code} label="复制验证码" />
        </div>
        {links(handle.authorizeUrl)}
      </div>
    );
  } else if (pkceUrl) {
    // Kiro 社交登录：等 kiro:// 回调把浏览器带回 AetherHub；没弹回来时把地址贴进来。
    oauthBody = (
      <div className="dev-add-sect">
        <div className="dev-add-wait">
          <Spinner />
          <div>
            <p className="dev-add-wait-t">
              {oauthProvider === "Github"
                ? wvActive
                  ? "正在内置隔离代理窗口等待 GitHub 授权…"
                  : "正在等待完成 GitHub 授权…"
                : "已在系统无痕浏览器打开 Google 授权页…"}
            </p>
            <p className="faint tiny dev-add-p">
              {oauthProvider === "Github" && wvActive
                ? "同意授权后将自动拦截 kiro:// 回调并按所选代理节点完成入库，无需手动复制。"
                : "浏览器问「要打开 AetherHub 吗」时点「打开」，回到这里就完成了。"}
            </p>
          </div>
        </div>
        <p className="muted tiny dev-add-p">没弹出来的话，把跳转后地址栏里的链接贴到下面。</p>
        <textarea
          className="textarea mono"
          rows={2}
          placeholder="kiro://kiro.kiroAgent/authenticate-success?code=…&state=…"
          value={callback}
          onChange={(e) => setCallback(e.target.value)}
          spellCheck={false}
        />
        <div className="dev-add-links is-split">
          {links(pkceUrl, "没自动打开浏览器？")}
          <button type="button" className="btn btn-sm btn-quiet" onClick={() => void pasteFromClipboard()}>
            <Icon name="copy" size={12} />
            从剪贴板粘贴
          </button>
        </div>
      </div>
    );
  } else {
    oauthBody = (
      <div className="dev-add-sect">
        {spec.oauthProviders ? (
          <div className="dev-add-field">
            <span className="dev-add-k">授权渠道</span>
            <Segmented<string>
              size="sm"
              value={oauthProvider}
              items={spec.oauthProviders.map((p) => ({ value: p.id, label: p.label, disabled: working }))}
              onChange={setOauthProvider}
              label="授权渠道"
            />
            {provider?.desc ? <span className="faint tiny">{provider.desc}</span> : null}
          </div>
        ) : null}
        <p className="muted dev-add-p">{spec.oauthHint}</p>
        {noteInput}
      </div>
    );
  }

  return (
    <Modal
      className="dev-add-modal"
      title={reauth ? `重新授权 ${spec.title} 账号` : `添加 ${spec.title} 账号`}
      subtitle={reauth ? "用同一个账号再登录一次，新凭证会合并到原来那个号上。" : spec.addSubtitle}
      onClose={onClose}
      footer={
        <>
          <button type="button" className="btn" onClick={onClose}>
            {handle || pkceUrl ? "关闭" : "取消"}
          </button>
          {primary}
        </>
      }
    >
      <div className="dev-add-body">
        {modes.length > 1 ? (
          <Segmented<Mode>
            value={mode}
            items={modes.map((m) => ({ ...m, disabled: locked && m.value !== mode }))}
            onChange={setMode}
            label="添加方式"
          />
        ) : null}

        {mode === "oauth" ? oauthBody : null}

        {mode === "cli" ? (
          <div className="dev-add-sect">
            <p className="muted dev-add-p">{spec.cliHint}</p>
            {probe ? (
              probe.present ? (
                <Banner tone="ok" title="找到本机的凭证了，可以直接导入。" hint={probe.path} />
              ) : probe.also ? (
                <Banner tone="warn" title="凭证文件不在，导入时会再读钥匙串。" hint={`${probe.path}；${probe.also}`} />
              ) : (
                <Banner
                  tone="warn"
                  title="这台电脑上没找到凭证文件。"
                  hint={`先装官方客户端并登录一次，或者改用「粘贴凭证」。找的位置：${probe.path}`}
                />
              )
            ) : null}
          </div>
        ) : null}

        {mode === "paste" ? (
          <div className="dev-add-sect">
            <div style={{ display: "flex", flexWrap: "wrap", alignItems: "center", justifyContent: "space-between", gap: 8 }}>
              {spec.pasteBackends ? (
                <Segmented<string>
                  size="sm"
                  value={backend}
                  items={spec.pasteBackends.map((b) => ({ value: b.id, label: b.label, disabled: working }))}
                  onChange={setBackend}
                  label={`${spec.title} 版本`}
                />
              ) : null}
              {spec.id === "qoder" || spec.id === "zcode" ? (
                <div style={{ display: "inline-flex", alignItems: "center", gap: 6 }}>
                  <button
                    type="button"
                    className="btn btn-sm"
                    disabled={working || consoleOpening}
                    onClick={() => void openAssistedConsole()}
                  >
                    {consoleOpening ? <Spinner /> : <Icon name="external" size={12} />}
                    打开官方控制台（隔离窗口）
                  </button>
                  {wvActive ? (
                    <button
                      type="button"
                      className="btn btn-sm btn-quiet"
                      onClick={closeWebview}
                    >
                      关闭窗口
                    </button>
                  ) : null}
                </div>
              ) : null}
            </div>
            {(spec.id === "qoder" || spec.id === "zcode") && wvActive ? (
              <p className="faint tiny dev-add-p">
                已在独立无痕隔离窗口打开官方控制台（走下方所选代理节点，防 Cookie 串号），完成登录后复制{" "}
                {spec.id === "qoder" ? "Personal Access Token" : "API Key (id.secret)"} 粘贴到下方即可。
              </p>
            ) : null}
            <textarea
              className="textarea mono"
              rows={5}
              placeholder={spec.pastePlaceholder}
              value={paste}
              onChange={(e) => setPaste(e.target.value)}
              spellCheck={false}
            />
            {noteInput}
          </div>
        ) : null}

        <RiskPreselectRow
          value={risk}
          onChange={(next) => {
            riskTouchedRef.current = true;
            setRisk(next);
          }}
          nodes={riskMap.proxyNodes}
          strictIsolation={riskMap.strictIsolation}
          disabled={working || !!handle || !!pkceUrl}
          hideMachinePin={isReauth}
          title={isReauth ? "授权出口节点" : "防风控预绑定"}
          compact
        />

        {isReauth ? null : (
          <ChannelPickRow
            status={status}
            platform={spec.id}
            platformLabel={spec.title}
            value={pick}
            disabled={working}
            onChange={(next) => {
              setPick(next);
              saveAutoPlace(next.on);
            }}
          />
        )}
      </div>
    </Modal>
  );
}

/** 弹窗底部唯一的那枚主键。忙着的时候换成转圈和一句「正在……」。 */
function PrimaryKey({
  busy,
  busyText,
  icon,
  disabled,
  onClick,
  children,
}: {
  busy: boolean;
  busyText: string;
  icon?: string;
  disabled?: boolean;
  onClick: () => void;
  children: ReactNode;
}) {
  return (
    <button type="button" className="btn btn-primary" disabled={busy || disabled} onClick={onClick}>
      {busy ? <Spinner /> : icon ? <Icon name={icon} size={13} /> : null}
      {busy ? busyText : children}
    </button>
  );
}
