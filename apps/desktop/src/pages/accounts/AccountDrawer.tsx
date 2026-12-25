/**
 * 一个账号的详情：右侧抽屉。
 *
 * 抽屉而不是居中弹窗：列表还在左边，关掉之后眼睛仍落在刚才那张卡上；纵向空间也
 * 更宽裕，账单里的模型明细不用再挤。也**不在卡内展开** —— 详情的形状和一张卡差太远。
 *
 * 标题区把这个号的「身份」摆齐：邮箱（跟全局打码走）、档位、健康度、用量几时更新、备注（可就地改）。
 * 动作也在标题区 —— 刷新 / 授权 / 切号 是来这一页最常按的三个键，不该藏在页脚；切号是这一屏唯一的墨色主键。
 * 「切号」就地做（`SwitchKey`）：热切按两下，重置机器码或 Cursor 没在跑时先问一句 —— 只问一次。
 * 切号会把号带进切号池（切号器只认「档」），所以号还不在池里时按钮写「加入切号池并切号」——
 * 一键做完，但不藏着；进了池随时可在下面「所在池」那一行移出。
 * 仅会话（token 导入、没有 refresh）的号切不了，凭证页给它「铸一把 crsr_ Key」当出路。
 *
 * 标题区下面先答「它在哪儿被用着」：切号池里有没有、网关号池里有没有，各一行，能就地加入 /
 * 移出。账号总库是一份、两个使用池是子集（ARCHITECTURE §5.2），以前要走到那两页才知道一个号进了
 * 没进，现在在这个号自己的抽屉里就说清。
 *
 * 然后分三页：概览与用量 / 账单 / 凭证与配置。来意不同，一次只有一种。
 * 账单页拆成两块：上面是 Stripe 订阅实付（标价 / 券 / 发票），下面是用量花费。
 * 「踢掉其它会话」住在凭证页 —— 它管的是这个号的登录态，跟凭证是一回事。
 *
 * 页脚：左边什么时候加的、来源；右边归档 / 取回和删除。删除要按两次 —— 它会连凭证一起清掉，没有回头路。
 *
 * 动作的结果一律 toast（成功一句话，失败带原因），不在抽屉顶上叠横幅：刷新、备注、归档、删除的那几句
 * 由 `AccountInspector` 说，切号和「所在池」的由这里说。只有「上次操作出了错」是这个号自己的状态，
 * 留成一条内联状态条。
 */
import { useEffect, useState, type ReactNode } from "react";
import type { AccountPlacement } from "../../accounts/model";
import { confirmSwitch, readSwitchPlan, switchAccountIntoCursor, type SwitchPlan } from "../../accounts/switchInto";
import { bareAccessJwt, flycursorHint } from "../../accounts/tokenPaste";
import { GATEWAY_MEMBERSHIP_LABEL, inGatewayRoster, usePools, type GatewayMembership, type Pools } from "../../accounts/pools";
import type { Account, AccountUsage, CrsrStatus, GrokBotStatus, KickOutcome, MintedApiKey, SecretKind } from "../../ipc/types";
import { accounts, crsr, errorText, gateway as gatewayApi, grokbot as grokbotApi, switcher as switcherApi } from "../../ipc/api";
import { gatewayChanged } from "../../relay/gatewayBus";
import { go, routeHash } from "../../shell/nav";
import { confirm } from "../../ui/confirm";
import { Banner, CopyButton, Drawer, Health, Icon, Spinner, Switch } from "../../ui/primitives";
import { shownEmail, useEmailMask } from "../../ui/privacy";
import { Tabs } from "../../ui/Segmented";
import { toast } from "../../ui/toast";
import { accountSourceLabel, timeAgo, timeUntil } from "../../ui/format";
import { canQueryUsage, canUseDashboard, hasLiveAccess, isWebSession, sessionOnly } from "../../ui/accounts";
import {
  canAddToSwitchPool,
  canMintApiKey,
  HOT_SWITCH_ARM_MS,
  switchConsequence,
  switchNeedsWebConversion,
} from "../../ui/switcher";
import { BillTab } from "./BillTab";
import { AccountRiskSection } from "./AccountRiskSection";
import { agoText, DrawerSection } from "./ChatGptProviderParts";
import { Dot, KvRow, StatusRow, useArmed, type RowState } from "./CursorDrawerParts";
import "./acct-cursor.css";
import {
  accountProblem,
  blockReasonText,
  bonusSpend,
  money,
  creditPoints,
  meterColor,
  meterWidth,
  onDemandText,
  pctText,
  planLabel,
  planRegime,
  planRegimeHint,
  planSpend,
  planTone,
  resetInShort,
  shortDate,
  shortDateTime,
} from "../../ui/usage";

type Tab = "usage" | "bill" | "creds";

/** 「概览与用量」「凭证与配置」和别的平台同名（规范 §8.3）；Cursor 多「账单」一页。 */
const TABS: Array<{ value: Tab; label: string }> = [
  { value: "usage", label: "概览与用量" },
  { value: "bill", label: "账单" },
  { value: "creds", label: "凭证与配置" },
];

export function AccountDrawer({
  account,
  refreshing,
  inCursor,
  placement,
  placementActions,
  onClose,
  onRefresh,
  onAuthorize,
  onSaveNote,
  onArchive,
  onReload,
  onRemove,
}: {
  account: Account;
  refreshing: boolean;
  /** Cursor 此刻登着的就是这个号。那就没什么可切的 —— 按钮要说出来，不能装作能按。 */
  inCursor: boolean;
  /** 从哪个页面打开，以及这个场景怎样使用它。 */
  placement?: AccountPlacement;
  /** 那一页自己的场景动作（切号页「移除切号快照」、网关页「移出 / 用这个」）：摆进「所在池」对应的那一行。 */
  placementActions?: ReactNode;
  onClose: () => void;
  /** 刷新用量。忙态和结果的那句 toast 都在外层（`AccountInspector`）。 */
  onRefresh: () => void;
  onAuthorize: () => void;
  /** 保存备注。结果的 toast 由外层出；失败了它也不抛，编辑框照常收起。 */
  onSaveNote: (note: string) => Promise<void>;
  /** 归档 / 取回。完成的那句 toast（带 5 秒「撤销」）由外层出。 */
  onArchive: (archived: boolean) => Promise<void>;
  /** 改完凭证、切完号后重新拉一遍列表 —— 卡片上的「有没有 token」「当前登录」要跟着变。 */
  onReload: () => Promise<void>;
  /** 删号。失败时抛出，`DeleteAccount` 停在「删除失败，再试一次？」；删成了由外层说一句并关抽屉。 */
  onRemove: () => Promise<void>;
}) {
  const [tab, setTab] = useState<Tab>("usage");
  const [archiving, setArchiving] = useState(false);
  /** 删除亮出后果时，那句话要整行宽：脚注和归档键先收起来。 */
  const [confirmingDelete, setConfirmingDelete] = useState(false);
  const [masked] = useEmailMask();
  const shown = shownEmail(account.email, masked);
  const u = account.usage;
  const problem = accountProblem(account, u);
  const archived = Boolean(account.archivedAt);
  // 两个池的名单在抽屉这一层拉一次：标题区的主键要按「在不在切号池」换文案，
  // 下面「所在池」那一段也用同一份，切完号刷一次两边一起变。
  const pools = usePools();
  const inSwitchPool = pools.loading ? null : pools.membership(account.email).switcher != null;
  const checked = account.lastCheckedAt ? agoText(account.lastCheckedAt) : null;

  async function toggleArchived() {
    setArchiving(true);
    try {
      await onArchive(!archived);
    } finally {
      setArchiving(false);
    }
  }

  const head = (
    <div className="dr-id">
      <div className="dr-title">
        <span className="dr-email selectable truncate" title={shown}>
          {shown}
        </span>
        {/* 打码只管眼睛：复制的永远是原文，不然粘出去是一串星号。 */}
        <CopyButton value={account.email} icon label="复制邮箱" />
      </div>
      <div className="dr-badges">
        {u?.plan ? (
          <span className={`plan ${planTone(u)}`} title={planRegimeHint(u)}>
            {planLabel(u)}
          </span>
        ) : null}
        <span className="dr-meta">
          {problem ? <Health tone={problem.tone}>{problem.label}</Health> : null}
          {/* IDE 会话 / 网页会话：此刻能用，但到期就掉——把类型与到期时刻摆在最前。 */}
          {sessionOnly(account) && !problem ? (
            <span
              title={
                isWebSession(account)
                  ? "网页会话：进 Cursor IDE 前需先到「凭证与配置」点「换成桌面 session」转成长期号"
                  : `桌面 / IDE 会话：可直接切进 Cursor 客户端，到期后失效${account.hasApiKey ? "（另含 crsr_ API Key）" : ""}`
              }
            >
              <Health
                tone={
                  hasLiveAccess(account) || account.availability === "ide_session" || account.availability === "web_session"
                    ? "warn"
                    : "bad"
                }
              >
                {hasLiveAccess(account)
                  ? `${isWebSession(account) ? "网页会话" : "IDE 会话"} · ${timeUntil(Date.parse(account.accessExpiresAt!))}到期`
                  : account.availability === "web_session"
                    ? "网页会话"
                    : account.availability === "ide_session"
                      ? "IDE 会话"
                      : "会话已过期"}
              </Health>
            </span>
          ) : null}
          <span>{checked == null ? "还没查过用量" : checked === "刚刚" ? "用量刚刚更新" : `用量 ${checked}更新`}</span>
        </span>
      </div>
      <NoteLine key={account.id} note={account.note ?? ""} onSave={onSaveNote} />
      <div className="dr-actions">
        {/* 刷新只留图标 —— 这一排该只有「授权」和主键带字。 */}
        {canQueryUsage(account) ? (
          <button
            type="button"
            className="btn btn-sm btn-icon btn-soft"
            data-tip={
              refreshing
                ? "刷新中…"
                : account.hasApiKey && !account.hasRefresh && !hasLiveAccess(account)
                  ? "刷新基础用量，走 API Key"
                  : "刷新用量"
            }
            aria-label="刷新用量"
            disabled={refreshing}
            onClick={onRefresh}
          >
            <Icon name="refresh" size={14} className={refreshing ? "is-spinning" : undefined} />
          </button>
        ) : null}
        <button type="button" className="btn btn-sm btn-soft" onClick={onAuthorize}>
          <Icon name="external" size={13} />
          {account.hasRefresh ? "重新授权" : "授权"}
        </button>
        <IsolatedLaunchKey account={account} shown={shown} />
        <SwitchKey
          account={account}
          shown={shown}
          inCursor={inCursor}
          inSwitchPool={inSwitchPool}
          onSwitched={async () => {
            // 切号会顺带入池；不刷的话「所在池」那一行还写着「未加入」，主键也还写着「加入切号池并切号」。
            await Promise.all([pools.reload(), onReload()]);
          }}
        />
      </div>
    </div>
  );

  const foot = (
    <>
      {confirmingDelete ? null : (
        <span className="dr-foot-meta">
          {agoText(account.createdAt)}添加
          <span className="dr-foot-sep">·</span>
          {accountSourceLabel(account.source)}
          {archived ? (
            <>
              <span className="dr-foot-sep">·</span>
              已归档
            </>
          ) : null}
        </span>
      )}
      <span className="cdr-foot-acts">
        {/* 归档只是收起来、凭证不动，所以不先问；按错了，完成那句 toast 上 5 秒内能撤销。 */}
        {confirmingDelete ? null : (
          <button
            type="button"
            className="btn btn-sm"
            disabled={archiving}
            title={archived ? "放回账号列表，重新参与刷新和网关接力" : "收进「已归档」：不列、不刷、不进网关候选，凭证原样留着"}
            onClick={() => void toggleArchived()}
          >
            {archiving ? <Spinner /> : <Icon name={archived ? "undo" : "archive"} size={13} />}
            {archived ? "取回" : "归档"}
          </button>
        )}
        <DeleteAccount onConfirm={onRemove} onArmedChange={setConfirmingDelete} />
      </span>
    </>
  );

  return (
    <Drawer label={`账号详情 ${shown}`} onClose={onClose} head={head} footer={foot}>
      <div className="dr-body">
        {account.lastError ? <Banner tone="warn" title="上次操作出了错" hint={account.lastError} /> : null}

        <UsedIn
          account={account}
          shown={shown}
          pools={pools}
          placement={placement}
          placementActions={placementActions}
          onChanged={onReload}
        />

        <Tabs<Tab> size="sm" value={tab} items={TABS} onChange={setTab} label="账号详情分页" className="cdr-tabs" />

        {tab === "usage" ? (
          <UsageTab account={account} refreshing={refreshing} onRefresh={onRefresh} onReload={onReload} />
        ) : null}
        {tab === "bill" ? <BillTab account={account} onReload={onReload} /> : null}
        {tab === "creds" ? <CredsTab account={account} onChanged={onReload} /> : null}
      </div>
    </Drawer>
  );
}

