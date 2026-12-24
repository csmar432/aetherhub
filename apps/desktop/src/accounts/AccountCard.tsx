import type { ReactNode } from "react";
import {
  chatgptOrgLabel,
  chatgptPlanLabel,
  chatgptProblem,
  chatgptRailTone,
  chatgptSubscriptionText,
  chatgptUsable,
  chatgptWindowViews,
  planClass,
} from "../pages/accounts/chatgpt";
import {
  AccountLine,
  AccountResets,
  AccountSpend,
  QuotaBlank,
  QuotaRows,
  QuotaStrip,
  QuotaSummary,
  type RailTone,
} from "../ui/AccountLine";
import { timeAgo } from "../ui/format";
import {
  accountProblem,
  creditPoints,
  planLabel,
  planTone,
  railTone,
  shortDate,
  usageTone,
} from "../ui/usage";
import type { AccountView } from "./model";

export interface AccountCardProps {
  view: AccountView;
  highlighted?: boolean;
  /** Cursor 此刻登着的就是这个号。和抽屉打开的高亮分开，关掉抽屉也还在。 */
  current?: boolean;
  /** 「正在用」那枚胶囊上的字。不给就是 `AccountLine` 的默认「当前登录」；ChatGPT 页写「正在用」。 */
  currentLabel?: string;
  dimmed?: boolean;
  /** 场景徽章：当前登录、正在接力、接力时跳过等。档位由组件自己统一添加。 */
  badges?: ReactNode;
  /** 场景状态；不传时回退到账户本身的问题 / 上次错误。 */
  note?: ReactNode;
  actions?: ReactNode;
  /** 末行左边：它在哪几个池 / 哪几条通道里（`PoolChips`、`ChannelChips`）。见 `AccountLine` 的 `chips`。 */
  chips?: ReactNode;
  /** 末行内联风控胶囊（代理节点绑定 / 强隔离拦截预警 / 机码已锁）。 */
  riskBadge?: ReactNode;
  onOpen?: () => void;
}

/**
 * 一个平台账号在任何列表里的统一卡片。
 *
 * 平台 adapter (`AccountView`) 决定身份、用量和托管能力；页面只注入“它在这个场景里是什么
 * 状态”和右侧动作。切号池、网关池、总账号库因此不会再各自拼一遍档位、额度和更新时间。
 *
 * 头一行克制到最多两样：档位，和一枚说「此刻能不能用」的小标（仅会话 / 仅 Key / 掉登录 / 已失效）。
 * 积分、分组、工作区这些「关于它」的事挪到末行那句灰字里 —— 一排五六枚小标并列时，
 * 真正要看的那一枚反而找不到。「当前登录 / 正在用」由 `current` 给（1px 品牌色描边），不另外染色。
 */
export function AccountCard({
  view,
  highlighted,
  current,
  currentLabel,
  dimmed,
  badges,
  note,
  actions,
  chips,
  riskBadge,
  onOpen,
}: AccountCardProps) {
  // 平台 renderer 必须穷尽：不能默默把 Cursor 四桶套到 ChatGPT 的两个窗口上。
  switch (view.platform) {
    case "cursor":
      return (
        <CursorAccountCard
          view={view}
          highlighted={highlighted}
          current={current}
          currentLabel={currentLabel}
          dimmed={dimmed}
          badges={badges}
          note={note}
          actions={actions}
          chips={chips}
          riskBadge={riskBadge}
          onOpen={onOpen}
        />
      );
    case "chatgpt":
      return (
        <ChatGptAccountCard
          view={view}
          highlighted={highlighted}
          current={current}
          currentLabel={currentLabel}
          dimmed={dimmed}
          badges={badges}
          note={note}
          actions={actions}
          chips={chips}
          riskBadge={riskBadge}
          onOpen={onOpen}
        />
      );
  }
}

/**
 * 末行那句灰字里的一段：`积分 100`、`主力`。`k` 不给就只写值 —— 分组名是用户自己起的，
 * 认得出来；那一行本来就挤，前缀能省则省，全称在悬停气泡里。
 */
function MetaBit({ k, v, title }: { k?: string; v: ReactNode; title?: string }) {
  return (
    <>
      <i className="qf-sep">·</i>
      <span className="qf-i" title={title}>
        {k ? <span className="qf-k">{k}</span> : null}
        <span>{v}</span>
      </span>
    </>
  );
}

