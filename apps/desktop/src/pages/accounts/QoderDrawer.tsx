/**
 * Qoder 账号详情抽屉。骨架（标题区、通道、页签、页脚）在 `DeviceDrawer`，这里给 Qoder 自己的几样：
 * - 标题区：档位后面一枚中性小标说是国际版还是国内版（两边各算一个号，和卡片同一枚）；
 * - 概览与用量：套餐内 / 加购 / 组织席位各一条，账期几时重置、是什么席位；
 * - 凭证与配置：账号、用户 ID，Personal Access Token 和它换来的短票。
 *
 * Qoder 没有授权登录：凭证就是一把 PAT，「授权」那枚键是「更新 PAT」，打开添加弹窗再贴一把（按账号合并）。
 */
import type { DeviceAccount, QoderUsage } from "../../ipc/types";
import { VendorLogo } from "../../relay/VendorLogo";
import { timeUntil } from "../../ui/format";
import { qoderTier, tierClass } from "../../ui/tier";
import { shortDateTime, untilText } from "../../ui/usage";
import { DrawerSection } from "./ChatGptProviderParts";
import {
  DeviceDrawer,
  deviceHealth,
  DrawerMeters,
  DrawerRow,
  ratioPercent,
  UsageEmpty,
  usageStamp,
  type DeviceDrawerBase,
  type DeviceDrawerCtx,
  type MeterRow,
} from "./DeviceDrawer";
import { pct100, stampText } from "./DeviceListParts";
import {
  bucketLabel,
  creditUnit,
  primaryBucket,
  qoderPlan,
  qoderRegion,
  qoderTitle,
  qty,
  usedPercent,
  userTypeLabel,
} from "./qoder";

export function QoderDrawer(base: DeviceDrawerBase) {
  const a = base.account;
  const usage = a.qoderUsage ?? null;
  // 和卡片同一个名字、同一个档位说法。
  const title = qoderTitle(a);
  const plan = usage ? qoderPlan(a) : "Qoder";
  const region = qoderRegion(a.backend);
  const pct = usedPercent(usage);
  const name = a.displayName?.trim();

  return (
    <DeviceDrawer
      {...base}
      platform="qoder"
      platformLabel="Qoder"
      title={title}
      logo={<VendorLogo vendor="qoder" size={18} />}
      plan={plan}
      planClass={planClass(plan, Boolean(usage))}
      tag={<span className="pill pill-quiet">{region}</span>}
      health={deviceHealth(a, pct, "需要更新 PAT")}
      checked={usageStamp(usage?.checkedAt)}
      problem={a.status === "active" && !a.hasToken ? "本机的 PAT 不在了" : undefined}
      reauth={{ label: "更新 PAT", icon: "key" }}
      overview={(ctx) => <UsageSections usage={usage} ctx={ctx} />}
      config={(ctx) => (
        <>
          <DrawerSection title="身份">
            <div className="kv">
              <DrawerRow label="账号" value={ctx.shown} copy={title} mono />
              {name && name !== title ? <DrawerRow label="名称" value={name} /> : null}
              {a.userId ? <DrawerRow label="用户 ID" value={a.userId} copy={a.userId} mono /> : null}
              {a.accountRef !== title && a.accountRef !== a.email ? (
                <DrawerRow label="账号 ID" value={ctx.mask(a.accountRef)} copy={a.accountRef} mono />
              ) : null}
            </div>
          </DrawerSection>
          <DrawerSection title="凭证" aside={stampText(a.lastCheckedAt, "检查过") ?? undefined}>
            <div className="kv">
              <DrawerRow label="登录方式" value="Personal Access Token" />
              <DrawerRow label="地区" value={region} />
              {a.hasToken ? (
                <DrawerRow
                  label="PAT"
                  value={a.keyHint || "在本机"}
                  mono={Boolean(a.keyHint)}
                  hint="只留了首尾几位，给人认是哪一把"
                />
              ) : (
                <DrawerRow label="PAT" value="不在了，更新 PAT 才能用" tone="bad" />
              )}
              <DrawerRow label="access token" value={accessText(a)} faint={!a.accessExpiresAt} />
              {ctx.usable && a.lastError ? <DrawerRow label="上次出错" value={a.lastError} tone="bad" /> : null}
            </div>
          </DrawerSection>
        </>
      )}
      source="Personal Access Token"
      // 删的只是 AetherHub 里这一份：Qoder 那边的 PAT 不会被吊销，免得以为删了就安全了。
      deleteWarning="会把这把 Personal Access Token 从 AetherHub 删除，不可恢复；它在 Qoder 那边仍然有效，要作废去 Qoder 的集成页。"
    />
  );
}

