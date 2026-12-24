/**
 * 设备类平台（Grok Build / Kiro / ZCode / Qoder / Claude / Antigravity）账号详情抽屉的骨架。
 *
 * 六个平台的号长得各不相同，抽屉却要一个样子，而且和 ChatGPT / 供应商抽屉一样 —— 分区、通道、
 * 页脚直接用 `ChatGptProviderParts` 那几件：
 * - 标题区：身份（按全局「隐藏邮箱」打码，复制键复制原文）、档位、健康度（有毛病才标）、用量几时取的、
 *   备注，和最常按的几件事 —— 刷新用量、授权、「用这个」（让网关在它所在的通道里先用它）；
 * - 通道一节：网关会不会用它，能就地放进 / 拿出来；
 * - 内容：够两页的分「概览与用量」「凭证与配置」，只有一页的不出页签；
 * - 页脚：几时加的 · 怎么进来的；暂停 / 启用；两步删除。
 *
 * 平台各自只给「身」（用量、凭证长什么样）和标题区多出来的那一枚键。动作的成败由页面报
 * （`useDevicePage`，各一句 toast），这里不报第二遍；这里只补页面做不了的：暂停、删除正被网关
 * 用着的号时，先把后果说出来。
 *
 * ## 写一个平台抽屉（六个平台都已经这样写了，新平台照抄）
 *
 * 1. 页面那边一行：`<XxxDrawer {...page.drawerProps(a, { prefix, onClose, onRelogin })} />`。
 *    `DeviceDrawerBase` 由 `useDevicePage().drawerProps` 拼好：动作都接在 `page` 上（toast 在那边），
 *    删除走 `page.remove(a, { confirmed: true })`，删成了才关抽屉、失败抛出让两步删除停在「再试一次」。
 * 2. 平台抽屉收 `DeviceDrawerBase`（再加平台自己的几样，如 Kiro 的 `clientActive`），`{...base}` 原样递给
 *    `DeviceDrawer`，另给：
 *    - `platform` / `platformLabel` / `title`（身份原文，和卡片同一个名字）/ `logo`（`VendorLogo` 18）/
 *      `plan` + `planClass`（和卡片同一套）；卡片头上有一枚中性小标（Qoder 的地区）的，`tag` 给同一枚；
 *    - `health = deviceHealth(a, 最紧那条的已用百分比)`，`checked = usageStamp(用量快照的 checkedAt)`；
 *    - `reauth = { label: deviceCanServe(a) ? "重新授权" : "授权" }`；没有可重走的授权（API Key）给 `null`；
 *    - `canRefresh`：这个号有没有用量可查；`actions`：标题区多出来的键（`ClientSwitchKey`）；
 *    - `overview(ctx)` / `config(ctx)`：两页的身。只有一页就不给 `config`，不出页签。身里用 `DrawerSection`
 *      分区、`DrawerMeters` 画用量条、`<div className="kv">` + `DrawerRow` 画键值行、`TokenRows` 画两把 token，
 *      还没有用量快照时放 `UsageEmpty`；
 *    - `source`（页脚「N 天前添加」后面那句）、`deleteWarning`（正被网关用着时这里会再补一句后果）。
 * 3. 平台自己加的动作（切本机客户端）自己报一句 toast；页面已经报过的（刷新、启停、备注、用这个、删除）别再报。
 */
import { useState, type ReactNode } from "react";
import type { DeviceAccount, GatewayChannelId, GatewayStatus } from "../../ipc/types";
import { confirm } from "../../ui/confirm";
import { timeUntil } from "../../ui/format";
import { Banner, CopyButton, Drawer, Health, Icon, Spinner } from "../../ui/primitives";
import { shownEmail, useEmailMask } from "../../ui/privacy";
import { Tabs } from "../../ui/Segmented";
import { toast } from "../../ui/toast";
import { meterColor, meterWidth, pctText } from "../../ui/usage";
import { NoteLine } from "./AccountDrawer";
import { AccountRiskSection } from "./AccountRiskSection";
import { channelsOfAccount, isCurrentIn } from "./channelPlacement";
import { DrawerChannels, DrawerFoot, DrawerSection } from "./ChatGptProviderParts";
import { deviceProblem, deviceRejected, deviceUsable, pct100, stampText } from "./DeviceListParts";
import "./acct-device.css";

