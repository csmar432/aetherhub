/**
 * 账号 · Grok Build / Kiro / ZCode / Qoder / Claude —— 「号只喂本机网关」的平台共用这一页。
 * Antigravity 另有一页（多一个本机客户端切号），但列表、卡片、添加弹窗和这里是同一套。
 *
 * 和 ChatGPT 页签同一套心智（号只喂本机网关、凭证不进前端、接力状态来自网关）。列表那一套 ——
 * 工具栏、状态三档、卡片骨架、动作的反馈 —— 写在 `DeviceListParts`，六个平台共用；这里只剩
 * 各平台的说法（`Spec`）、卡片 / 抽屉的分派，和怎么把号弄进来：
 *
 * - Grok / Kiro 走 OIDC **设备码**：浏览器里输入 user_code，没有 Codex 那种
 *   localhost:1455 回调可贴，所以弹窗里最显眼的是那串码而不是「贴地址」。
 *   Kiro 另有 Google / GitHub 社交登录（回调是 `kiro://`，没弹回来时贴地址）。
 * - Claude / Antigravity 走 PKCE：本机回调口在听时同意后自动完成，口被占了再贴回调地址。
 * - ZCode **没有授权登录**：官方客户端登录后把凭证写在本机一个加密 JSON 里，
 *   用户在那边登录一次，这里直接读。`spec.api.loginStart` 缺席就是这个意思，
 *   「授权登录」页签会整个消失。
 * - Qoder 只有「粘贴」：一把 Personal Access Token。
 *
 * Grok Bot（钥匙串里的 grok.com 额度）不是 Grok Build，别混进这一页。
 */
import { useEffect, useRef, useState, type ReactNode } from "react";
import { openUrl } from "@tauri-apps/plugin-opener";
import {
  antigravity,
  claude,
  grok,
  kiro,
  onAntigravityLogin,
  onClaudeLogin,
  onGrokLogin,
  onKiroLogin,
  qoder,
  zcode,
} from "../../ipc/api";
import type { DeviceAccount, DeviceLoginHandle, DeviceLoginState, GatewayChannelId, GatewayStatus } from "../../ipc/types";
import type { Route } from "../../shell/nav";
import { Banner, CopyButton, Icon, Modal, Spinner } from "../../ui/primitives";
import { Segmented } from "../../ui/Segmented";
import { toast } from "../../ui/toast";
import { ChannelPickRow, initialChannelPick, type ChannelPick } from "./ChannelChips";
import { loadAutoPlace, saveAutoPlace } from "./channelPlacement";
import { ClaudeAccountCard } from "./ClaudeAccountCard";
import { ClaudeDrawer } from "./ClaudeDrawer";
import { DeviceList, useDevicePage, type DeviceAdded, type DeviceCardBase } from "./DeviceListParts";
import { GrokAccountCard } from "./GrokAccountCard";
import { GrokDrawer } from "./GrokDrawer";
import { KiroAccountCard } from "./KiroAccountCard";
import { KiroDrawer } from "./KiroDrawer";
import { qoderTitle } from "./qoder";
import { QoderAccountCard } from "./QoderAccountCard";
import { QoderDrawer } from "./QoderDrawer";
import { ZcodeAccountCard } from "./ZcodeAccountCard";
import { ZcodeDrawer } from "./ZcodeDrawer";
import "./acct-device.css";

type DeviceApi = {
  list: () => Promise<DeviceAccount[]>;
  /** 走设备码授权的平台才有。缺席时「授权登录」页签不出现（ZCode）。 */
  loginStart?: (note?: string) => Promise<DeviceLoginHandle>;
  loginCancel?: (sessionId: string) => Promise<void>;
  /**
   * 从本机装着的那个客户端导入（Grok CLI / Kiro IDE / ZCode 桌面端）。
   *
   * 回值只用来认「一个号都没进来」：进来了哪几个，弹窗在导入前后各读一次列表做差。
   * ZCode 一次能带回好几个号，所以不限定成单个。
   */
  importLocal?: () => Promise<unknown>;
  importText: (text: string, note?: string, backend?: string) => Promise<unknown>;
  remove: (id: string) => Promise<void>;
  setEnabled: (id: string, enabled: boolean) => Promise<DeviceAccount>;
  setNote?: (id: string, note: string | null) => Promise<DeviceAccount>;
  setCurrent: (label: string) => Promise<GatewayStatus>;
  resetLane: () => Promise<GatewayStatus>;
  /** 有它才有「刷新用量」（ZCode 没有可查的用量）。 */
  refreshQuota?: (id: string) => Promise<DeviceAccount>;
  setMediaOverride?: (id: string, value: boolean | null) => Promise<DeviceAccount>;
  /** 只有 Grok 有：一把 xAI API Key 也算一个号。 */
  addApiKey?: (apiKey: string, note?: string) => Promise<DeviceAccount>;
};

