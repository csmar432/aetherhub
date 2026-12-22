/**
 * 一个平台账号在列表里长什么样 —— **所有账号入口共用同一副骨架**。
 *
 * 账号库、切号池、网关池、概览列的都是平台身份。平台 adapter 决定下面的用量长什么样；
 * 这一层只负责身份、徽章、状态、用量区和动作在每张卡上落到同一坐标。
 *
 * 卡片是**窄卡四段**，摆在一个多列自适应的网格里（`.accts`）：
 *
 *   ● arvid.pfeffer@outlook.com                   [Pro]
 *   Bot     ───────────                             0%
 *   Auto    ██████████──                           57%
 *   API     ████████████                          100%
 *   ─────────────────────────────────────────────────
 *   Bot 6 天后重置 · 月账期 3 天后重置        24 分钟前
 *   按需 $27.30 / $500                       [⟳] [切换]
 *
 * 为什么是这个形状 —— 上一版是**整宽等宽四列**，论证是「四个百分比在所有卡片上落在
 * 同一横坐标，眼睛竖着扫就能比」。那个论证本身没错，错在没人给内容区设上限：`.main`
 * 只有 padding，1440px 窗口下每列宽到 264px，于是每根 2px 的条子成了 264×2 的发丝线，
 * 四十个号就是 160 根完美对齐的横线 —— 那不是「像格子」，那就是格子。
 *
 * 所以改成：**卡片定宽（320-420px）、能排几列排几列**，每个桶收成「标签 · 短条 · 数值」
 * 同一行。条子降到 ~180px，一屏能看的号反而多了两三倍。注意 §14.18 否掉的是「四**列**
 * 挤进半幅」——列窄了、底下那行重置时刻放不下、于是对不齐；内联行**没有「底下那一行」**，
 * 三段都在同一行里，那个失败模式在这里不成立。
 *
 * 总额度不在卡上（见 `cardBuckets`）：它是结论，而结论由左上那颗点在说。
 */
import type { KeyboardEvent, MouseEvent, ReactNode } from "react";
import type { AccountUsage } from "../ipc/types";
import {
  cardBuckets,
  meterColor,
  meterWidth,
  onDemandParts,
  pctText,
  resetInShort,
  shortDateTime,
  usageTone,
} from "./usage";

export type RailTone = "ok" | "warn" | "bad" | "none";