/** 每一档额度一条，下面是账期。组织席位不按个人计数时没有条，只说一句。 */
function UsageSections({ usage, ctx }: { usage: QoderUsage | null; ctx: DeviceDrawerCtx }) {
  if (!usage) return <UsageEmpty ctx={ctx} blocked="更新 PAT 之后才能查用量。" />;
  const rows = meterRows(usage);
  const main = primaryBucket(usage);
  const left =
    main?.remaining ?? (main?.used != null && main.total != null ? Math.max(0, main.total - main.used) : null);
  const reset = cycleEnd(usage.resetAt);
  const seat = userTypeLabel(usage.userType);

  return (
    <>
      <DrawerSection
        title="用量"
        // 只有一档时才写「还剩」：几档并列时各行自己写着已用 / 总量，合起来的数反而说不清是哪一档的。
        aside={rows.length === 1 && left != null ? `还剩 ${qty(left)} ${creditUnit(usage, main)}` : undefined}
      >
        {rows.length > 0 ? (
          <DrawerMeters rows={rows} />
        ) : (
          <p className="cgp-none">
            {usage.unlimited ? "这个席位走组织共享额度，由组织统一分配，这里不按个人计数。" : "Qoder 这次没给额度数字。"}
          </p>
        )}
      </DrawerSection>
      <DrawerSection title="账期">
        <div className="kv">
          <DrawerRow
            label="重置"
            value={reset != null ? `${shortDateTime(reset)} · ${untilText(reset)}` : "—"}
            faint={reset == null}
          />
          <DrawerRow label="席位" value={seat ?? "—"} faint={!seat} />
        </div>
      </DrawerSection>
    </>
  );
}

/** 套餐内排第一（卡上那条就是它），其余照上游给的顺序。没有数字的档不画空条。 */
function meterRows(usage: QoderUsage): MeterRow[] {
  const main = primaryBucket(usage);
  const ordered = main ? [main, ...usage.buckets.filter((b) => b !== main)] : usage.buckets;
  const rows: MeterRow[] = [];
  for (const b of ordered) {
    // 主档走 `usedPercent`：用尽时上游可能只给一个 exceeded，那一条要画满。
    const percent =
      b === main
        ? (usedPercent(usage) ?? ratioPercent(b.used, b.total))
        : b.percent != null && Number.isFinite(b.percent)
          ? pct100(b.percent)
          : ratioPercent(b.used, b.total);
    if (percent == null) continue;
    const label = bucketLabel(b);
    rows.push({
      key: b.id,
      label,
      detail: b.used != null && b.total != null ? `${qty(b.used)} / ${qty(b.total)} ${creditUnit(usage, b)}` : null,
      percent,
      hint: `${label}已用 ${percent}%`,
    });
  }
  // 一档都没有，只给了一个总的百分比。
  const overall = usedPercent(usage);
  if (rows.length === 0 && overall != null) rows.push({ key: "all", label: "套餐", percent: overall });
  return rows;
}

/** 上游偶尔给一个几年后的「重置日」（组织席位）：那不是额度周期，和卡上一样不当账期写。 */
function cycleEnd(iso: string | null | undefined, now = Date.now()): number | null {
  const ms = iso ? Date.parse(iso) : Number.NaN;
  if (!Number.isFinite(ms)) return null;
  return ms > now && ms - now < 90 * 86_400_000 ? ms : null;
}

/** PAT 换来的短票：到期前后都是网关自己拿 PAT 再换，界面只说还能撑多久。 */
function accessText(a: DeviceAccount): string {
  const ms = a.accessExpiresAt ? Date.parse(a.accessExpiresAt) : Number.NaN;
  if (!Number.isFinite(ms)) return "—";
  if (ms <= Date.now()) return a.hasToken ? "已过期，下次请求时用 PAT 再换" : "已过期";
  return a.hasToken ? `${timeUntil(ms)}到期，到时用 PAT 再换` : `${timeUntil(ms)}到期`;
}

/** 和卡片同一套档位配色，档位见 `ui/tier`。没拉过用量时徽章写「Qoder」，那不是一档：中性。 */
function planClass(plan: string, known: boolean): string {
  return known ? tierClass(qoderTier(plan)) : tierClass(null);
}