/* ── 切号 ─────────────────────────────────────────────────────────────────── */

/**
 * 标题区的主键：把这个号切进 Cursor。
 *
 * 打开抽屉时读一次判据（`readSwitchPlan`）。热切第一下只把键变成「确认热切？」，3 秒内再点才执行，
 * 不点就自己复原（规范 §4）：不弹框，但也不能一碰就把 IDE 里正在用的号换掉。重置机器码、Cursor
 * 没在跑，先用确认框问一句。问过就执行 —— `switchAccountIntoCursor(…, { confirmed: true })` 不再问第二遍。
 * 判据没读到也不瞎猜：点下去时现读一次，再按上面的规矩走。
 */
function SwitchKey({
  account,
  shown,
  inCursor,
  inSwitchPool,
  onSwitched,
}: {
  account: Account;
  /** 给人看的名字（打码开着时是打过码的邮箱）：确认框和 toast 里用它。 */
  shown: string;
  inCursor: boolean;
  /** 在不在切号池；名单还没回来时是 null —— 先写「切号」，不闪一下「加入切号池并切号」。 */
  inSwitchPool: boolean | null;
  /** 切完（成败都算）让抽屉和页面重读：失败也可能已经入了池。 */
  onSwitched: () => Promise<void>;
}) {
  const [plan, setPlan] = useState<SwitchPlan | null>(null);
  const [armed, setArmed] = useArmed();
  const [busy, setBusy] = useState(false);
  const [masked] = useEmailMask();
  const switchable = canAddToSwitchPool(account);
  const blocked = plan?.blockedReason ?? null;

  useEffect(() => {
    let alive = true;
    // 读不到先留空：点下去时会再读一次，那一次还读不到才说出来。
    readSwitchPlan().then(
      (next) => {
        if (alive) setPlan(next);
      },
      () => undefined,
    );
    return () => {
      alive = false;
    };
  }, []);

  // 条件变了（成了冷切、开始切了、Cursor 已经登着它）就撤掉，免得第二下按出另一种切法。
  useEffect(() => {
    if (plan?.kind !== "hot" || busy || inCursor) setArmed(false);
  }, [plan?.kind, busy, inCursor, setArmed]);

  async function click() {
    if (busy) return;
    let p = plan;
    if (!p) {
      try {
        p = await readSwitchPlan();
        setPlan(p);
      } catch (err) {
        toast.error("读不到 Cursor 的状态，没法切号", { detail: err });
        return;
      }
    }
    if (p.blockedReason) {
      toast.error("现在不能切号", { detail: p.blockedReason });
      return;
    }
    if (p.kind === "hot") {
      if (!armed) {
        setArmed(true);
        return;
      }
      setArmed(false);
    } else if (!(await confirmSwitch(shown, p))) {
      return;
    }
    setBusy(true);
    try {
      // 切换前在线探活：提前发现已失效(401)、欠费(past_due)或额度打满，避免盲切中断工作流。
      try {
        const probe = await accounts.probeHealth(account.id);
        if (!probe.ok && probe.warning) {
          const proceed = await confirm(
            `切号前在线探活发现异常：${probe.warning}\n\n仍要继续切入 ${shown} 吗？`,
            { title: "账号状态异常提醒", okLabel: "仍要切号", danger: true },
          );
          if (!proceed) {
            return;
          }
        }
      } catch {
        // 探活本身网络异常时不阻断切号，交由后续流程处理
      }
      const outcome = await switchAccountIntoCursor(account, { confirmed: true });
      toast.ok(`已切到 ${shownEmail(outcome?.email || account.email, masked)}`);
    } catch (err) {
      toast.error("切号失败", { detail: err });
    } finally {
      setBusy(false);
    }
    // 切完 Cursor 就在跑了，下一次的切法可能不一样了。
    void readSwitchPlan().then(setPlan, () => undefined);
    await onSwitched();
  }

  if (inCursor) {
    return (
      <button type="button" className="btn btn-sm dr-cta" disabled title="Cursor 现在登着的就是它">
        <Icon name="switcher" size={13} />
        Cursor 正在用
      </button>
    );
  }

  return (
    <button
      type="button"
      className={`btn btn-sm btn-primary dr-cta cdr-cta${armed ? " is-armed" : ""}`}
      disabled={!switchable || busy || blocked != null}
      onClick={() => void click()}
      title={switchTitle(account, plan, inSwitchPool, armed)}
      aria-live="polite"
    >
      {busy ? <Spinner /> : <Icon name="switcher" size={13} />}
      {busy ? "切换中" : armed ? "确认热切？" : inSwitchPool === false ? "加入切号池并切号" : "切号"}
    </button>
  );
}

/** 独立配置多开键：不关闭当前主窗口，以专属 --user-data-dir + 固定机器码拉起新窗口。 */
function IsolatedLaunchKey({ account, shown }: { account: Account; shown: string }) {
  const [busy, setBusy] = useState(false);
  const canLaunch =
    account.status !== "dead" &&
    (account.hasRefresh || (hasLiveAccess(account) && account.accessTokenType === "session"));

  async function launch() {
    if (busy || !canLaunch) return;
    setBusy(true);
    try {
      const res = await accounts.launchIsolated(account.id);
      toast.ok(
        `已为 ${shown} 开启独立窗口（机器码 ${res.machineShort}，${res.extensionsShared ? "已共享扩展" : "独立扩展"}）`,
      );
    } catch (err) {
      toast.error("独立窗口多开失败", { detail: err });
    } finally {
      setBusy(false);
    }
  }

  return (
    <button
      type="button"
      className="btn btn-sm btn-soft"
      disabled={!canLaunch || busy}
      onClick={() => void launch()}
      title={
        canLaunch
          ? "用独立配置目录新开一个 Grok Build / Cursor 窗口（绑定固定机器码、共享扩展，磁盘增量约 20MB），不中断当前正在跑的主窗口"
          : account.accessTokenType === "web"
            ? "网站 web 会话不能直接多开，请先转成桌面 session 或重新授权"
            : "需要 refresh token 或未过期的桌面 session"
      }
    >
      {busy ? <Spinner /> : <Icon name="external" size={13} />}
      {busy ? "启动中" : "独立多开"}
    </button>
  );
}