export function AccountLine({
  tone = "none",
  title,
  badges,
  note,
  actions,
  quota,
  resets,
  spend,
  stamp,
  dimmed,
  highlighted,
  current,
  /** 右上角那枚「正在用」胶囊。Cursor 是「当前登录」，网关号是「当前主用」。 */
  currentLabel = "当前登录",
  compact,
  alert,
  channelPill,
  recentActivity,
  chips,
  onOpen,
  openLabel,
}: {
  /** 决定标题前那颗圆点的颜色。它替总额度那一条说话。 */
  tone?: RailTone;
  /** 平台身份（Cursor 此刻是邮箱；别的平台可以是用户名）。窄卡上会截断，全称给 `title`。 */
  title: ReactNode;
  badges?: ReactNode;
  note?: ReactNode;
  actions?: ReactNode;
  quota?: ReactNode;
  resets?: ReactNode;
  spend?: ReactNode;
  stamp?: ReactNode;
  dimmed?: boolean;
  highlighted?: boolean;
  current?: boolean;
  currentLabel?: string;
  compact?: boolean;
  alert?: ReactNode;
  /** AetherHub 2.0 所属通道胶囊 */
  channelPill?: ReactNode;
  /** AetherHub 2.0 实时调用印记 */
  recentActivity?: ReactNode;
  /**
   * 末行左边：这个号会被谁用到（`ChannelChips` 的通道小标 / 虚线「+ 放进通道」，Cursor 是
   * `PoolChips`）。给了它，动作键就挪到这一行的右边，和「它在哪、能对它做什么」排在一起；
   * 上一行只剩按需计费和取数时刻。
   */
  chips?: ReactNode;
  onOpen?: () => void;
  openLabel?: string;
}) {
  const classes = ["acct", `tone-${tone}`];
  if (dimmed) classes.push("is-dead");
  if (highlighted) classes.push("is-open");
  if (current) classes.push("is-in-use");
  if (onOpen) classes.push("is-clickable");
  if (compact) classes.push("is-compact");

  // 「详情」不再是一枚文字键或箭头：整张卡就是那个按钮，靠指针和 hover 的一层提亮说话。
  const open = onOpen
    ? {
        role: "button",
        tabIndex: 0,
        "aria-label": openLabel,
        onClick: onOpen,
        onKeyDown: (e: KeyboardEvent<HTMLElement>) => {
          if (e.target !== e.currentTarget) return;
          if (e.key === "Enter" || e.key === " ") {
            e.preventDefault();
            onOpen();
          }
        },
      }
    : {};

  const hasFoot = Boolean(note || resets || spend || stamp || actions || chips);
  // 卡片整体可点，所以末行里的键要把点击拦下来，否则按「刷新」会顺带把抽屉也打开。
  const actionKeys = actions ? (
    <span className="acct-actions" onClick={(e: MouseEvent) => e.stopPropagation()} role="presentation">
      {actions}
    </span>
  ) : null;
  // 有通道小标时动作挪到最后一行；那样上一行可能只剩空格子，空着就不画（否则平白多一道行距）。
  const stampRow = Boolean(spend || stamp || (actions && !chips));

  return (
    <article className={classes.join(" ")} aria-current={current ? "true" : undefined} {...open}>
      <div className="acct-head">
        <span className="acct-dot" />
        <span className="acct-identity truncate" title={typeof title === "string" ? title : undefined}>
          {title}
        </span>
        {current ? (
          <span className="pill pill-current" title={currentLabel}>
            {currentLabel}
          </span>
        ) : null}
        {badges}
      </div>

      {channelPill || recentActivity ? (
        <div className="acct-channel-meta-row" onClick={(e) => e.stopPropagation()}>
          {channelPill ? <div className="acct-channel-pill-box">{channelPill}</div> : null}
          {recentActivity ? <div className="acct-recent-activity">{recentActivity}</div> : null}
        </div>
      ) : null}

      {alert ? <div className="acct-alert-slot">{alert}</div> : null}
      {quota ? <div className="acct-quota">{quota}</div> : null}
      {hasFoot ? (
        // 上一行整宽给倒计时；下一行左边按需计费、右边「取数时刻 + 动作」。
        // 时刻紧挨着刷新键放，是因为它俩说的是同一件事：这些数字有多新、按一下就能更新。
        <div className="acct-foot">
          {note || resets ? (
            <span className="qf-full truncate">
              {note ? (
                <>
                  {note}
                  {resets ? <i className="qf-sep">·</i> : null}
                </>
              ) : null}
              {resets}
            </span>
          ) : null}
          {/* 这两格永远成对出现，缺内容也留着 —— 少一个，网格自动落位就会把右边那格
              顶到左列去，动作键于是跑到卡片中间。 */}
          {stampRow ? (
            <>
              <span className="qf-l truncate">{spend}</span>
              <span className="qf-r">
                {stamp ? <span className="qf-stamp">{stamp}</span> : null}
                {chips ? null : actionKeys}
              </span>
            </>
          ) : null}
          {chips ? (
            <>
              <span className="qf-chips" onClick={(e: MouseEvent) => e.stopPropagation()} role="presentation">
                {chips}
              </span>
              <span className="qf-r">{actionKeys}</span>
            </>
          ) : null}
        </div>
      ) : null}
    </article>
  );
}

/* ── 仪表区 ───────────────────────────────────────────────────────────────── */

/**
 * 三个桶各占一行：**标签 · 条 · 数值**。
 *
 * Auto / API 是分开计量的，任一打满那类模型就停了，所以两个都得摆。数字过了阈值才染色
 * （和条子同一套阈值）—— 三个数字全染色会糊成一片；一点没用的那个反而要压暗，
 * 它不需要注意力。总额度不在这儿，见 `cardBuckets`。
 */
