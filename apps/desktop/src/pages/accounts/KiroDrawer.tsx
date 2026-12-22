/**
 * Kiro 账号详情抽屉。骨架（标题区、通道、页签、页脚）在 `DeviceDrawer`，这里给 Kiro 自己的几样：
 * - 概览与用量：套餐点数（有试用 / 奖励时分开列），账期几时重置，超额扣费开没开；
 * - 凭证与配置：登录方式、用户 ID、refresh / access token；
 * - 标题区多一枚「切到本机客户端」：把这个号写进本机 Kiro IDE 的登录。
 *
 * 切本机客户端不先确认：后端只改写 `~/.aws/sso/cache/kiro-auth-token.json`，不退出也不重启 Kiro。
 * Kiro 开着时要重载窗口才换过来，这一句放在完成提示里。
 */
import type { DeviceAccount, KiroUsage } from "../../ipc/types";
import { kiro } from "../../ipc/api";
import { VendorLogo } from "../../relay/VendorLogo";
import { timeUntil } from "../../ui/format";
import { kiroTier, tierClass } from "../../ui/tier";
import { shortDateTime, untilText } from "../../ui/usage";
import { DrawerSection } from "./ChatGptProviderParts";
import {
  ClientSwitchKey,
  DeviceDrawer,
  deviceHealth,
  DrawerMeters,
  DrawerRow,
  qtyText,
  ratioPercent,
  TokenRows,
  UsageEmpty,
  usageStamp,
  type DeviceDrawerBase,
  type DeviceDrawerCtx,
  type MeterRow,
} from "./DeviceDrawer";
import { deviceCanServe, pct100, stampText } from "./DeviceListParts";

export function KiroDrawer({
  clientActive,
  onSwitchedClient,
  ...base
}: DeviceDrawerBase & {
  /** 本机 Kiro IDE 此刻登着的就是这个号。 */
  clientActive: boolean;
  /** 切完本机客户端之后：页面重读「IDE 登着哪个号」。 */
  onSwitchedClient: () => Promise<void>;
}) {
  const a = base.account;
  const usage = a.kiroUsage ?? null;
  const title = labelOf(a, base.prefix);
  const plan = usage?.subscriptionTitle || a.planType || "Free";
  const pct = usage ? pct100(usage.percent) : null;
  const auth = authLabel(a.authMethod);

  return (
    <DeviceDrawer
      {...base}
      platform="kiro"
      platformLabel="Kiro"
      title={title}
      logo={<VendorLogo vendor="kiro" size={18} />}
      plan={plan}
      planClass={planClass(plan)}
      // 开了超额扣费，点数到顶也照样能用，不算「额度用尽」。
      health={deviceHealth(a, usage?.overageEnabled ? null : pct)}
      checked={usageStamp(usage?.checkedAt)}
      reauth={{ label: deviceCanServe(a) ? "重新授权" : "授权" }}
      actions={(ctx) =>
        ctx.usable || clientActive ? (
          <ClientSwitchKey
            client="Kiro"
            active={clientActive}
            shown={ctx.shown}
            onSwitch={async () => {
              const out = await kiro.switchToClient(a.id);
              // Kiro 开着时不会自己重读登录文件。
              return out?.kiroRunning ? "Kiro 正开着：重载窗口或重启 Kiro 后生效。" : null;
            }}
            onSwitched={onSwitchedClient}
          />
        ) : null
      }
      overview={(ctx) => <UsageSections usage={usage} ctx={ctx} />}
      config={(ctx) => (
        <>
          <DrawerSection title="身份">
            <div className="kv">
              <DrawerRow label="账号" value={ctx.shown} copy={title} mono />
              {usage?.userId ? <DrawerRow label="用户 ID" value={usage.userId} copy={usage.userId} mono /> : null}
              {a.accountRef !== title && a.accountRef !== a.email ? (
                <DrawerRow label="账号 ID" value={ctx.mask(a.accountRef)} copy={a.accountRef} mono />
              ) : null}
            </div>
          </DrawerSection>
          <DrawerSection title="凭证" aside={stampText(a.lastCheckedAt, "检查过") ?? undefined}>
            <div className="kv">
              <DrawerRow label="登录方式" value={auth ?? "—"} faint={!auth} />
              <TokenRows account={a} />
              {ctx.usable && a.lastError ? <DrawerRow label="上次出错" value={a.lastError} tone="bad" /> : null}
            </div>
          </DrawerSection>
        </>
      )}
      source={auth}
      // 删的只是 AetherHub 里这一份；本机 IDE 正登着它时补一句，免得以为 Kiro 也会被登出。
      deleteWarning={
        clientActive
          ? "会连同它的凭证一起从 AetherHub 删除，不可恢复；本机 Kiro 的登录不受影响。"
          : "会连同它的凭证一起从 AetherHub 删除，不可恢复。"
      }
    />
  );
}