/** 主键上的说明：为什么按不动，或者按下去会对 Cursor 做什么。 */
function switchTitle(account: Account, plan: SwitchPlan | null, inSwitchPool: boolean | null, armed: boolean): string {
  if (!canAddToSwitchPool(account)) {
    if (account.status === "dead") return "这个号已失效";
    return sessionOnly(account)
      ? "这个号的 session token 已过期，写进 Cursor 只会显示掉登录。到「凭证与配置」粘一份新的，或授权一次拿到 refresh_token。"
      : "切号要一把活着的会话：粘一份 session token，或授权一次拿到 refresh_token。";
  }
  if (plan?.blockedReason) return plan.blockedReason;
  if (armed) return `${HOT_SWITCH_ARM_MS / 1000} 秒内再点一下执行`;
  return [
    inSwitchPool === false ? "先把它加进切号池，之后随时可在「所在池」移出。" : "",
    plan ? switchConsequence(plan.kind, plan.cursorRunning) : "",
    plan?.kind === "hot" ? "点两下执行。" : "",
    switchNeedsWebConversion(account)
      ? "这个号是网站 web token：首次切号会先自动换成桌面登录，几秒就好，不用密码或验证码；之后就是长期号。"
      : sessionOnly(account)
        ? "这个号只有 session token：Cursor 会拿它自己续期，到期前都能用。"
        : "",
  ].join("");
}

/* ── 所在池 ───────────────────────────────────────────────────────────────── */

/** 网关号池那一行前面的点：正在接力绿、接力时跳过琥珀；名单外的压暗。 */
const GATEWAY_ROW_STATE: Record<GatewayMembership, RowState> = {
  current: "live",
  enrolled: "in",
  skipped: "warn",
  available: "none",
  none: "none",
};

/**
 * 这个号在哪儿被用着：切号池一行、网关号池一行。
 *
 * 每行右边一个键：没进就「加入」，进了就「移出」。移出切号池会删掉登录态快照、移出正在接力的号
 * 会让网关换号，这两种先问一句。从切号页 / 网关页打开时，那一页自己的场景动作（「移除切号快照」
 * 「用这个」）就摆在对应那一行里、替掉这里的键 —— 同一件事两个入口会让人以为是两件事。
 */
function UsedIn({
  account,
  shown,
  pools,
  placement,
  placementActions,
  onChanged,
}: {
  account: Account;
  /** 给人看的名字（跟全局打码走）：确认框里用它。 */
  shown: string;
  /** 抽屉那一层拉好的名单：标题区主键和这里共用一份，谁改了另一边立刻跟上。 */
  pools: Pools;
  placement?: AccountPlacement;
  placementActions?: ReactNode;
  onChanged: () => Promise<void>;
}) {
  const [busy, setBusy] = useState<"switcher" | "gateway" | null>(null);
  const m = pools.membership(account.email);
  const profile = m.switcher;
  const gwIn = inGatewayRoster(m.gateway);
  const scene = placement && placement.kind !== "library" ? placement : null;
  // 场景动作替掉哪一行的键。没给场景动作（比如切号页里一个还没进池的号）就还用这里自己的。
  const sceneAt = placementActions && (scene?.kind === "switcher" || scene?.kind === "gateway") ? scene.kind : null;

  async function act(which: "switcher" | "gateway", work: () => Promise<unknown>, msg: { ok: string; error: string }) {
    setBusy(which);
    try {
      await work();
      // 网关名单变了：侧栏底座、概览这些看着网关的地方也立刻重读，不等下一轮轮询。
      if (which === "gateway") gatewayChanged();
      toast.ok(msg.ok);
    } catch (err) {
      toast.error(msg.error, { detail: err });
    } finally {
      // 名单重读完再放开键：不然键先恢复成「加入」，过一拍才变成「移出」。失败了也重读，可能做了一半。
      await pools.reload();
      setBusy(null);
    }
    await onChanged();
  }

  async function leaveSwitcher(id: string) {
    const ok = await confirm(`会删掉为 ${shown} 保存的登录态快照；账号本身不受影响，随时能再加。`, {
      title: "移出切号池？",
      okLabel: "移出",
      danger: true,
    });
    if (!ok) return;
    await act("switcher", () => switcherApi.remove(id), { ok: "已移出切号池", error: "没能移出切号池" });
  }

  async function leaveGateway() {
    // 没在接力的号拿出来不影响任何请求，直接移出；正在接力的，下一个请求就换号，先问一句。
    if (m.gateway === "current") {
      const ok = await confirm(`网关正在用 ${shown}。移出后下一个请求会换号，进行中的对话会丢上游缓存。`, {
        title: "移出网关号池？",
        okLabel: "移出",
        danger: true,
      });
      if (!ok) return;
    }
    await act("gateway", () => gatewayApi.unenroll(account.email), { ok: "已移出网关号池", error: "没能移出网关号池" });
  }

  // 名单没回来之前不给键：先按「加入」、过一拍它变成「移出」，比没有键更糟。
  const switcherKey = pools.loading ? null : profile ? (
    <button type="button" className="btn btn-sm btn-quiet cdr-leave" disabled={busy != null} onClick={() => void leaveSwitcher(profile.id)}>
      {busy === "switcher" ? <Spinner /> : "移出"}
    </button>
  ) : (
    <button
      type="button"
      className="btn btn-sm"
      disabled={busy != null || !canAddToSwitchPool(account)}
      title={
        canAddToSwitchPool(account)
          ? "把它的登录态拷进切号池，之后可以一键切进 Cursor"
          : account.status === "dead"
            ? "这个号已失效"
            : sessionOnly(account)
              ? "这个号的 session token 已过期；粘一份新的，或授权一次拿到 refresh_token"
              : "切号要一把活着的会话：粘一份 session token，或授权一次拿到 refresh_token"
      }
      onClick={() => void act("switcher", () => accounts.addToSwitchBook(account.id), { ok: "已加入切号池", error: "没能加入切号池" })}
    >
      {busy === "switcher" ? <Spinner /> : "加入"}
    </button>
  );

  const gatewayKey = pools.loading ? null : gwIn ? (
    <button type="button" className="btn btn-sm btn-quiet cdr-leave" disabled={busy != null} onClick={() => void leaveGateway()}>
      {busy === "gateway" ? <Spinner /> : "移出"}
    </button>
  ) : (
    <button
      type="button"
      className="btn btn-sm"
      disabled={busy != null || m.gateway !== "available"}
      title={
        m.gateway === "available"
          ? "交给网关，额度到线时接力用它"
          : account.archivedAt
            ? "归档的号不进网关候选，取回之后才能加"
            : account.status === "dead"
              ? "这个号已失效"
              : "网关用不了它：需要先授权拿到 refresh_token"
      }
      onClick={() => void act("gateway", () => gatewayApi.enroll([account.email]), { ok: "已加入网关号池", error: "没能加入网关号池" })}
    >
      {busy === "gateway" ? <Spinner /> : "加入"}
    </button>
  );

  const [masked] = useEmailMask();
  const [gbStatus, setGbStatus] = useState<GrokBotStatus | null>(null);
  const [gbBusy, setGbBusy] = useState(false);

  useEffect(() => {
    let alive = true;
    grokbotApi.status().then(
      (st) => {
        if (alive) setGbStatus(st);
      },
      () => undefined,
    );
    return () => {
      alive = false;
    };
  }, [account.id]);

  const canLoginGrokBot =
    account.status !== "dead" &&
    !account.archivedAt &&
    (account.hasRefresh || (hasLiveAccess(account) && account.accessTokenType === "session"));
  const gbInstalled = gbStatus?.app.installed ?? false;
  const gbIsCurrent =
    gbStatus?.activeEmail != null &&
    gbStatus.activeEmail.toLowerCase() === account.email.toLowerCase();

  async function loginGrokBotClient() {
    if (!gbInstalled) {
      toast.error("本机未检测到 Grok Bot 客户端");
      return;
    }
    const ok = await confirm(
      `会把本机 Grok Bot 客户端当前登录替换为 ${shownEmail(account.email, masked)}，并自动重启 Grok Bot。`,
      {
        title: "登录到 Grok Bot 客户端",
        okLabel: "立即登录",
        danger: true,
      },
    );
    if (!ok) return;
    setGbBusy(true);
    try {
      await grokbotApi.switchClient(account.id);
      toast.ok(`Grok Bot 客户端已改登 ${shownEmail(account.email, masked)}`);
      const next = await grokbotApi.status().catch(() => null);
      if (next) {
        setGbStatus({ ...next, activeEmail: next.activeEmail ?? account.email });
      } else {
        setGbStatus((prev) => (prev ? { ...prev, activeEmail: account.email } : prev));
      }
      await onChanged();
    } catch (err) {
      toast.error("登录 Grok Bot 客户端失败", { detail: err });
    } finally {
      setGbBusy(false);
    }
  }

  return (
    <DrawerSection title="所在池与客户端注入">
      <div className="cdr-rows">
        {/* 不是从两个池的页面打开的（目前没有这种入口）：那一页的身份和动作单独一行，别丢掉。 */}
        {scene && scene.kind !== "switcher" && scene.kind !== "gateway" ? (
          <StatusRow label={scene.label} value={scene.detail ?? "—"} action={placementActions} />
        ) : null}
        <StatusRow
          label="切号池"
          value={
            pools.loading
              ? "…"
              : !profile
                ? "未加入"
                : profile.isCurrent
                  ? "已加入 · Cursor 当前登录"
                  : profile.lastSwitchedAt
                    ? `已加入 · ${timeAgo(profile.lastSwitchedAt)}切过`
                    : "已加入"
          }
          state={pools.loading || !profile ? "none" : profile.isCurrent ? "live" : "in"}
          action={sceneAt === "switcher" ? placementActions : switcherKey}
        />
        <StatusRow
          label="Grok Bot 客户端"
          value={
            gbStatus == null
              ? "检测中…"
              : !gbInstalled
                ? "未安装 Grok Bot"
                : gbIsCurrent
                  ? "Grok Bot 当前登录"
                  : gbStatus.activeEmail
                    ? `当前登着 ${shownEmail(gbStatus.activeEmail, masked)}`
                    : gbStatus.app.running
                      ? "已安装 · 运行中"
                      : "已安装 · 未运行"
          }
          state={!gbInstalled ? "none" : gbIsCurrent ? "live" : "in"}
          action={
            gbIsCurrent ? (
              <button type="button" className="btn btn-sm" disabled>
                当前登录
              </button>
            ) : (
              <button
                type="button"
                className="btn btn-sm"
                disabled={busy != null || gbBusy || !gbInstalled || !canLoginGrokBot}
                title={
                  !gbInstalled
                    ? "本机未安装 Grok Bot 客户端"
                    : canLoginGrokBot
                      ? "直接将该账号写入本机 Grok Bot 客户端并重启登录"
                      : account.accessTokenType === "web"
                        ? "网站会话（type=web）不能直接登录 Grok Bot，请先转桌面会话或授权"
                        : "需要 refresh_token 或未过期的桌面 session"
                }
                onClick={() => void loginGrokBotClient()}
              >
                {gbBusy ? <Spinner /> : null}
                登录这个号
              </button>
            )
          }
        />
        <StatusRow
          label="聚合网关 / Grok Bot"
          value={pools.loading ? "…" : `${GATEWAY_MEMBERSHIP_LABEL[m.gateway]}${gwIn ? " · 同号一体" : ""}`}
          state={pools.loading ? "none" : GATEWAY_ROW_STATE[m.gateway]}
          title={
            m.gateway === "skipped"
              ? "名单里有它，但此刻拿不到凭证，接力时跳过"
              : "加入后同一账号自动同时用于本地聚合网关与 Grok Bot 原生反代（grokbot/）"
          }
          action={sceneAt === "gateway" ? placementActions : gatewayKey}
        />
      </div>
    </DrawerSection>
  );
}