export function QuotaStrip({ usage }: { usage: AccountUsage }) {
  return (
    <div className="qs">
      {cardBuckets(usage).map((b) => (
        <QuotaCell key={b.key} bucket={b} hideReset />
      ))}
    </div>
  );
}

/** 任意平台的「标签 · 条 · 数值」行。支持 cols 对称双列与 group 自动分组。 */
export function QuotaRows({
  rows,
  cols,
}: {
  rows: Array<{
    key: string;
    label: string;
    hint: string;
    percent: number | null;
    note?: string;
    resetText?: string | null;
    resetAt?: number | null;
    group?: string;
    groupTag?: string;
  }>;
  cols?: boolean;
}) {
  const hasGroups = rows.some((r) => r.group);
  if (!hasGroups) {
    return (
      <div className={cols ? "qc-cols" : "qs"}>
        {rows.map((b) => (
          <QuotaCell key={b.key} bucket={b} />
        ))}
      </div>
    );
  }

  // 按连续 group 聚合分组
  const grouped: Array<{ groupName: string; groupTag?: string; items: typeof rows }> = [];
  for (const r of rows) {
    const gName = r.group ?? "";
    const last = grouped[grouped.length - 1];
    if (last && last.groupName === gName) {
      last.items.push(r);
      if (r.groupTag && !last.groupTag) last.groupTag = r.groupTag;
    } else {
      grouped.push({ groupName: gName, groupTag: r.groupTag, items: [r] });
    }
  }

  return (
    <div className="qs qs-grouped">
      {grouped.map((g, gIdx) => (
        <div key={g.groupName || gIdx} className="qc-group">
          {g.groupName ? (
            <div className="qc-group-head">
              <span className={`qc-group-title${g.groupName.includes("Argon") || g.groupTag ? " is-argon" : ""}`}>
                {g.groupName.includes("Argon") || g.groupTag ? <span className="qc-argon-star">✦</span> : null}
                {g.groupName}
              </span>
              {g.groupTag ? (
                <span className="qc-group-tag" title={`${g.groupName} 配额包含 ${g.groupTag} 等前沿模型`}>
                  {g.groupTag}
                </span>
              ) : null}
            </div>
          ) : null}
          <div className="qc-group-items">
            {g.items.map((b) => (
              <QuotaCell key={b.key} bucket={b} />
            ))}
          </div>
        </div>
      ))}
    </div>
  );
}

/** 只有一个总百分比时的降级形态；不能伪造 Cursor 的分桶数据。 */
export function QuotaSummary({
  label,
  percentUsed,
}: {
  label: string;
  percentUsed: number;
}) {
  return (
    <div className="qs">
      <QuotaCell
        bucket={{
          label,
          percent: percentUsed,
          hint: `${label}已用 ${pctText(percentUsed)}`,
        }}
      />
    </div>
  );
}

function QuotaCell({
  bucket,
  hideReset,
}: {
  bucket: {
    label: string;
    hint: string;
    percent: number | null;
    note?: string;
    resetText?: string | null;
    resetAt?: number | null;
  };
  hideReset?: boolean;
}) {
  const p = bucket.percent;
  const known = p != null && Number.isFinite(p);
  // 数字和条同一套档（`usageTone`）：常态不染色，80% 起琥珀，用尽才红。一点没用的压暗。
  const tone = !known || p! <= 0 ? " is-idle" : ` is-${usageTone(p!)}`;
  const reset = hideReset
    ? null
    : (bucket.resetText ?? (bucket.resetAt && Number.isFinite(bucket.resetAt) ? resetInShort(bucket.resetAt) : null));

  // 提取 5h / 7d / Weekly 等窗口标签，剥离为精致小胶囊
  const isPureWin = /^(5h|7d|Weekly|5\s*小时|7\s*天)$/i.test(bucket.label.trim());
  const winMatch = !isPureWin && bucket.label.match(/^(.*?)(?:\s+|·)(5h|7d|Weekly|5\s*小时|7\s*天)$/i);
  const labelNode = isPureWin ? (
    <span className="qc-win" style={{ marginLeft: 0 }}>{bucket.label.trim()}</span>
  ) : winMatch ? (
    <>
      <span>{winMatch[1]}</span>
      <span className="qc-win">{winMatch[2]}</span>
    </>
  ) : (
    <span>{bucket.label}</span>
  );

  return (
    <div className={`qc${tone}`} title={bucket.hint}>
      <div className="qc-head">
        <span className="qc-k">{labelNode}</span>
        {reset ? <span className="qc-sub">{reset}</span> : null}
        <span className={bucket.note ? `qc-v is-note${tone}` : `qc-v${tone}`}>
          {bucket.note ?? (known ? `${Math.round(p!)}%` : "—")}
        </span>
      </div>
      <span className="qc-track">
        <i
          style={{
            width: `${meterWidth(p)}%`,
            background: known ? meterColor(p!) : "transparent",
          }}
        />
      </span>
    </div>
  );
}