/**
 * 页面交给每个设备抽屉的那几样。`useDevicePage().drawerProps(a, …)` 拼好，平台抽屉原样递给 `DeviceDrawer`。
 * 动作的成败都由页面各报一句 toast，失败不往外抛 —— 只有 `onRemove` 例外（见下）。
 */
export interface DeviceDrawerBase {
  account: DeviceAccount;
  /** 页面拉着的网关状态：通道成员、「正在用」都看它，和卡上的通道小标是同一份。 */
  status: GatewayStatus | null;
  /** 号没有名字时拼显示名用的前缀（`kiro…3f9a1c`），和卡片同一个。 */
  prefix: string;
  onClose: () => void;
  /** 平台查得了用量才有。 */
  onRefresh?: () => Promise<void>;
  /** 关掉抽屉，打开添加弹窗再走一遍授权 / 导入，凭证按账号合并。 */
  onRelogin: () => void;
  /** 暂停 / 启用。之后页面会 `gatewayChanged()`。 */
  onToggle: (on: boolean) => Promise<void>;
  /** 「用这个」：设为网关当前号。之后页面会 `gatewayChanged()`。 */
  onUse: () => Promise<void>;
  /** 平台存得了备注才有；没有就不出备注那一行。 */
  onNote?: (note: string | null) => Promise<void>;
  /**
   * 直接删，不再弹确认框（抽屉里的两步删除就是确认），删成了页面会关掉抽屉。
   * 失败要抛出来，两步删除才会停在「再试一次」。
   */
  onRemove: () => Promise<void>;
  /** 只动了通道之后：重读网关状态，并告诉别处网关变了。 */
  onStatusChanged: () => Promise<void>;
}

/** 内容那几页拿得到的几样。 */
export interface DeviceDrawerCtx {
  /** 此刻能不能出流量（暂停另算）。 */
  usable: boolean;
  /** 打码后的身份。 */
  shown: string;
  /** 按全局开关给一个标识打码（像邮箱的才打）。 */
  mask: (value: string) => string;
  refreshing: boolean;
  /** 查不了用量（平台没有、号用不了、API Key）时没有。 */
  refresh?: () => void;
}

export type DeviceHealth = { label: string; tone: "warn" | "bad" };

type Tab = "usage" | "creds";

const TABS: Array<{ value: Tab; label: string }> = [
  { value: "usage", label: "概览与用量" },
  { value: "creds", label: "凭证与配置" },
];

/** 网关正用着它时，暂停 / 删除的那句后果。 */
const LIVE_CONSEQUENCE = "网关正在用它，进行中的对话会换号并丢上游缓存。";