/* ── 备注 ─────────────────────────────────────────────────────────────────── */

/** 备注就地改。点文字进入编辑，回车保存、Esc 放弃。 */
export function NoteLine({ note, onSave }: { note: string; onSave: (note: string) => Promise<void> }) {
  const [editing, setEditing] = useState(false);
  const [draft, setDraft] = useState(note);
  const [saving, setSaving] = useState(false);

  useEffect(() => {
    if (!editing) setDraft(note);
  }, [note, editing]);

  async function commit() {
    const next = draft.trim();
    if (next === note) {
      setEditing(false);
      return;
    }
    setSaving(true);
    try {
      await onSave(next);
      setEditing(false);
    } finally {
      setSaving(false);
    }
  }

  if (!editing) {
    return (
      <button type="button" className={note ? "note-line" : "note-line is-empty"} onClick={() => setEditing(true)}>
        <Icon name="pencil" size={12} />
        <span className="truncate">{note || "添加备注"}</span>
      </button>
    );
  }

  return (
    <form
      className="note-edit"
      onSubmit={(e) => {
        e.preventDefault();
        void commit();
      }}
    >
      <input
        className="input"
        autoFocus
        value={draft}
        disabled={saving}
        placeholder="这个号是谁的、用来干什么"
        onChange={(e) => setDraft(e.target.value)}
        onKeyDown={(e) => {
          // 抽屉也在听 Esc；这里先拦住，免得放弃编辑的同时把抽屉也关了。
          if (e.key === "Escape") {
            e.preventDefault();
            e.stopPropagation();
            setEditing(false);
          }
        }}
      />
      {/* 次要键：抽屉标题区已经有这一屏唯一的墨色主键（切号），改备注时不再多出第二枚。 */}
      <button type="submit" className="btn btn-sm" disabled={saving}>
        {saving ? <Spinner /> : "保存"}
      </button>
      <button type="button" className="btn btn-sm" disabled={saving} onClick={() => setEditing(false)}>
        取消
      </button>
    </form>
  );
}

/* ── 踢会话 ───────────────────────────────────────────────────────────────── */

/**
 * 一键踢掉 Cursor 侧其它活跃会话（IDE / 网页 / 移动端…），尽量保留 AetherHub 手里这把。
 *
 * 对不上当前会话时会全踢，AetherHub 这把也会掉、要重新授权 —— 所以先用危险确认框问一句（焦点落在「取消」上），
 * 正文一句话说后果。结果走 toast：踢了几个、AetherHub 这把保没保住；没保住的那种是红点，因为接下来得动手。
 */
function KickSessions({ accountId, onDone }: { accountId: string; onDone: () => Promise<void> }) {
  const [busy, setBusy] = useState(false);

  async function kick() {
    const ok = await confirm("会把 IDE、网页、移动端上 AetherHub 以外的 Cursor 登录全部踢下线。对不上 AetherHub 这把时会连它一起踢，之后要重新授权。", {
      title: "踢掉其它会话？",
      okLabel: "踢掉",
      danger: true,
    });
    if (!ok) return;
    setBusy(true);
    let outcome: KickOutcome;
    try {
      outcome = await accounts.kickSessions(accountId);
    } catch (err) {
      toast.error("没踢成其它会话", { detail: err });
      setBusy(false);
      return;
    }
    // 先重读再说结果：卡片上的「掉登录」要和那句话同时出现。
    await onDone();
    setBusy(false);
    const failed = outcome.failed ? `另有 ${outcome.failed} 个没踢掉` : null;
    if (outcome.keptCurrent || outcome.refreshAlive) {
      toast.ok(outcome.revoked ? `已踢掉 ${outcome.revoked} 个会话` : "没有别的会话在登着", {
        detail: [outcome.keptCurrent ? "AetherHub 这把保留着" : "AetherHub 这把被踢了，refresh_token 还能用，会自己换新的", failed].filter(Boolean).join("；"),
      });
    } else {
      toast.error(`已踢掉 ${outcome.revoked} 个会话，AetherHub 这把也掉了`, {
        detail: ["到标题区点「重新授权」，授权一次就能接着用", failed].filter(Boolean).join("；"),
      });
    }
  }

  return (
    <button type="button" className="btn btn-sm" disabled={busy} onClick={() => void kick()}>
      {busy ? <Spinner /> : <Icon name="logout" size={13} />}
      踢掉其它会话
    </button>
  );
}

/* ── 删除 ─────────────────────────────────────────────────────────────────── */

/**
 * 两步删除。第一步只是亮出后果，第二步才真删。
 *
 * 未上膛时是一个安静的文字键（红只出现在 hover）：页脚不该常驻一个红框，它会跟标题区
 * 那个主 CTA 抢注意力，而删除并不是这一屏想让人做的事。
 */
export function DeleteAccount({
  onConfirm,
  warning = "会连同 refresh_token 和密码一起从本机清除，不可恢复；在切号池里的话也一并移出。",
  label = "删除账号",
  onArmedChange,
}: {
  onConfirm: () => Promise<void>;
  warning?: string;
  /** 键上的字。供应商写「删除供应商」。 */
  label?: string;
  /**
   * 亮出后果那一步开了 / 收了。页脚靠它把旁边的键和脚注先收起来，让那句后果占满一整行
   * （以前是页脚样式里用 `:has(.confirm)` 反查这个组件的内部结构）。
   */
  onArmedChange?: (armed: boolean) => void;
}) {
  const [armed, setArmedState] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<unknown>(null);
  function setArmed(next: boolean) {
    setArmedState(next);
    onArmedChange?.(next);
  }

  if (!armed) {
    return (
      <button type="button" className="btn btn-sm btn-quiet btn-danger" onClick={() => setArmed(true)}>
        <Icon name="trash" size={13} />
        {label}
      </button>
    );
  }

  return (
    <div className="confirm">
      <span className="confirm-text">{error ? "删除失败，再试一次？" : warning}</span>
      <button type="button" className="btn btn-sm" disabled={busy} onClick={() => setArmed(false)}>
        取消
      </button>
      <button
        type="button"
        className="btn btn-sm btn-danger is-armed"
        disabled={busy}
        onClick={() =>
          void (async () => {
            setBusy(true);
            setError(null);
            try {
              await onConfirm();
            } catch (err) {
              setError(err);
              setBusy(false);
            }
          })()
        }
      >
        {busy ? <Spinner /> : "确认删除"}
      </button>
    </div>
  );
}

/* ── 用量 ─────────────────────────────────────────────────────────────────── */

/**
 * 「概览与用量」：订阅额度还剩多少 → 四个额度桶各用了多少 → 赠送积分 → 按需计费。
 *
 * 一块一个 `DrawerSection`，块与块之间一道发丝线；不套卡，也不再垫四块灰底小卡。四个桶排成一列
 * （标签 · 进度条 · 百分比，下一行副说明），一列扫下来长短和数字上下对齐。颜色只在条上
 * （`meterColor`，和账号卡同一套阈值），字一律中性；没有数的桶写「—」、条不填，不画成 0%。
 */