function CursorAccountCard({
  view,
  highlighted,
  current,
  currentLabel,
  dimmed,
  badges,
  note,
  actions,
  chips,
  riskBadge,
  onOpen,
}: AccountCardProps & { view: Extract<AccountView, { platform: "cursor" }> }) {
  const managed = view.managed;
  const fullUsage = view.usage.kind === "cursor" ? view.usage.value : null;
  const problem = managed ? accountProblem(managed, fullUsage) : null;
  const defaultNote = problem ? (
    <span className="acct-problem">{problem.label}</span>
  ) : managed?.lastError ? (
    <span className="acct-problem">{managed.lastError}</span>
  ) : null;
  const tone = cursorTone(view);

  const grantRemaining = fullUsage?.creditGrantRemainingCents;
  const tags = managed?.tags?.filter((t) => t.trim()) ?? [];
  // 「关于这个号」的几样小事，接在按需后面、添加时间前面：中性灰字，不再各占一枚小标。
  const about = (
    <>
      {grantRemaining != null && grantRemaining > 0 ? (
        <MetaBit
          k="积分"
          v={creditPoints(grantRemaining)}
          title={`赠送积分剩余：${creditPoints(grantRemaining)} / ${creditPoints(fullUsage?.creditGrantTotalCents)}`}
        />
      ) : null}
      {tags.length > 0 ? <MetaBit v={tags.join("、")} title={`分组：${tags.join("、")}`} /> : null}
    </>
  );

  // 卡片展示按需状态（用量/上限/未开启）与添加时间，不外露总配额与加量（详细账单进抽屉）
  const footSpend = fullUsage ? (
    <span className="qf-meta">
      <AccountSpend usage={fullUsage} />
      {about}
      {managed ? (
        <>
          <i className="qf-sep">·</i>
          <span className="qf-stamp">{timeAgo(managed.createdAt)}添加</span>
        </>
      ) : null}
    </span>
  ) : managed ? (
    <span className="qf-meta">
      <span className="qf-stamp">{timeAgo(managed.createdAt)}添加</span>
      {about}
    </span>
  ) : null;

  const quota = fullUsage ? (
    <QuotaStrip usage={fullUsage} />
  ) : managed?.availability === "logged_out" ? (
    <div className="acct-empty-state is-logged-out">
      <span className="acct-empty-title">登录态失效</span>
      <span className="acct-empty-hint">上游要求重新登录，重新授权后恢复</span>
    </div>
  ) : managed?.availability === "dead" ? (
    <div className="acct-empty-state is-dead">
      <span className="acct-empty-title">凭证已失效</span>
      <span className="acct-empty-hint">此账号已被上游失效，无法使用</span>
    </div>
  ) : (
    <div className="acct-empty-state">
      <span className="acct-empty-title">尚未同步用量</span>
    </div>
  );

  return (
    <AccountLine
      tone={tone}
      dimmed={dimmed ?? managed?.status === "dead"}
      highlighted={highlighted}
      current={current}
      currentLabel={currentLabel}
      onOpen={onOpen}
      openLabel={onOpen ? `查看 ${view.label} 的账号详情` : undefined}
      title={view.label}
      badges={
        <>
          {view.membership ? (
            <span className={`plan ${planTone(view.membership)}`}>
              {planLabel(view.membership)}
            </span>
          ) : null}
          {managed?.availability === "ide_session" ? (
            <span
              className="pill pill-session"
              title={[
                "桌面 / IDE 会话，可直接切进 Cursor 客户端；到期失效",
                managed.accessExpiresAt ? `到期时间：${shortDate(Date.parse(managed.accessExpiresAt))}` : null,
                managed.hasApiKey ? "另含 crsr_ API Key（+Key）" : null,
              ]
                .filter(Boolean)
                .join(" · ")}
            >
              IDE 会话{managed.hasApiKey ? " +Key" : ""}
            </span>
          ) : managed?.availability === "web_session" ? (
            <span
              className="pill pill-web-session"
              title={[
                "网页会话，进 Cursor IDE 前需先转长期号",
                managed.accessExpiresAt ? `到期时间：${shortDate(Date.parse(managed.accessExpiresAt))}` : null,
                managed.hasApiKey ? "另含 crsr_ API Key（+Key）" : null,
              ]
                .filter(Boolean)
                .join(" · ")}
            >
              网页会话{managed.hasApiKey ? " +Key" : ""}
            </span>
          ) : managed?.availability === "api_key" ? (
            <span className="pill pill-key">仅 Key</span>
          ) : managed?.availability === "logged_out" ? (
            <span className="pill pill-warn">掉登录</span>
          ) : managed?.availability === "dead" ? (
            <span className="pill pill-bad">已失效</span>
          ) : null}
          {badges}
        </>
      }
      note={note ?? (managed?.availability === "logged_out" || managed?.availability === "dead" ? null : defaultNote)}
      quota={quota}
      resets={
        fullUsage ? (
          <AccountResets
            usage={fullUsage}
            weeklyLabel={!note && problem?.label.startsWith("Bot") ? null : "Bot"}
          />
        ) : null
      }
      spend={footSpend}
      stamp={
        view.usage.kind === "cursor" && view.usage.checkedAt
          ? `${timeAgo(view.usage.checkedAt)}更新`
          : null
      }
      actions={actions}
      chips={
        chips || riskBadge ? (
          <span className="prov-card-chips">
            {chips}
            {riskBadge}
          </span>
        ) : undefined
      }
    />
  );
}