export function DeviceDrawer({
  account: a,
  status,
  prefix: _prefix,
  onClose,
  onRefresh,
  onRelogin,
  onToggle,
  onUse,
  onNote,
  onRemove,
  onStatusChanged,
  platform,
  platformLabel,
  title,
  logo,
  plan,
  planClass,
  tag,
  meta,
  checked,
  health,
  problem,
  canRefresh = true,
  reauth,
  actions,
  overview,
  config,
  source,
  deleteWarning,
}: DeviceDrawerBase & {
  platform: GatewayChannelId;
  /** 平台名（「Kiro」「Grok Build」）：通道一节里说给人听。 */
  platformLabel: string;
  /** 身份原文（邮箱 / 名称）。显示时按全局开关打码，复制键复制的是它。 */
  title: string;
  logo: ReactNode;
  plan?: string | null;
  planClass?: string;
  /** 档位后面那一枚中性小标（Qoder 的国际版 / 国内版），和卡片头上同一枚。 */
  tag?: ReactNode;
  /** 标题区那一句里、健康度后面的几样（Argon 4、Key 尾号）。每样一个 `<span>`，中间的「·」由样式补。 */
  meta?: ReactNode;
  /** 「用量 8 分钟前更新」；没有用量这回事的号给「5 分钟前检查」。 */
  checked?: string | null;
  /** 此刻的毛病（失效、掉登录、额度用尽）。没毛病不标。 */
  health?: DeviceHealth | null;
  /** 用不了时抽屉顶上那句人话；不给就照状态说（`deviceProblem`）。上游的原话放副行。 */
  problem?: string;
  /** 这个号有没有用量可查（API Key 没有）。 */
  canRefresh?: boolean;
  /** 授权键：字和图标。`null` = 没有可重走的授权（API Key 只能删了重加）。 */
  reauth?: { label: string; icon?: string } | null;
  /** 标题区里「用这个」前面多出来的键（切本机客户端）。 */
  actions?: (ctx: DeviceDrawerCtx) => ReactNode;
  /** 「概览与用量」那一页；只有一页的平台就是全部内容。 */
  overview: (ctx: DeviceDrawerCtx) => ReactNode;
  /** 「凭证与配置」那一页。不给就不出页签。 */
  config?: ((ctx: DeviceDrawerCtx) => ReactNode) | null;
  /** 页脚「N 天前添加」后面那句：怎么进来的（Google 登录、API Key）。 */
  source?: string | null;
  /** 删除上膛时那句后果。正被网关用着时会再补一句。 */
  deleteWarning: string;
}) {
  const [tab, setTab] = useState<Tab>("usage");
  const [busy, setBusy] = useState<"refresh" | "use" | null>(null);
  const [masked] = useEmailMask();
  const mask = (value: string) => shownEmail(value, masked);
  const shown = mask(title);
  const usable = deviceUsable(a);
  const mine = channelsOfAccount(status, platform, a.id);
  const isLive = mine.some((c) => isCurrentIn(c, a.id));
  const refreshable = usable && canRefresh && Boolean(onRefresh);

  async function refresh() {
    if (!onRefresh || busy) return;
    setBusy("refresh");
    try {
      await onRefresh();
    } finally {
      setBusy(null);
    }
  }

  async function useIt() {
    setBusy("use");
    try {
      await onUse();
    } finally {
      setBusy(null);
    }
  }

  async function setEnabled(on: boolean) {
    // 暂停正在用的号：下一个请求就换号 —— 和从通道里拿出来一样，先问一句。
    if (!on && isLive) {
      const ok = await confirm("网关正在用它。暂停后下一个请求会换号，进行中的对话会丢上游缓存。", {
        title: `暂停 ${shown}？`,
        okLabel: "暂停",
        danger: true,
      });
      if (!ok) return;
    }
    await onToggle(on);
  }

  const ctx: DeviceDrawerCtx = {
    usable,
    shown,
    mask,
    refreshing: busy === "refresh",
    refresh: refreshable ? () => void refresh() : undefined,
  };

  const refreshKey = refreshable ? (
    <button
      type="button"
      className="btn btn-sm btn-icon btn-soft"
      data-tip={busy === "refresh" ? "刷新中…" : "刷新用量"}
      aria-label="刷新用量"
      disabled={busy === "refresh"}
      onClick={() => void refresh()}
    >
      <Icon name="refresh" size={14} className={busy === "refresh" ? "is-spinning" : undefined} />
    </button>
  ) : null;

  const reauthKey = reauth ? (
    <button type="button" className="btn btn-sm btn-soft" onClick={onRelogin}>
      <Icon name={reauth.icon ?? "external"} size={13} />
      {reauth.label}
    </button>
  ) : null;

  // 「用这个」是次要键：这一屏没有非按不可的那一下，墨色主键留给页面自己的「添加账号」。
  const useKey = !usable ? null : isLive ? (
    <button type="button" className="btn btn-sm dr-cta" disabled title="网关此刻正用着这个号">
      <Icon name="gateway" size={13} />
      网关正在用
    </button>
  ) : (
    <button
      type="button"
      className="btn btn-sm btn-soft dr-cta"
      disabled={busy !== null || !a.enabled || mine.length === 0}
      title={
        !a.enabled ? "它暂停着：先在页脚启用" : mine.length === 0 ? "先把它放进一条通道" : "让网关在它所在的通道里先用它"
      }
      onClick={() => void useIt()}
    >
      {busy === "use" ? <Spinner /> : <Icon name="gateway" size={13} />}
      用这个
    </button>
  );

  const extra = actions?.(ctx) ?? null;
  const hasActions = Boolean(refreshKey || reauthKey || extra || useKey);

  const head = (
    <div className="dr-id">
      <div className="dr-title">
        {logo}
        <span className="dr-email selectable truncate" title={shown}>
          {shown}
        </span>
        <CopyButton value={title} icon label="复制账号" />
      </div>
      <div className="dr-badges">
        {plan ? <span className={planClass ?? "plan"}>{plan}</span> : null}
        {tag}
        <span className="dr-meta">
          {health ? <Health tone={health.tone}>{health.label}</Health> : null}
          {!a.enabled ? <span>已暂停</span> : null}
          {meta}
          {checked ? <span>{checked}</span> : null}
        </span>
      </div>
      {onNote ? <NoteLine key={a.id} note={a.note ?? ""} onSave={(note) => onNote(note || null)} /> : null}
      {hasActions ? (
        <div className="dr-actions">
          {refreshKey}
          {reauthKey}
          {extra}
          {useKey}
        </div>
      ) : null}
    </div>
  );

  const added = stampText(a.createdAt, "添加");
  const foot = (
    <DrawerFoot
      meta={
        <>
          {added ?? "—"}
          {source ? (
            <>
              <span className="dr-foot-sep">·</span>
              {source}
            </>
          ) : null}
        </>
      }
      enabled={a.enabled}
      onToggle={setEnabled}
      deleteWarning={isLive ? `${deleteWarning}${LIVE_CONSEQUENCE}` : deleteWarning}
      onDelete={onRemove}
    />
  );

  // 用不了的号：顶上一句人话说为什么，上游的原话（常是一串英文）放副行。标题区那枚键就是下一步。
  const why = problem ?? deviceProblem(a);
  const banner =
    !usable && (a.lastError || problem) ? (
      <Banner
        tone={a.status === "dead" || deviceRejected(a) ? "bad" : "warn"}
        title={why}
        hint={restOf(why, a.lastError) ?? undefined}
      />
    ) : null;

  const channels = (
    <DrawerChannels
      status={status}
      platform={platform}
      platformLabel={platformLabel}
      accountId={a.id}
      enabled={a.enabled}
      addable={a.enabled && usable}
      onChanged={onStatusChanged}
    />
  );

  return (
    <Drawer label={`账号详情 ${shown}`} onClose={onClose} head={head} footer={foot}>
      <div className="dr-body">
        {banner}
        {config ? (
          <>
            {channels}
            <Tabs<Tab> size="sm" value={tab} items={TABS} onChange={setTab} label="账号详情分页" className="cgp-tabs" />
            <div className="cgp-pane">
              {tab === "usage" ? (
                overview(ctx)
              ) : (
                <>
                  {config(ctx)}
                  <AccountRiskSection platform={platform} accountId={a.id} accountLabel={title} />
                </>
              )}
            </div>
          </>
        ) : (
          // 只有一页：通道和下面的分区排在同一列里，之间照样一道发丝线。
          <div className="cgp-pane">
            {channels}
            {overview(ctx)}
            <AccountRiskSection platform={platform} accountId={a.id} accountLabel={title} />
          </div>
        )}
      </div>
    </Drawer>
  );
}