function UsageTab({
  account,
  refreshing,
  onRefresh,
  onReload,
}: {
  account: Account;
  refreshing: boolean;
  onRefresh: () => void;
  onReload: () => Promise<void>;
}) {
  const u = account.usage;
  if (!u) {
    return (
      <div className="dr-blank">
        <p>还没查过这个号的用量。</p>
        {canQueryUsage(account) ? (
          <>
            {/* 结果那句 toast 由外层（`AccountInspector`）出，这里只管按下去。 */}
            <button type="button" className="btn btn-sm" disabled={refreshing} onClick={onRefresh}>
              {refreshing ? <Spinner /> : <Icon name="refresh" size={13} />}
              查一次用量
            </button>
            {account.hasApiKey && !account.hasRefresh && !hasLiveAccess(account) ? (
              <p className="faint tiny">走 API Key，只能看到花费流水，没有额度百分比。</p>
            ) : null}
          </>
        ) : (
          <p className="faint tiny">
            {sessionOnly(account)
              ? "会话已过期，到凭证页粘一份新的 session token 或 crsr_ API Key。"
              : "先授权拿到 refresh_token，或到凭证页填 crsr_ API Key 查基础用量。"}
          </p>
        )}
      </div>
    );
  }
  if (u.via === "apiKey") return <KeyUsage usage={u} />;

  const now = Date.now();
  const spend = planSpend(u);
  const bonus = bonusSpend(u);
  const bot = u.bot;
  const isXSub = planRegime(u) === "x";
  const hasSplitBuckets = u.autoPercentUsed != null || u.apiPercentUsed != null;

  return (
    <div className="cdr-pane">
      <DrawerSection
        title="额度使用情况"
        aside={u.cycleEnd ? <span className="mono">{resetInShort(u.cycleEnd, now)}</span> : undefined}
      >
        <div className="cgp-wins">
          <MeterRow
            label="总额度"
            percent={u.totalPercentUsed ?? null}
            detail={u.cycleEnd ? resetInShort(u.cycleEnd, now) : null}
            hint={isXSub ? "X 订阅共享周额度已用比例（Grok / Composer 等模型）" : "月账期总额度已用比例"}
          />
          {!isXSub || hasSplitBuckets ? (
            <>
              <MeterRow
                label="Auto 模型"
                percent={u.autoPercentUsed ?? null}
                hint="Composer 等由 Cursor 调度的模型"
              />
              <MeterRow
                label="API 模型"
                percent={u.apiPercentUsed ?? null}
                hint="Claude、GPT 等指定调用的模型"
              />
            </>
          ) : null}
          {bot ? (
            <MeterRow
              label="Grok Bot 周额"
              percent={bot.access === "blocked" ? null : bot.hasAvailable === false ? 100 : bot.percentUsed ?? null}
              word={bot.access === "blocked" ? "无权限" : bot.hasAvailable === false ? "已耗尽" : undefined}
              detail={
                bot.access === "blocked"
                  ? blockReasonText(bot.blockReason) || "无权限"
                  : bot.resetAt
                    ? resetInShort(bot.resetAt, now)
                    : null
              }
              hint={bot.access === "blocked" ? (blockReasonText(bot.blockReason) || "无权限") : "按周重置，和月账期分开算"}
            />
          ) : null}
        </div>
        {isXSub && !hasSplitBuckets ? (
          <p className="cgp-none">X 订阅合并为按周刷新的单一池；Claude / Gemini 等第三方模型按量扣预充值积分。</p>
        ) : null}
      </DrawerSection>

      <DrawerSection title="账期与消费">
        <div className="kv">
          {u.cycleStart || u.cycleEnd ? (
            <KvRow
              label="当前账期"
              value={`${shortDateTime(u.cycleStart)} → ${shortDateTime(u.cycleEnd)}`}
              mono
            />
          ) : null}
          <KvRow label="本期消费" value={money(spend)} mono />
          {bonus != null && bonus > 0 ? (
            <KvRow label="免费加量" value={money(bonus)} sub="平台补贴" mono />
          ) : null}
          {u.onDemandUsedCents != null && u.onDemandUsedCents > 0 ? (
            <KvRow label="按需已用" value={money(u.onDemandUsedCents)} mono />
          ) : null}
          {u.planLimitCents != null && u.planLimitCents > 0 ? (
            <KvRow label="额度上限" value={money(u.planLimitCents)} sub="官方上报" mono />
          ) : null}
        </div>
      </DrawerSection>

      <GrantSection usage={u} />

      <OnDemandEditor account={account} onReload={onReload} />
    </div>
  );
}

/**
 * 仅 API Key 的号：session 不可用，用量是 crsr_ 兑票后的逐条事件 —— 只有花费，没有额度百分比和账期。
 * 顶上那条「基础用量」是这个号自己的警示状态，留着；其余照样是分区 + 键值行。
 */
function KeyUsage({ usage: u }: { usage: AccountUsage }) {
  const models = [...(u.byModel ?? [])].sort((a, b) => b.cents - a.cents);
  return (
    <div className="cdr-pane">
      <Banner
        tone="warn"
        title="基础用量"
        hint="session 不可用，这次是 crsr_ API Key 兑出来的逐条花费：没有额度百分比、账期和 Grok 周额。完整账单在「账单」页。"
      />
      <DrawerSection title="扣费明细">
        <div className="kv">
          <KvRow label="合计扣费" value={money(u.spendCents)} mono />
          <KvRow label="今天" value={u.today ? money(u.today.cents) : "—"} mono />
          <KvRow label="近 7 天" value={u.week ? money(u.week.cents) : "—"} mono />
        </div>
      </DrawerSection>
      {models.length > 0 ? (
        <DrawerSection title="按模型消费" aside={`${models.length} 个模型`}>
          <div className="cdr-list">
            {models.map((m) => (
              <div key={m.model} className="cdr-list-row">
                <span className="mono truncate" title={m.model}>
                  {m.model}
                </span>
                <span className="cdr-list-v mono">{money(m.cents)}</span>
              </div>
            ))}
          </div>
        </DrawerSection>
      ) : null}
    </div>
  );
}

function MeterRow({
  label,
  percent,
  detail,
  word,
  hint,
}: {
  label: string;
  percent: number | null;
  detail?: string | null;
  word?: string;
  hint?: string;
}) {
  return (
    <div className="cgp-win" title={hint}>
      <div className="cgp-win-head">
        <span className="cgp-win-k">{label}</span>
        {detail ? <span className="cgp-win-reset">{detail}</span> : null}
        <span className={word ? "cgp-win-v" : "cgp-win-v mono"}>{word ?? pctText(percent)}</span>
      </div>
      <span className="gauge-track">
        <i
          style={{
            width: `${meterWidth(percent)}%`,
            background: percent != null ? meterColor(percent) : "transparent",
          }}
        />
      </span>
    </div>
  );
}

/** 赠送积分（credit grant）：只在真有积分时出现，不留空段占位。1 积分 = $1。 */
function GrantSection({ usage: u }: { usage: AccountUsage }) {
  const remaining = u.creditGrantRemainingCents;
  const total = u.creditGrantTotalCents;
  if (remaining == null && total == null) return null;
  const grants = u.creditGrants ?? [];
  const expiries = grants.map((g) => g.expiresAt).filter((t): t is number => t != null && Number.isFinite(t));
  const soonest = expiries.length ? Math.min(...expiries) : null;
  const isXSub = planRegime(u) === "x";
  return (
    <DrawerSection title={isXSub ? "积分余额" : "赠送积分"} aside="1 积分 = $1">
      <div className="kv">
        <KvRow label="剩余" value={creditPoints(remaining)} mono />
        <KvRow
          label="已用"
          value={total != null ? `${creditPoints(u.creditGrantUsedCents)} / ${creditPoints(total)}` : creditPoints(u.creditGrantUsedCents)}
          mono
        />
        {/* 有明细才说有效期：没有明细时不知道，不替它写「永久有效」。 */}
        {grants.length ? (
          <KvRow
            label={grants.length > 1 ? "最早到期" : "有效期"}
            value={soonest != null ? `${shortDate(soonest)} 到期` : "永久有效"}
            sub={soonest != null ? timeUntil(soonest) : undefined}
            mono={soonest != null}
          />
        ) : null}
      </div>
      {grants.length > 1 ? (
        <div className="cdr-list">
          {grants.map((g, i) => (
            <div key={i} className="cdr-list-row">
              <span className="truncate">{g.displayName || `第 ${i + 1} 笔`}</span>
              <span className="cdr-list-sub">{g.expiresAt ? `${timeUntil(g.expiresAt)}到期` : "永久有效"}</span>
              <span className="cdr-list-v mono">
                {creditPoints(g.remainingCents)} / {creditPoints(g.totalCents)}
              </span>
            </div>
          ))}
        </div>
      ) : null}
    </DrawerSection>
  );
}

function dollarsField(cents?: number | null): string {
  if (cents == null || !Number.isFinite(cents)) return "";
  const dollars = cents / 100;
  return Number.isInteger(dollars) ? String(dollars) : dollars.toFixed(2);
}

/** 上限写给人看：整美元不带分位（`$50`），有零头照写（`$12.50`）。 */
function dollarsText(cents: number): string {
  return `$${dollarsField(cents)}`;
}

function parseLimitCents(raw: string): number | null | "invalid" {
  const t = raw.trim();
  if (!t) return null;
  const n = Number(t);
  if (!Number.isFinite(n) || n < 0) return "invalid";
  return Math.round(n * 100);
}