interface Spec {
  id: GatewayChannelId;
  title: string;
  /** 空态那一句。六个平台同一个句式：「X 都行，凭证只存在这台电脑上，放进通道后……」。 */
  emptyBody: string;
  addSubtitle: string;
  oauthHint: string;
  waitingHint: string;
  cliTab: string;
  cliHint: ReactNode;
  pastePlaceholder: string;
  /** 粘贴时要先选一边（Qoder 国际 / 国内）。没有就不出。 */
  pasteBackends?: { id: string; label: string }[];
  /** 「API Key」页签的提示；没有就不出这个页签。 */
  apiKeyHint?: ReactNode;
  labelPrefix: string;
  api: DeviceApi;
  /** 设备码授权的进度事件。和 `api.loginStart` 同进同退。 */
  listen?: (cb: (s: DeviceLoginState) => void) => Promise<() => void>;
  /**
   * PKCE 授权：先打开授权页。本机回调口在听时同意后自动完成；
   * 口被占了再把地址栏贴回来。和设备码二选一。
   * 返回的地址由弹窗自己打开；取消时调 `api.loginCancel`。
   */
  prepareOauth?: (note?: string) => Promise<{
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

/** 空态那一句的后半截，六个平台一字不差。 */
const EMPTY_TAIL = "凭证只存在这台电脑上，放进通道后接入里的客户端就能用它。";

const GROK: Spec = {
  id: "grok",
  title: "Grok Build",
  emptyBody: `Grok Build 订阅号或一把 xAI API Key 都行，${EMPTY_TAIL}`,
  addSubtitle: "订阅号走 xAI 设备码授权；也可以直接贴一把 xAI API Key。凭证只存在这台电脑上。",
  oauthHint: "浏览器会打开 xAI 的设备码页。把下面那串码输进去，用 X 账号同意即可——没有回调地址可贴。",
  waitingHint: "在打开的页面里输入这串码，用 X 账号登录并同意。",
  cliTab: "从本机 Grok CLI",
  cliHint: (
    <>
      读取本机 <code className="mono">~/.grok/auth.json</code>，也就是 Grok CLI 登录留下的态。文件不动，只把凭证收进 AetherHub。
    </>
  ),
  pastePlaceholder:
    "四种写法都认：\n· ~/.grok/auth.json 的原文\n· CLIProxyAPI type=xai 的 JSON\n· access_token----refresh_token\n· 一把 xai-… API Key",
  apiKeyHint: (
    <>
      xAI 开发者平台 console.x.ai 上的 API Key，按 Tokens 计费，走 <code className="mono">api.x.ai</code>。和订阅号一样放进通道就能用；生图 / 生视频对它一律放行，按你的余额扣。
    </>
  ),
  labelPrefix: "grok",
  api: grok,
  listen: onGrokLogin,
};

const KIRO: Spec = {
  id: "kiro",
  title: "Kiro",
  emptyBody: `Google、GitHub 或 AWS Builder ID 登录的 Kiro 订阅都行，${EMPTY_TAIL}`,
  // 副标题说「能从哪进来」，渠道下面那行说「哪个渠道对应哪种订阅」，这一句只说「点了之后会发生什么」。
  addSubtitle: "用 Google、GitHub 或 AWS Builder ID 登录，也可以导入本机 Kiro IDE 的登录态。凭证只存在这台电脑上。",
  oauthHint:
    "浏览器会打开登录页。Google / GitHub 登录完，浏览器问要不要打开 AetherHub 时点「打开」就回到这里；AWS Builder ID 要在页面里输入弹窗给的那串码。",
  waitingHint: "在打开的页面里输入这串码，用 AWS Builder ID 登录并同意。",
  cliTab: "从本机 Kiro IDE",
  cliHint: (
    <>
      读取 <code className="mono">~/.aws/sso/cache/kiro-auth-token.json</code>，也就是 Kiro IDE 留下的登录态。文件不动，只把凭证收进 AetherHub。
    </>
  ),
  pastePlaceholder:
    "五种写法都认：\n· kiro://kiro.kiroAgent/authenticate-success?code=… 重定向链接\n· kiro-auth-token.json 的原文\n· sub2api 导出的 accounts JSON\n· CLIProxyAPI 的 JSON\n· access_token----refresh_token",
  labelPrefix: "kiro",
  api: kiro,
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
    "三种写法都认：\n· 一行 {apiKeyId}.{apiKeySecret}\n· 一整份 credentials.json 的原文\n· 体验套餐的 JWT",
  labelPrefix: "zcode",
  api: zcode,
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
  api: qoder,
};

const CLAUDE: Spec = {
  id: "claude",
  title: "Claude",
  emptyBody: `Claude Pro / Max / Team 订阅或一把 Console API Key 都行，${EMPTY_TAIL}`,
  addSubtitle: "Pro / Max 走 Claude 的授权页；也可以导入本机 Claude Code 的凭证、setup-token，或贴一把 Console API Key。",
  oauthHint:
    "和 claude 登录走同一条路：系统浏览器里用 Claude 账号同意，授权码会回到本机 54545。54545 被占时，把跳转后的地址栏整条贴回来。",
  waitingHint: "浏览器已打开。同意之后会自动回到这里。",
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
    importLocal: claude.importLocal,
    importText: claude.importText,
    refreshQuota: claude.refreshQuota,
    remove: claude.remove,
    setEnabled: claude.setEnabled,
    setNote: claude.setNote,
    setCurrent: claude.setCurrent,
    resetLane: claude.resetLane,
  },
  prepareOauth: (note) => claude.loginStart(note),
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
  addSubtitle: "在浏览器里用 Google 账号授权；也可以导入本机 Antigravity 的登录，或贴一段凭证。",
  oauthHint:
    "系统浏览器里用 Google 账号同意，授权码会回到本机 51121。51121 被占时，把跳转后的地址栏整条贴回来。",
  waitingHint: "浏览器已打开。同意之后会自动回到这里。",
  cliTab: "从本机 Antigravity",
  cliHint: (
    <>
      读取本机 Antigravity 的登录：macOS 钥匙串，或 <code className="mono">~/.gemini</code> 下的配置。原处不动，只把凭证收进 AetherHub。
    </>
  ),
  pastePlaceholder:
    "这几种都认：\n· 授权完成后地址栏里的整段地址，http://localhost:51121/oauth-callback?code=…\n· 以 1// 开头的 Google refresh token 原文\n· 带 refresh_token / access_token 的 JSON",
  labelPrefix: "agy",
  api: {
    list: antigravity.list,
    loginCancel: antigravity.loginCancel,
    importLocal: antigravity.importLocal,
    importText: antigravity.importText,
    refreshQuota: antigravity.refreshQuota,
    remove: antigravity.remove,
    setEnabled: antigravity.setEnabled,
    setNote: antigravity.setNote,
    setCurrent: antigravity.setCurrent,
    resetLane: antigravity.resetLane,
  },
  prepareOauth: (note) => antigravity.loginStart(note),
  listenPkce: onAntigravityLogin,
  callbackPort: 51121,
  callbackExample: "http://localhost:51121/oauth-callback?code=…&state=…",
  probeLocal: antigravity.probeLocal,
};

export function ClaudeAccounts({ tabs, onGo }: { tabs: ReactNode; onGo: (r: Route) => void }) {
  return <DeviceAccounts spec={CLAUDE} tabs={tabs} onGo={onGo} />;
}

export function QoderAccounts({ tabs, onGo }: { tabs: ReactNode; onGo: (r: Route) => void }) {
  return <DeviceAccounts spec={QODER} tabs={tabs} onGo={onGo} />;
}

export function GrokAccounts({ tabs, onGo }: { tabs: ReactNode; onGo: (r: Route) => void }) {
  return <DeviceAccounts spec={GROK} tabs={tabs} onGo={onGo} />;
}

export function ZcodeAccounts({ tabs, onGo }: { tabs: ReactNode; onGo: (r: Route) => void }) {
  return <DeviceAccounts spec={ZCODE} tabs={tabs} onGo={onGo} />;
}

export function KiroAccounts({ tabs, onGo }: { tabs: ReactNode; onGo: (r: Route) => void }) {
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

/** 一张卡多高（量过：带末行通道小标的那种）。骨架照它画，加载完不跳。 */
const CARD_HEIGHT: Record<string, number> = { grok: 186, kiro: 186, zcode: 161, qoder: 186, claude: 186 };

function DeviceAccounts({ spec }: { spec: Spec; tabs: ReactNode; onGo: (r: Route) => void }) {
  const [kiroActiveId, setKiroActiveId] = useState<string | null>(null);
  const page = useDevicePage({
    platform: spec.id,
    title: spec.title,
    list: spec.api.list,
    // Kiro：本机 IDE 此刻登着哪个号。读的是本机一个小文件，跟着列表一起读、一起轮询也不贵。
    also:
      spec.id === "kiro"
        ? async () => {
            try {
              setKiroActiveId((await kiro.activeClient())?.accountId ?? null);
            } catch {
              /* 读不到就当 IDE 没登着这里的号，卡上不标。 */
            }
          }
        : undefined,
    nameOf: (a) => labelOf(a, spec.labelPrefix),
    titleOf: spec.id === "qoder" ? qoderTitle : undefined,
    api: spec.api,
  });
  const [selectedId, setSelectedId] = useState<string | null>(null);
  /** 添加弹窗。`reauth`：从卡上 / 抽屉里的「授权」打开的。 */
  const [adding, setAdding] = useState<{ reauth: boolean } | null>(null);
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
  const openAdd = (reauth: boolean) => setAdding({ reauth });
  const relogin = () => {
    setSelectedId(null);
    openAdd(true);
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
      onRelogin: () => openAdd(true),
    };
    switch (spec.id) {
      case "grok":
        return <GrokAccountCard key={a.id} {...base} prefix={spec.labelPrefix} />;
      case "kiro":
        return <KiroAccountCard key={a.id} {...base} prefix={spec.labelPrefix} isClientActive={kiroActiveId === a.id} />;
      case "zcode":
        return <ZcodeAccountCard key={a.id} {...base} prefix={spec.labelPrefix} />;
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
    ? page.drawerProps(selected, { prefix: spec.labelPrefix, onClose: () => setSelectedId(null), onRelogin: relogin })
    : null;

  return (
    <>
      <DeviceList page={page} emptyBody={spec.emptyBody} cardHeight={CARD_HEIGHT[spec.id] ?? 186} onAdd={() => openAdd(false)}>
        {card}
      </DeviceList>

      {selected && base && spec.id === "kiro" ? (
        <KiroDrawer {...base} clientActive={kiroActiveId === selected.id} onSwitchedClient={page.reload} />
      ) : null}

      {base && spec.id === "grok" ? <GrokDrawer {...base} onMediaChanged={page.reload} /> : null}

      {base && spec.id === "qoder" ? <QoderDrawer {...base} /> : null}

      {base && spec.id === "claude" ? <ClaudeDrawer {...base} /> : null}

      {base && spec.id === "zcode" ? <ZcodeDrawer {...base} /> : null}

      {adding ? (
        <AddModal
          spec={spec}
          status={page.status}
          known={page.all.map((a) => a.id)}
          reauth={adding.reauth}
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

type Mode = "oauth" | "cli" | "paste" | "apikey";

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
  onClose: () => void;
  /** 号进来了。`ids` 是这次新进来的（加之前、加之后各读一次列表做差）。 */
  onAdded: (result: DeviceAdded) => Promise<void>;
}) {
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
  const [apiKey, setApiKey] = useState("");
  const [note, setNote] = useState("");
  const [probe, setProbe] = useState<{ present: boolean; path: string; also?: string | null } | null>(null);
  const [pick, setPick] = useState<ChannelPick>(() => initialChannelPick(status, spec.id, loadAutoPlace()));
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
  const finish = useRef<() => Promise<void>>(async () => undefined);
  finish.current = async () => {
    if (finished.current) return;
    finished.current = true;
    const was = before.current ?? new Set(known);
    const after = await spec.api.list().catch(() => null);
    const ids = after ? after.filter((a) => !was.has(a.id)).map((a) => a.id) : [];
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
      if (spec.id === "kiro" && pkceIdRef.current) {
        void kiro.socialCancel(pkceIdRef.current).catch(() => {});
      } else if (pkceRef.current) {
        void spec.api.loginCancel?.("");
      }
      const h = handleRef.current;
      if (h) void spec.api.loginCancel?.(h.sessionId);
    };
  }, [spec.api, spec.id]);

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
    await snapshot();
    const why = importedNothing(await work());
    if (why) throw new Error(why);
    await finish.current();
  }

  async function startKiroSocial() {
    await snapshot();
    const started = await kiro.socialStart(oauthProvider, noteArg);
    setPkceUrl(started.authorizeUrl);
    setPkceId(started.sessionId);
    setPkceListening(false);
  }

  async function completeKiroSocial() {
    await kiro.socialComplete(pkceId ?? "", callback);
    pkceRef.current = null;
    await finish.current();
  }

  async function startPkce() {
    await snapshot();
    const started = await spec.prepareOauth!(noteArg);
    setPkceUrl(started.authorizeUrl);
    setPkceId(started.loginId ?? null);
    setPkceListening(!!started.callbackListening);
    await openUrl(started.authorizeUrl);
  }

  async function completePkce() {
    await spec.api.importText(callback, noteArg);
    pkceRef.current = null;
    await finish.current();
  }

  async function startDeviceCode() {
    await snapshot();
    setWaitSecs(0);
    setHandle(await spec.api.loginStart!(noteArg));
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
    ...(spec.apiKeyHint && spec.api.addApiKey ? [{ value: "apikey" as Mode, label: "API Key" }] : []),
  ];
  const kiroSocial = spec.id === "kiro" && oauthProvider !== "builder-id";
  const provider = spec.oauthProviders?.find((p) => p.id === oauthProvider);
  const port = spec.callbackPort ?? 54545;
  const waited = waitSecs > 0 ? <span className="faint tiny">已等 {waitSecs} 秒</span> : null;
  const noteInput = reauth ? null : (
    <input className="input" placeholder="备注，可不填" value={note} onChange={(e) => setNote(e.target.value)} />
  );
  const links = (url: string, lead = "没自动打开？") => (
    <div className="dev-add-links">
      <span className="faint tiny">{lead}</span>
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
          打开浏览器授权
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
            打开浏览器授权
          </PrimaryKey>
        );
    } else if (spec.api.loginStart) {
      primary = (
        <PrimaryKey busy={working} busyText="正在启动授权…" icon="external" onClick={() => void go("没能打开授权页", startDeviceCode)}>
          打开浏览器授权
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
        onClick={() => void go(`没能${spec.cliTab}导入`, () => importing(importLocal))}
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
          void go("没导入成功", () => importing(() => spec.api.importText(paste, noteArg, spec.pasteBackends ? backend : undefined)))
        }
      >
        导入
      </PrimaryKey>
    );
  }
  if (mode === "apikey" && spec.api.addApiKey) {
    const addApiKey = spec.api.addApiKey;
    primary = (
      <PrimaryKey
        busy={working}
        busyText="正在校验…"
        disabled={!apiKey.trim().startsWith("xai-")}
        onClick={() =>
          void go("没能添加这把 Key", async () => {
            await snapshot();
            await addApiKey(apiKey, noteArg);
            await finish.current();
          })
        }
      >
        添加 API Key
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
            <p className="dev-add-wait-t">正在等浏览器完成 {oauthProvider === "Github" ? "GitHub" : "Google"} 授权…</p>
            <p className="faint tiny dev-add-p">浏览器问「要打开 AetherHub 吗」时点「打开」，回到这里就完成了。</p>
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
            {spec.pasteBackends ? (
              <Segmented<string>
                size="sm"
                value={backend}
                items={spec.pasteBackends.map((b) => ({ value: b.id, label: b.label, disabled: working }))}
                onChange={setBackend}
                label={`${spec.title} 版本`}
              />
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

        {mode === "apikey" ? (
          <div className="dev-add-sect">
            <p className="muted dev-add-p">{spec.apiKeyHint}</p>
            <input
              className="input mono"
              type="password"
              placeholder="xai-…"
              value={apiKey}
              onChange={(e) => setApiKey(e.target.value)}
              spellCheck={false}
              autoComplete="off"
            />
            {noteInput}
          </div>
        ) : null}

        {reauth ? null : (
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