/** 横幅副行：上游原话里除掉已经当标题说过的那一句，剩下的才值得再写一遍。 */
function restOf(said: string, raw: string | null | undefined): string | null {
  const text = raw?.trim();
  if (!text) return null;
  if (!text.startsWith(said)) return text;
  const rest = text.slice(said.length).replace(/^[。.!！\s]+/, "").trim();
  return rest || null;
}

/* ── 平台抽屉共用的小件 ─────────────────────────────────────────────────── */

/**
 * 标题区那一枚健康度。和 ChatGPT 抽屉一样只在有毛病时标，好好的号不写「健康」：
 * 失效 / 被拒是红，掉登录是琥珀（`relogin` 是那时候该去做的事），用量到顶是红。
 */
export function deviceHealth(a: DeviceAccount, worst?: number | null, relogin = "需要重新授权"): DeviceHealth | null {
  if (a.status === "dead") return { label: "已失效", tone: "bad" };
  if (deviceRejected(a)) return { label: "被上游拒绝", tone: "bad" };
  if (!deviceUsable(a)) return { label: relogin, tone: "warn" };
  if (worst != null && worst >= 100) return { label: "额度用尽", tone: "bad" };
  return null;
}

/** 标题区「用量 8 分钟前更新」。还没查过就不写：内容里那一节会说，并给「查一次」。 */
export function usageStamp(iso: string | null | undefined): string | null {
  const t = stampText(iso, "更新");
  return t ? `用量 ${t}` : null;
}