/* ── 末行 ─────────────────────────────────────────────────────────────────── */

/**
 * 两个重置的倒计时：`月额 17 天后重置 · Bot 明天 16:00 重置`。
 *
 * 四个桶分属两套周期（Bot 按周、其余共用月账期），所以两个都要给。
 * **卡片上只给倒计时**，绝对时刻悬停可见或退进抽屉 —— 倒计时回答「还能等多久」，那是扫列表时的问题；
 * 「几点回来看」要的是精确值，点开卡片看详情。
 */
export function AccountResets({
  usage,
  weeklyLabel = "Bot",
}: {
  usage: AccountUsage;
  /** 前面那句状态已经点过 Bot 的名了（「Bot 已耗尽」），这里就别再写一遍。 */
  weeklyLabel?: string | null;
}) {
  const items: Array<{ label?: string | null; at?: number | null }> = [];
  if (usage.cycleEnd && Number.isFinite(usage.cycleEnd)) {
    items.push({ label: "订阅", at: usage.cycleEnd });
  }
  if (usage.bot?.resetAt && Number.isFinite(usage.bot.resetAt)) {
    items.push({ label: weeklyLabel, at: usage.bot.resetAt });
  }
  return <FootResets items={items} />;
}

/** 末行倒计时。各平台自己点名窗口，这里只负责「标签 + 多久后重置」和中间的点。 */
export function FootResets({
  items,
}: {
  items: Array<{ label?: string | null; at?: number | null }>;
}) {
  const shown = items.filter((i): i is { label?: string | null; at: number } => i.at != null && Number.isFinite(i.at));
  if (shown.length === 0) return null;
  return (
    <>
      {shown.map((i, idx) => (
        <span key={`${i.label ?? ""}-${i.at}`}>
          {idx > 0 ? <i className="qf-sep">·</i> : null}
          <ResetItem k={i.label} at={i.at} />
        </span>
      ))}
    </>
  );
}

function ResetItem({ k, at }: { k?: string | null; at: number }) {
  return (
    <span className="qf-i" title={`重置于 ${shortDateTime(at)}`}>
      {k ? <span className="qf-k">{k}</span> : null}
      <span className="qf-in">{resetInShort(at)}</span>
    </span>
  );
}

/**
 * 按需计费那一句：`按需 $21.15 · 不封顶`。
 *
 * 和上一行同一副骨架 —— 标签弱、值强、中间一个点。整句一个灰度的话，两行小字就成了
 * 一段没有重音的话，眼睛不知道该落在哪。
 */
export function AccountSpend({ usage }: { usage: AccountUsage }) {
  const { k, v, sub } = onDemandParts(usage);
  return (
    <span className="qf-i">
      <span className="qf-k">{k}</span>
      {v ? <span className="qf-in">{v}</span> : null}
      {sub ? (
        <>
          <i className="qf-sep">·</i>
          <span className="qf-k">{sub}</span>
        </>
      ) : null}
    </span>
  );
}

/** 额度那一段里的一句话，比如「还没查过用量」。 */
export function QuotaBlank({ children }: { children: ReactNode }) {
  return <span className="acct-blank">{children}</span>;
}