/** 点数：合计一行；有试用 / 奖励时再把套餐、试用、奖励分开列（合计 = 三者相加）。 */
function UsageSections({ usage, ctx }: { usage: KiroUsage | null; ctx: DeviceDrawerCtx }) {
  if (!usage) return <UsageEmpty ctx={ctx} />;
  const split = usage.trialLimit != null || usage.bonusLimit != null;
  const left = Math.max(0, usage.limit - usage.used);
  const rows: MeterRow[] = [
    {
      key: "all",
      label: split ? "合计" : "套餐",
      detail: `${qtyText(usage.used)} / ${qtyText(usage.limit)} 点`,
      percent: pct100(usage.percent),
    },
  ];
  if (split) {
    rows.push({
      key: "base",
      label: "套餐",
      detail: `${qtyText(usage.baseUsed)} / ${qtyText(usage.baseLimit)} 点`,
      percent: ratioPercent(usage.baseUsed, usage.baseLimit),
    });
    if (usage.trialLimit != null) {
      const ends = usage.trialExpiresAt ? Date.parse(usage.trialExpiresAt) : Number.NaN;
      const tail = Number.isFinite(ends) ? (ends > Date.now() ? ` · ${timeUntil(ends)}到期` : " · 已到期") : "";
      rows.push({
        key: "trial",
        label: "试用",
        detail: `${qtyText(usage.trialUsed ?? 0)} / ${qtyText(usage.trialLimit)} 点${tail}`,
        percent: ratioPercent(usage.trialUsed ?? 0, usage.trialLimit),
      });
    }
    if (usage.bonusLimit != null) {
      rows.push({
        key: "bonus",
        label: "奖励",
        detail: `${qtyText(usage.bonusUsed ?? 0)} / ${qtyText(usage.bonusLimit)} 点`,
        percent: ratioPercent(usage.bonusUsed ?? 0, usage.bonusLimit),
      });
    }
  }
  const resetMs = usage.resetAt ? Date.parse(usage.resetAt) : Number.NaN;

  return (
    <>
      <DrawerSection title="用量" aside={`还剩 ${qtyText(left)} 点`}>
        <DrawerMeters rows={rows} />
      </DrawerSection>
      <DrawerSection title="账期">
        <div className="kv">
          <DrawerRow
            label="重置"
            value={Number.isFinite(resetMs) ? `${shortDateTime(resetMs)} · ${untilText(resetMs)}` : "—"}
            faint={!Number.isFinite(resetMs)}
          />
          <DrawerRow
            label="超额扣费"
            value={usage.overageEnabled == null ? "—" : usage.overageEnabled ? "已开启：点数用完按量计费" : "未开启：点数用完就停"}
            faint={usage.overageEnabled == null}
          />
        </div>
      </DrawerSection>
    </>
  );
}

/** 和卡片同一个名字：后端给了 `label` 就用它（同时是网关接力队里的键）。 */
function labelOf(a: Pick<DeviceAccount, "email" | "accountRef" | "label">, prefix: string): string {
  const given = a.label?.trim();
  if (given) return given;
  const email = a.email?.trim();
  return email ? email : `${prefix}…${a.accountRef.slice(-6)}`;
}

/** 和卡片同一套档位配色，档位见 `ui/tier`。 */
function planClass(plan: string): string {
  return tierClass(kiroTier(plan));
}

function authLabel(method: string | null | undefined): string | null {
  if (!method) return null;
  const m = method.toLowerCase();
  if (m.includes("google")) return "Google 登录";
  if (m.includes("github")) return "GitHub 登录";
  if (m.includes("builder")) return "AWS Builder ID";
  if (m.includes("social")) return "社交账号登录";
  if (m.includes("external") || m.includes("entra") || m.includes("azure") || m.includes("microsoft")) {
    return "企业 SSO 登录";
  }
  if (m.includes("idc") || m.includes("sso")) return "IAM Identity Center";
  return method;
}