/**
 * 保存前问的那一句。按需会花钱、改的是 Cursor 那边的设置，所以每种改法都问一次；
 * 开成不封顶、改成不封顶用危险确认框（焦点默认在「取消」上）—— 那是没有上限的信用卡扣款。
 * 调用方保证确实有改动（`dirty`），所以「关」只会出现在原本开着的时候。
 */
function onDemandAsk(
  enabled: boolean,
  nextOn: boolean,
  next: number | null,
): { title: string; message: string; okLabel: string; danger: boolean } {
  if (nextOn && !enabled) {
    return next == null
      ? { title: "开启按需计费，不封顶？", message: "包含额度用完后会一直扣信用卡，没有上限。", okLabel: "开启", danger: true }
      : { title: "开启按需计费？", message: `包含额度用完后按需扣信用卡，每月最多 ${dollarsText(next)}。`, okLabel: "开启", danger: false };
  }
  if (!nextOn) return { title: "关闭按需计费？", message: "关闭后，包含额度用完即停。", okLabel: "关闭", danger: false };
  return next == null
    ? { title: "改成不封顶？", message: "包含额度用完后会一直扣信用卡，没有上限。", okLabel: "改成不封顶", danger: true }
    : { title: `把按需上限改成 ${dollarsText(next)}？`, message: `包含额度用完后，每月最多扣到 ${dollarsText(next)}。`, okLabel: "保存", danger: false };
}

/** 做完那一句（成功）和失败那条 toast 的标题。 */
function onDemandDone(enabled: boolean, nextOn: boolean, next: number | null): { ok: string; error: string } {
  if (nextOn && !enabled) {
    return { ok: next == null ? "已开启按需计费，不封顶" : `已开启按需计费，每月最多 ${dollarsText(next)}`, error: "没能开启按需计费" };
  }
  if (!nextOn) return { ok: "已关闭按需计费", error: "没能关闭按需计费" };
  return { ok: next == null ? "按需已改成不封顶" : `按需上限已改成 ${dollarsText(next)}`, error: "没能改按需上限" };
}

/**
 * 按需计费：开关 + 每月上限。这里的「保存」是次要键 —— 一屏只有标题区那一枚墨色主键。
 * 存之前问一句（见 `onDemandAsk`）；存完先重读再说结果，失败把开关和输入框退回 Cursor 那边的现状。
 */
function OnDemandEditor({ account, onReload }: { account: Account; onReload: () => Promise<void> }) {
  const u = account.usage;
  const enabled = Boolean(u?.onDemandEnabled);
  const storedLimit = u?.onDemandLimitCents ?? null;
  const od = onDemandText(u);
  const can = canUseDashboard(account);
  const isXSub = planRegime(u) === "x";

  const [on, setOn] = useState(enabled);
  const [limitText, setLimitText] = useState(dollarsField(enabled ? storedLimit : null));
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    setOn(enabled);
    setLimitText(dollarsField(enabled ? storedLimit : null));
  }, [account.id, enabled, storedLimit]);

  if (isXSub && !enabled) {
    return (
      <DrawerSection title="按需与第三方计费" aside="预充值积分">
        <p className="cgp-none">
          X 订阅无旧版月度后付费按需开关；调用 Claude / Gemini / GPT 等第三方模型及超出周额的部分，需在
          {" "}
          <span className="mono">grok.com/dashboard/billing</span>
          {" "}
          预充值积分。
        </p>
      </DrawerSection>
    );
  }

  const parsed = parseLimitCents(limitText);
  const limitInvalid = on && parsed === "invalid";
  const currentLimit = enabled ? storedLimit : null;
  const dirty = on !== enabled || (on && parsed !== "invalid" && parsed !== currentLimit);

  async function save(nextOn: boolean, nextLimit: number | null) {
    const ask = onDemandAsk(enabled, nextOn, nextLimit);
    if (!(await confirm(ask.message, { title: ask.title, okLabel: ask.okLabel, danger: ask.danger }))) {
      // 开 / 关没确认：开关退回去。只改上限没确认：输入框里的数留着，改一改再存。
      if (nextOn !== enabled) setOn(enabled);
      return;
    }
    const msg = onDemandDone(enabled, nextOn, nextLimit);
    setBusy(true);
    try {
      await accounts.setOnDemand(account.id, nextOn, nextOn ? nextLimit : null);
    } catch (err) {
      toast.error(msg.error, { detail: err });
      setOn(enabled);
      setLimitText(dollarsField(enabled ? storedLimit : null));
      setBusy(false);
      return;
    }
    await onReload();
    setBusy(false);
    toast.ok(msg.ok);
  }

  return (
    <DrawerSection
      title="按需计费"
      aside={
        enabled ? (
          <>
            已用 <span className="mono">{od.value}</span> · {od.sub}
          </>
        ) : (
          "未开启，用完即停"
        )
      }
    >
      <div className="cdr-od">
        <Switch checked={on} disabled={!can || busy} label="开启按需计费" onChange={setOn} />
        <span className="cdr-od-k">每月上限</span>
        <input
          className="input mono cdr-od-limit"
          inputMode="decimal"
          placeholder="不封顶"
          disabled={!can || busy || !on}
          value={limitText}
          aria-invalid={limitInvalid || undefined}
          aria-label="按需每月上限，单位美元；留空表示不封顶"
          onChange={(e) => setLimitText(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter" && dirty && !limitInvalid) void save(on, parsed === "invalid" ? null : parsed);
          }}
        />
        <span className="cdr-od-unit">美元</span>
        <button
          type="button"
          className="btn btn-sm cdr-od-save"
          disabled={!can || busy || !dirty || limitInvalid}
          onClick={() => void save(on, parsed === "invalid" ? null : parsed)}
        >
          {busy ? <Spinner /> : "保存"}
        </button>
      </div>
      {limitInvalid ? <p className="cdr-field-err">上限要填一个金额；留空表示不封顶。</p> : null}
      {!can ? <p className="cgp-none">要一把有效的会话才能改按需设置。</p> : null}
    </DrawerSection>
  );
}

/* ── 凭证 ─────────────────────────────────────────────────────────────────── */

/**
 * 改一条凭证。
 *
 * 输入框是明文的：用户正在**核对自己刚粘进去的东西对不对**，这时候打码只会碍事
 * （多一个空格都查不出来）。清除单独一个键，不靠「存一个空值」——那是两个意图。
 * 「保存」是次要键：一屏只有标题区那一枚墨色主键。
 */
function SecretEditor({
  label,
  current,
  canClear,
  onCancel,
  onSave,
}: {
  label: string;
  current: string;
  canClear: boolean;
  onCancel: () => void;
  onSave: (value: string) => Promise<void>;
}) {
  const [value, setValue] = useState(current);
  const [busy, setBusy] = useState(false);

  const commit = (next: string) => {
    setBusy(true);
    void onSave(next).finally(() => setBusy(false));
  };

  return (
    <form
      className="kv-row is-editing"
      onSubmit={(e) => {
        e.preventDefault();
        if (value.trim()) commit(value);
      }}
    >
      <span className="kv-k">{label}</span>
      <span className="kv-v">
        <input
          className="input mono"
          autoFocus
          spellCheck={false}
          autoComplete="off"
          value={value}
          disabled={busy}
          placeholder="粘贴新的值"
          aria-label={`${label}的新值`}
          onChange={(e) => setValue(e.target.value)}
          onKeyDown={(e) => {
            // 抽屉也在听 Esc，先拦住，免得放弃编辑的同时把抽屉关了。
            if (e.key === "Escape") {
              e.preventDefault();
              e.stopPropagation();
              onCancel();
            }
          }}
        />
        <button type="submit" className="btn btn-sm" disabled={busy || !value.trim()}>
          {busy ? <Spinner /> : "保存"}
        </button>
        {canClear ? (
          <button type="button" className="btn btn-sm btn-quiet btn-danger" disabled={busy} onClick={() => commit("")} title="从本机清除这一条">
            清除
          </button>
        ) : null}
        <button type="button" className="btn btn-sm btn-quiet" disabled={busy} onClick={onCancel}>
          取消
        </button>
      </span>
    </form>
  );
}

const SECRET_LABEL: Record<SecretKind, string> = {
  refresh: "refresh_token",
  access: "access",
  web: "Web 网页 token",
  cursorPassword: "Cursor 密码",
  emailPassword: "邮箱密码",
  recoveryEmail: "辅助邮箱",
  apiKey: "crsr_ API Key",
};

/** 凭证行名：session 仍用 claim 原词；web 写成「Web 网页 token」，免得和桌面 session 混。 */
function accessKindLabel(type?: string | null): string {
  if (type === "web") return SECRET_LABEL.web;
  if (type === "session" || type === "api_key_token") return type;
  return SECRET_LABEL.access;
}

/**
 * 「凭证与配置」：登录凭证 →（网站会话的号）换成桌面 session → CRSR 通道或长期 API Key → 其它设备上的登录。
 *
 * 一段一个 `DrawerSection`，不套框；行是键值行（`KvRow`，凭证行和它同形）和状态行（`StatusRow`）。
 * 动作的结果一律 toast：显示、保存、清除、换 session、铸 Key、踢会话 —— 成功一句话，失败带原因。
 */