/** 已用 / 上限 → 0–100 的整数；上限不是正数时算不出来。 */
export function ratioPercent(used: number | null | undefined, limit: number | null | undefined): number | null {
  if (used == null || limit == null || !Number.isFinite(used) || !Number.isFinite(limit) || limit <= 0) return null;
  return pct100((used / limit) * 100);
}

/** 点数、Credits：整数不带小数，零头留一位，千分位。 */
export function qtyText(n: number | null | undefined): string {
  if (n == null || !Number.isFinite(n)) return "—";
  const rounded = Math.abs(n - Math.round(n)) < 0.05 ? Math.round(n) : Math.round(n * 10) / 10;
  return rounded.toLocaleString("zh-CN");
}

/** 一行键值：标签灰、值靠右，数据（邮箱、ID、Key）用等宽字；给了 `copy` 就跟一枚复制键。 */
export function DrawerRow({
  label,
  value,
  copy,
  hint,
  mono,
  tone,
  faint,
  control,
}: {
  label: string;
  value: string;
  /** 复制的是它（打码时显示的和复制的不一样）。 */
  copy?: string | null;
  hint?: string;
  mono?: boolean;
  tone?: "bad";
  faint?: boolean;
  /** 值后面那一枚控件（开关、「改回自动」），排在复制键的位置上。 */
  control?: ReactNode;
}) {
  return (
    <div className="kv-row" title={hint}>
      <span className="kv-k">{label}</span>
      <span className="kv-v">
        <span
          className={`truncate${mono ? " mono" : ""}${tone === "bad" ? " cgp-v-bad" : ""}${faint ? " cgp-v-faint" : ""}`}
          title={value}
        >
          {value}
        </span>
        {copy ? <CopyButton value={copy} icon label={`复制${label}`} /> : null}
        {control}
      </span>
    </div>
  );
}

/** refresh / access token 那两行（OAuth 号）。`renew` 是没有 refresh token 时该去按的那件事。 */
export function TokenRows({ account: a, renew = "重新授权" }: { account: DeviceAccount; renew?: string }) {
  const ms = a.accessExpiresAt ? Date.parse(a.accessExpiresAt) : Number.NaN;
  const known = Number.isFinite(ms);
  return (
    <>
      <DrawerRow
        label="refresh token"
        value={a.hasRefresh ? "有，到期前自动续期" : `没有，${renew}才能续期`}
        tone={a.hasRefresh ? undefined : "bad"}
      />
      <DrawerRow label="access token" value={known ? (ms > Date.now() ? `${timeUntil(ms)}到期` : "已过期") : "—"} faint={!known} />
    </>
  );
}

export interface MeterRow {
  key: string;
  label: string;
  /** 标签后面那句弱字：重置时刻、「420 / 1,000 点」。 */
  detail?: string | null;
  /** 已用百分比；算不出来是 null（空条、写「—」）。 */
  percent: number | null;
  /** 悬停时的完整说法。 */
  hint?: string;
}