function ChatGptAccountCard({
  view,
  highlighted,
  current,
  currentLabel,
  dimmed,
  badges,
  note,
  actions,
  chips,
  riskBadge,
  onOpen,
}: AccountCardProps & { view: Extract<AccountView, { platform: "chatgpt" }> }) {
  const managed = view.managed;
  const usage = view.usage.kind === "chatgpt" ? view.usage.value : null;
  const problem = chatgptProblem(managed);
  const defaultNote = problem ? (
    <span className="acct-problem">{problem.label}</span>
  ) : managed.status !== "active" && managed.lastError ? (
    <span className="acct-problem">{managed.lastError}</span>
  ) : null;
  const plan = chatgptPlanLabel(view.membership);
  const planCls = planClass(view.membership);
  const org = chatgptOrgLabel(managed.organizationTitle);
  const remain = chatgptSubscriptionText(managed.billing);
  // 工作区名以前是头一行的一枚小标；它说的是「这个号属于谁」，和添加时间同一类，放进末行灰字。
  const orgBit = org !== "个人账户" ? <MetaBit k="工作区" v={org} title={`工作区：${org}`} /> : null;
  const footSpend = remain ? (
    <span className="qf-meta">
      <span>{remain}</span>
      {orgBit}
      <i className="qf-sep">·</i>
      <span className="qf-stamp">{timeAgo(managed.createdAt)}添加</span>
    </span>
  ) : (
    <span className="qf-meta">
      <span className="qf-stamp">{timeAgo(managed.createdAt)}添加</span>
      {orgBit}
    </span>
  );

  const needsLogin = !chatgptUsable(managed);
  const alertBanner = needsLogin ? (
    <div className="acct-alert danger">
      <svg viewBox="0 0 24 24" width="13" height="13" fill="none" stroke="currentColor" strokeWidth="2">
        <circle cx="12" cy="12" r="10" />
        <path d="M12 8v4M12 16h.01" />
      </svg>
      <span>{problem?.label || managed.lastError || "需要重新授权"}</span>
      <button
        type="button"
        className="act"
        onClick={(e) => {
          e.stopPropagation();
          onOpen?.();
        }}
      >
        去授权
      </button>
    </div>
  ) : null;

  return (
    <AccountLine
      tone={chatgptRailTone(managed)}
      dimmed={dimmed ?? managed.status === "dead"}
      highlighted={highlighted}
      current={current}
      currentLabel={currentLabel}
      onOpen={onOpen}
      openLabel={onOpen ? `查看 ${view.label} 的账号详情` : undefined}
      title={view.label}
      alert={alertBanner}
      // 头一行只留档位和页面给的那一枚（「已暂停」）：这一页本身就是 ChatGPT 页签，不再每张卡挂一枚标。
      badges={
        <>
          {plan && planCls ? <span className={planCls}>{plan}</span> : null}
          {badges}
        </>
      }
      note={note ?? (needsLogin ? null : defaultNote)}
      quota={<AccountUsage usage={view.usage} />}
      spend={footSpend}
      stamp={usage ? `${timeAgo(usage.checkedAt)}更新` : null}
      actions={actions}
      chips={
        chips || riskBadge ? (
          <span className="prov-card-chips">
            {chips}
            {riskBadge}
          </span>
        ) : undefined
      }
    />
  );
}

function AccountUsage({ usage }: { usage: AccountView["usage"] }) {
  switch (usage.kind) {
    case "cursor":
      return <QuotaStrip usage={usage.value} />;
    case "chatgpt":
      return <QuotaRows rows={chatgptWindowViews(usage.value)} />;
    case "summary":
      return <QuotaSummary label={usage.label} percentUsed={usage.percentUsed} />;
    case "unavailable":
      return <QuotaBlank>{usage.reason}</QuotaBlank>;
  }
}

function cursorTone(view: Extract<AccountView, { platform: "cursor" }>): RailTone {
  if (view.managed) {
    return railTone(
      view.managed,
      view.usage.kind === "cursor" ? view.usage.value : null,
    );
  }
  if (view.usage.kind !== "summary") return "none";
  const tone = usageTone(view.usage.percentUsed);
  if (tone !== "ok") return tone;
  return "ok";
}