function CredsTab({ account, onChanged }: { account: Account; onChanged: () => Promise<void> }) {
  const [masked] = useEmailMask();
  const [revealed, setRevealed] = useState<Partial<Record<SecretKind, string>>>({});
  /** 会话 token 是派生物，不在 `revealed` 那张表里：它没有「未保存 / 修改」这些状态。 */
  const [session, setSession] = useState<string | null>(null);
  const [sessionBusy, setSessionBusy] = useState(false);
  const [editing, setEditing] = useState<SecretKind | null>(null);
  /**
   * 这一趟刚铸出的 Key。记在这一层、不记在「长期 API Key」那一段里：铸完列表一重读，号有了 Key，
   * 那一段就换成了「CRSR 通道」，自己的状态跟着没了 ——「刚铸出 · 几天后到期」要留在 crsr_ 那一行上。
   */
  const [minted, setMinted] = useState<MintedApiKey | null>(null);

  // access 那一行只在它是这个号的命根子时才摆（仅会话）：有 refresh 的号 access 只是换 token 顺手
  // 存下的副产品，摆出来只会让人以为要维护它。
  const held: Array<[SecretKind, boolean]> = [
    ["refresh", account.hasRefresh],
    ...(!account.hasRefresh ? [["access", account.hasAccess] as [SecretKind, boolean]] : []),
    ["web", account.hasWeb ?? false],
    ["cursorPassword", account.hasPassword],
    ["emailPassword", account.hasEmailPassword],
    ["recoveryEmail", account.hasRecoveryEmail],
    ["apiKey", account.hasApiKey],
  ];
  const accessExpiry = account.hasAccess && account.accessExpiresAt ? Date.parse(account.accessExpiresAt) : null;
  const labelOf = (kind: SecretKind) => (kind === "access" ? accessKindLabel(account.accessTokenType) : SECRET_LABEL[kind]);
  const dashboard = canUseDashboard(account);
  const pasteHint = flycursorHint(account.accessTokenType);

  async function reveal(kind: SecretKind) {
    try {
      const value = await accounts.revealSecret(account.id, kind);
      setRevealed((p) => ({ ...p, [kind]: value }));
    } catch (err) {
      toast.error(`没能读出「${labelOf(kind)}」`, { detail: err });
    }
  }

  function hide(kind: SecretKind) {
    setRevealed((p) => {
      const next = { ...p };
      delete next[kind];
      return next;
    });
  }

  async function revealSession() {
    setSessionBusy(true);
    try {
      setSession(await accounts.revealSession(account.id));
    } catch (err) {
      toast.error("没能拼出 WorkosCursorSessionToken", { detail: err });
    } finally {
      setSessionBusy(false);
    }
  }

  async function save(kind: SecretKind, value: string) {
    const label = labelOf(kind);
    try {
      await accounts.setSecret(account.id, kind, value);
    } catch (err) {
      // 编辑框留着：刚粘进去的那串还在，改一改再存。
      toast.error(value ? `「${label}」没保存上` : `没能清除「${label}」`, { detail: err });
      return;
    }
    hide(kind);
    setEditing(null);
    // 先重读再说结果：卡片上「有没有 token」要和那句话一起变。
    await onChanged();
    toast.ok(value ? `已保存「${label}」` : `已清除「${label}」`);
  }

  return (
    <div className="cdr-pane">
      <DrawerSection title="登录凭证" aside="明文只在点「显示」时读出">
        <div className="kv cdr-creds">
          {/* 打码只管眼睛：复制的永远是原文。 */}
          <KvRow label="邮箱" value={shownEmail(account.email, masked)} mono copy={account.email} />
          {held.map(([kind, has]) => {
            const label = labelOf(kind);
            if (editing === kind) {
              return (
                <SecretEditor
                  key={kind}
                  label={label}
                  current={revealed[kind] ?? ""}
                  canClear={has}
                  onCancel={() => setEditing(null)}
                  onSave={(v) => save(kind, v)}
                />
              );
            }
            return (
              <SecretRow
                key={kind}
                label={label}
                token={kind === "access" || kind === "web" || kind === "refresh" || kind === "apiKey"}
                has={has}
                value={revealed[kind]}
                note={
                  // access 有期限，期限就摆在值旁边：过期了要换的就是这一行。
                  kind === "access" && has && accessExpiry != null ? (
                    <ExpiryNote at={accessExpiry} />
                  ) : kind === "apiKey" && has && minted ? (
                    <span className="cdr-kv-sub">
                      刚铸出{minted.expiresAt ? ` · ${timeUntil(Date.parse(minted.expiresAt))}到期` : ""}
                    </span>
                  ) : null
                }
                onReveal={() => void reveal(kind)}
                onHide={() => hide(kind)}
                onEdit={() => setEditing(kind)}
              />
            );
          })}
          {dashboard ? (
            <SessionCookieRow
              type={account.accessTokenType}
              hasRefresh={account.hasRefresh}
              value={session}
              busy={sessionBusy}
              onReveal={() => void revealSession()}
              onHide={() => setSession(null)}
            />
          ) : null}
        </div>
        {dashboard && pasteHint ? <p className="cgp-none">{pasteHint}</p> : null}
      </DrawerSection>

      {switchNeedsWebConversion(account) ? <ConvertSessionRow account={account} onChanged={onChanged} /> : null}

      {account.hasApiKey ? (
        <CrsrCredRow account={account} />
      ) : canMintApiKey(account) ? (
        <MintApiKeyRow account={account} minted={minted} onMinted={setMinted} onChanged={onChanged} onShow={() => void reveal("apiKey")} />
      ) : null}

      {/* 会话管理跟凭证是一回事：都是这个号的登录态。放在这里，页脚就只剩归档和删除。 */}
      {dashboard && account.status !== "dead" ? (
        <DrawerSection title="其它设备上的登录" aside="IDE / 网页 / 移动端">
          <p className="cgp-none">怀疑号被别人用着、或想让旧设备下线，可以把 Cursor 侧其它会话全部踢掉；AetherHub 自己这把会尽量保留。</p>
          <div className="cdr-acts">
            <KickSessions accountId={account.id} onDone={onChanged} />
          </div>
        </DrawerSection>
      ) : null}

      <AccountRiskSection platform="cursor" accountId={account.id} accountLabel={account.email} />
    </div>
  );
}

/**
 * 一条凭证：和 `KvRow` 同一副样子（标签在左、值靠右、行间一道发丝线），只是值后面多两枚键 ——
 * 显示 / 隐藏、修改。线下改过密码、换了一份 token，都从这里改，不用删了账号重加。
 */
function SecretRow({
  label,
  token,
  has,
  value,
  note,
  onReveal,
  onHide,
  onEdit,
}: {
  label: string;
  /** 行名是 token 原名（refresh_token、crsr_ API Key）：等宽字。 */
  token: boolean;
  has: boolean;
  /** 点过「显示」才有；没点过是 undefined，只摆一串点。 */
  value?: string;
  /** 值前面那句弱字（到期时刻、刚铸出）。 */
  note?: ReactNode;
  onReveal: () => void;
  onHide: () => void;
  onEdit: () => void;
}) {
  const verb = has ? "修改" : "填入";
  return (
    <div className="kv-row">
      <span className={token ? "kv-k is-token" : "kv-k"}>{label}</span>
      <span className="kv-v">
        {note}
        {!has ? (
          <span className="cdr-v-faint">未保存</span>
        ) : value != null ? (
          <>
            <code className="secret selectable truncate" title={value}>
              {value}
            </code>
            <CopyButton value={value} icon label={`复制${label}`} />
            <button type="button" className="btn btn-sm btn-icon btn-quiet" onClick={onHide} data-tip="隐藏" aria-label={`隐藏${label}`}>
              <Icon name="eyeOff" size={13} />
            </button>
          </>
        ) : (
          <>
            <span className="secret is-masked">••••••••••••</span>
            <button type="button" className="btn btn-sm btn-icon btn-quiet" onClick={onReveal} data-tip="显示" aria-label={`显示${label}`}>
              <Icon name="eye" size={13} />
            </button>
          </>
        )}
        <button type="button" className="btn btn-sm btn-icon btn-quiet" onClick={onEdit} data-tip={verb} aria-label={`${verb}${label}`}>
          <Icon name="pencil" size={13} />
        </button>
      </span>
    </div>
  );
}

/** access 的期限：活着写「几小时后到期」，过了写「已过期」—— 颜色只在那颗点上。 */
function ExpiryNote({ at }: { at: number }) {
  if (at > Date.now() + 60_000) return <span className="cdr-kv-sub">{timeUntil(at)}到期</span>;
  return (
    <span className="cdr-kv-sub cdr-kv-state">
      <Dot tone="bad" />
      已过期
    </span>
  );
}

/**
 * 派生物：cursor.com 的 WorkosCursorSessionToken cookie 值（user_xxx::access）。有 refresh 时过期自动换；
 * 仅会话的号只在 access 还活着时能拼出来。两种都拼不出的不摆（调用方判）。
 */
function SessionCookieRow({
  type,
  hasRefresh,
  value,
  busy,
  onReveal,
  onHide,
}: {
  type?: string | null;
  hasRefresh: boolean;
  value: string | null;
  busy: boolean;
  onReveal: () => void;
  onHide: () => void;
}) {
  const bare = value != null ? bareAccessJwt(value) : null;
  // session 型的 cookie 里裹着一把裸 JWT：FlyCursor 那种框只收后者，两样都给一枚复制键。
  const split = type === "session" && bare != null && bare !== value;
  return (
    <div className="kv-row">
      <span
        className="kv-k is-token"
        title="user_xxx::<access jwt> 或 <uuid>::<access jwt>，网站 cookie。FlyCursor 的 access token 框不收这一整段。"
      >
        WorkosCursorSessionToken
      </span>
      <span className="kv-v">
        <TokenTypeTag type={type} />
        {value != null ? (
          <>
            <code className="secret selectable truncate" title={value}>
              {value}
            </code>
            <CopyButton value={value} icon label={split ? "复制 cookie" : "复制"} />
            {split && bare ? <CopyButton value={bare} icon label="复制 access token" /> : null}
            <button type="button" className="btn btn-sm btn-icon btn-quiet" onClick={onHide} data-tip="隐藏" aria-label="隐藏">
              <Icon name="eyeOff" size={13} />
            </button>
          </>
        ) : (
          <>
            <span className="secret is-masked">••••••••••••</span>
            <button
              type="button"
              className="btn btn-sm btn-icon btn-quiet"
              disabled={busy}
              onClick={onReveal}
              data-tip={hasRefresh ? "显示；手上那把过期了会先换一把新的" : "显示"}
              aria-label="显示"
            >
              {busy ? <Spinner /> : <Icon name="eye" size={13} />}
            </button>
          </>
        )}
      </span>
    </div>
  );
}