/** 用量窗口：一行「名字 · 弱字 · 已用百分比」，下面一条满宽的条。和 ChatGPT 抽屉同一副样子。 */
export function DrawerMeters({ rows }: { rows: MeterRow[] }) {
  return (
    <div className="cgp-wins">
      {rows.map((w) => (
        <div key={w.key} className="cgp-win" title={w.hint}>
          <div className="cgp-win-head">
            <span className="cgp-win-k">{w.label}</span>
            {w.detail ? <span className="cgp-win-reset">{w.detail}</span> : null}
            <span className="cgp-win-v">{pctText(w.percent)}</span>
          </div>
          <span className="gauge-track">
            <i
              style={{
                width: `${meterWidth(w.percent)}%`,
                background: w.percent != null ? meterColor(w.percent) : "transparent",
              }}
            />
          </span>
        </div>
      ))}
    </div>
  );
}

/** 还没有用量快照时那一节：查得了就给「查一次」，查不了说为什么。 */
export function UsageEmpty({ ctx, blocked = "重新授权之后才能查用量。" }: { ctx: DeviceDrawerCtx; blocked?: string }) {
  return (
    <DrawerSection title="用量">
      <div className="cgp-line">
        <span className="cgp-none">{ctx.usable ? "还没查过这个号的用量。" : blocked}</span>
        {ctx.refresh ? (
          <button type="button" className="btn btn-sm" disabled={ctx.refreshing} onClick={ctx.refresh}>
            {ctx.refreshing ? <Spinner /> : <Icon name="refresh" size={12} />}
            查一次
          </button>
        ) : null}
      </div>
    </DrawerSection>
  );
}

/**
 * 「切到本机客户端」：把这个号写进本机那个 IDE 的登录（Kiro / Antigravity）。
 *
 * 本机已经登着它时是一枚灰掉的「客户端在用」，和「网关正在用」一个说法。会退出 / 重启那个 IDE 的
 * 平台给 `confirmMessage`（一句话说后果）：先 `confirm({ danger })` 再做；不会的直接做。结果一句 toast，
 * 不用横幅。
 */
export function ClientSwitchKey({
  client,
  active,
  shown,
  confirmMessage,
  onSwitch,
  onSwitched,
}: {
  /** 客户端的名字（「Kiro」「Antigravity」）。 */
  client: string;
  /** 本机客户端此刻登着的就是这个号。 */
  active: boolean;
  shown: string;
  confirmMessage?: string;
  /** 真去切。返回完成提示的副行（「Kiro 开着，重载窗口后生效」），没有就是 null。失败就抛。 */
  onSwitch: () => Promise<string | null>;
  /** 切完之后页面重读「客户端登着哪个号」，这枚键跟着变成「客户端在用」。 */
  onSwitched: () => Promise<void>;
}) {
  const [busy, setBusy] = useState(false);

  if (active) {
    return (
      <button type="button" className="btn btn-sm btn-soft" disabled title={`本机 ${client} 此刻登着这个号`}>
        <Icon name="switcher" size={13} />
        客户端在用
      </button>
    );
  }

  async function go() {
    if (busy) return;
    if (confirmMessage) {
      const ok = await confirm(confirmMessage, { title: `把本机 ${client} 切到 ${shown}？`, okLabel: "切号", danger: true });
      if (!ok) return;
    }
    setBusy(true);
    let detail: string | null;
    try {
      detail = await onSwitch();
    } catch (err) {
      setBusy(false);
      toast.error(`没能切换本机 ${client}`, { detail: err });
      return;
    }
    // 已经切过去了：重读失败也不能报成「没能切换」，那只是这枚键晚一点变样。
    await onSwitched().catch(() => undefined);
    setBusy(false);
    toast.ok(`本机 ${client} 已切到 ${shown}`, detail ? { detail, duration: 5000 } : undefined);
  }

  return (
    <button
      type="button"
      className="btn btn-sm btn-soft"
      disabled={busy}
      title={`把这个号写进本机 ${client} 的登录`}
      onClick={() => void go()}
    >
      {busy ? <Spinner /> : <Icon name="switcher" size={13} />}
      切到本机客户端
    </button>
  );
}