/**
 * JWT `type` claim 原样标出来：`session` / `web` / `api_key_token`。
 *
 * 不翻译、不加「桌面 / 网站」——那几个字才是这把票的身份。小标本身中性；`web` 写进 Cursor 会掉登录，
 * 前面多一颗琥珀点把它和其他两型分开。没解析出来就不猜。
 */
function TokenTypeTag({ type }: { type?: string | null }) {
  if (!type) return null;
  const title =
    type === "session"
      ? "type=session：桌面会话，能切进 Cursor"
      : type === "web"
        ? "type=web：网站会话，写进 Cursor 会掉登录"
        : type === "api_key_token"
          ? "type=api_key_token：crsr_ Key 兑出来的短票，不能当会话"
          : `type=${type}`;
  return (
    <span className="cdr-ttype" title={title}>
      {type === "web" ? <Dot tone="warn" /> : null}
      {type}
    </span>
  );
}

/**
 * 「换成桌面 session」。
 *
 * 拿这个号还活着的网站会话走一次官方 `loginDeepControl` 深链，换出桌面 session + refresh。
 * 无密码、无验证码、不掉原来那个会话。
 *
 * 只对**活着的 web-only 号**出现（`switchNeedsWebConversion`）。切号时本来就会自动做这件事，
 * 单独给一个键是因为它的价值跟切号无关：换完这个号就有了 refresh，从「几小时后就死」变成
 * 能一直续期的长期号，也才能复制出一把别人也能用的 session token。
 */
function ConvertSessionRow({ account, onChanged }: { account: Account; onChanged: () => Promise<void> }) {
  const [busy, setBusy] = useState(false);

  async function convert() {
    setBusy(true);
    try {
      await accounts.convertWebToSession(account.id);
    } catch (err) {
      toast.error("没换成桌面 session", { detail: err });
      setBusy(false);
      return;
    }
    await onChanged();
    setBusy(false);
    toast.ok("已换成桌面 session，这个号能自己续期了");
  }

  return (
    <DrawerSection title="换成桌面 session" aside="不需要密码或验证码">
      <p className="cgp-none">
        这个号手上是一把网站 web token：能查用量、能进网关，但写进 Cursor 会掉登录，而且过期后没法续。
        换一次就有了 refresh_token——从此能切号、能续期、复制出去的 session token 别人也能用。切号时会自动做这件事，在这里可以先做掉。
      </p>
      <div className="cdr-acts">
        <button type="button" className="btn btn-sm" disabled={busy} onClick={() => void convert()}>
          {busy ? <Spinner /> : null}
          换一把桌面 session
        </button>
      </div>
    </DrawerSection>
  );
}

/**
 * 「铸一把 crsr_ Key」。
 *
 * 对仅会话的号这是**保命动作**：那批号没有 refresh、接不了验证码，手上那把 access 一过期整个号就
 * 拿不回来了。铸 key 只认 access（`DashboardService/CreateUserApiKey`），趁它还活着铸出来，额度就不再
 * 挂在一个会死的凭证上。键是次要键（墨色主键只留给标题区的切号），文案把轻重说清。
 *
 * 文案不许含糊两件事：铸完**不能**恢复切号能力；以及这件事有时限。
 * 铸成了 toast 一句，带「显示」：完整的 Key 在上面「crsr_ API Key」那一行，点开就能复制 —— 不再叠横幅。
 */
function MintApiKeyRow({
  account,
  minted,
  onMinted,
  onChanged,
  onShow,
}: {
  account: Account;
  minted: MintedApiKey | null;
  onMinted: (key: MintedApiKey) => void;
  onChanged: () => Promise<void>;
  /** 把「crsr_ API Key」那一行的明文读出来，好复制。 */
  onShow: () => void;
}) {
  const [busy, setBusy] = useState(false);
  const urgent = sessionOnly(account);

  async function mint() {
    setBusy(true);
    let key: MintedApiKey;
    try {
      key = await accounts.mintApiKey(account.id);
    } catch (err) {
      toast.error("没铸成 crsr_ Key", { detail: err });
      setBusy(false);
      return;
    }
    onMinted(key);
    await onChanged();
    setBusy(false);
    toast.ok(`已铸出 ${key.masked}`, {
      detail: key.expiresAt ? `${timeUntil(Date.parse(key.expiresAt))}到期` : undefined,
      action: { label: "显示", onClick: onShow },
      duration: 6000,
    });
  }

  return (
    <DrawerSection title="长期 API Key" aside="不需要密码或验证码">
      <p className="cgp-none">
        {urgent
          ? "这个号只有一把 session token：没有 refresh、接不了验证码，access 一到期就再也拿不回来。趁它还活着铸一把 crsr_，之后查用量、进网关、走 CRSR 通道都不再依赖它。注意 crsr_ 兑出来的 JWT 登不进 Cursor——切号仍要靠那把 session token，它过期就切不了。"
          : "铸一把长期 crsr_ Key 当备份凭证。session 过期后它还能查基础用量、走 CRSR 通道。"}
      </p>
      <div className="cdr-acts">
        <button type="button" className="btn btn-sm" disabled={busy} onClick={() => void mint()}>
          {busy ? <Spinner /> : <Icon name="plus" size={12} />}
          {minted ? "再铸一把" : "铸一把 crsr_ Key"}
        </button>
      </div>
    </DrawerSection>
  );
}

/**
 * 「CRSR 通道」：原生 Agent 面板此刻花的是哪个号的额度，一行状态 + 一枚键。
 * 读不到状态时照实说「读不到」，不装作「未设置」。
 */
function CrsrCredRow({ account }: { account: Account }) {
  const [masked] = useEmailMask();
  const [st, setSt] = useState<CrsrStatus | null>(null);
  const [loadError, setLoadError] = useState<unknown>(null);
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    let alive = true;
    crsr.status().then(
      (next) => {
        if (!alive) return;
        setSt(next);
        setLoadError(null);
      },
      (err: unknown) => {
        if (alive) setLoadError(err);
      },
    );
    return () => {
      alive = false;
    };
  }, [account.id]);

  const cred = st?.credential ?? null;
  const mine = !!cred && cred.accountId === account.id;
  const ownerMatch = cred?.accountEmail?.toLowerCase() === account.email.toLowerCase();
  const usingThis = mine || (ownerMatch && !cred?.accountId);

  async function use() {
    setBusy(true);
    try {
      await crsr.mintForAccount(account.id);
    } catch (err) {
      toast.error(usingThis ? "没兑成新的 CRSR 凭证" : "没能把 CRSR 通道换成这个号", { detail: err });
      setBusy(false);
      return;
    }
    try {
      setSt(await crsr.status());
      setLoadError(null);
    } catch (err) {
      // 换成了，只是没读回来：这一行照实写「读不到」，别让它停在换之前的样子。
      setLoadError(err);
    }
    setBusy(false);
    toast.ok(usingThis ? "已重新兑了一把 CRSR 凭证" : "CRSR 通道已改用这个号");
  }

  const value =
    loadError != null ? (
      "读不到 CRSR 状态"
    ) : !st ? (
      "…"
    ) : usingThis ? (
      cred!.expired ? (
        "这个号 · 下一发自动续"
      ) : (
        `这个号 · ${timeUntil(cred!.expiresAtMs)}续`
      )
    ) : cred ? (
      cred.accountEmail ? (
        <span className="mono">{shownEmail(cred.accountEmail, masked)}</span>
      ) : (
        "另一个号"
      )
    ) : !st.complete ? (
      "补丁还没装，仍可先指定"
    ) : (
      "未设置"
    );

  return (
    <DrawerSection title="CRSR 通道" aside="原生 Agent 面板走这个号的额度">
      <div className="cdr-rows">
        <StatusRow
          label="当前凭证"
          value={value}
          state={loadError != null ? "warn" : usingThis ? "live" : cred ? "in" : "none"}
          title={loadError != null ? errorText(loadError) : undefined}
          action={
            <div className="row" style={{ gap: 6 }}>
              {st && !st.complete ? (
                <button
                  type="button"
                  className="btn btn-sm btn-quiet"
                  onClick={() => {
                    window.location.hash = routeHash(go("accounts", { platform: "cursor", accountTab: "panel", mode: "crsr" }));
                  }}
                >
                  去 API 注入
                </button>
              ) : null}
              <button
                type="button"
                className="btn btn-sm"
                disabled={busy}
                title={st && !st.complete ? "先到「账号 → Cursor → API 注入」安装补丁；指定这个号不必等装完" : undefined}
                onClick={() => void use()}
              >
                {busy ? <Spinner /> : null}
                {usingThis ? "再兑一次" : "用作 CRSR 通道"}
              </button>
            </div>
          }
        />
      </div>
    </DrawerSection>
  );
}
