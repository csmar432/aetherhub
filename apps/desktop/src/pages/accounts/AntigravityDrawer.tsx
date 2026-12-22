/**
 * Antigravity 账号详情抽屉。骨架（标题区、通道、页签、页脚）在 `DeviceDrawer`，这里给 Antigravity 自己的几样：
 * - 概览与用量：按模型族（Gemini / Claude & GPT / Gemini 4 Argon）各一节，每节 5 小时、7 天各一条，
 *   和卡片同一份数据（`antigravityQuotaRows`）；再列这个号此刻能用的模型；
 * - 凭证与配置：账号、GCP 项目，refresh / access token；
 * - 标题区多一枚「切到本机客户端」：把这个号写进本机 Antigravity 的登录。
 *
 * 切本机客户端要先确认：后端写完钥匙串会结束 Antigravity 的语言服务让它换号（找不到语言服务就重启
 * 整个客户端，没开着就把它打开），Antigravity 里进行中的对话和任务会断。
 */
import { antigravity } from "../../ipc/api";
import type { AntigravityUsage } from "../../ipc/types";
import { VendorLogo } from "../../relay/VendorLogo";
import { Icon } from "../../ui/primitives";
import { DrawerSection } from "./ChatGptProviderParts";
import { exportAccountsJson } from "./jsonExport";
import {
  ClientSwitchKey,
  DeviceDrawer,
  deviceHealth,
  DrawerMeters,
  DrawerRow,
  TokenRows,
  UsageEmpty,
  usageStamp,
  type DeviceDrawerBase,
  type DeviceDrawerCtx,
  type MeterRow,
} from "./DeviceDrawer";
import { deviceCanServe, stampText } from "./DeviceListParts";
import { antigravityQuotaRows, formatTierLabel, isFrontierModel, planClassName } from "./antigravity";

/** 切号前那一句后果。 */
const SWITCH_WARNING =
  "会结束本机 Antigravity 的语言服务让它换成这个号，找不到语言服务就重启整个客户端；Antigravity 里进行中的对话和任务会中断。";

/** 账号页传的是完整的 `DeviceDrawerBase`（`page.drawerProps`），外加本机客户端那两样。 */
type AntigravityDrawerProps = DeviceDrawerBase & {
  /** 本机 Antigravity 客户端此刻登着的就是这个号。 */
  clientActive?: boolean;
  /** 切完本机客户端之后：页面重读列表和「客户端登着哪个号」。 */
  onSwitchedClient?: () => Promise<void>;
};

export function AntigravityDrawer({
  clientActive = false,
  onSwitchedClient = async () => undefined,
  ...base
}: AntigravityDrawerProps) {
  const a = base.account;
  const usage = a.antigravityUsage ?? null;
  // 和卡片同一个名字、同一个档位说法。
  const title =
    a.label || a.email || (base.prefix && !a.accountRef.includes("@") ? `${base.prefix}…${a.accountRef.slice(-6)}` : a.accountRef);
  const rawPlan = usage?.tierName || a.tier || a.planType;
  const rows = antigravityQuotaRows(usage);
  const worst = rows.length ? Math.max(...rows.map((r) => r.percent)) : null;
  const project = usage?.projectId || a.projectId || null;

  return (
    <DeviceDrawer
      {...base}
      platform="antigravity"
      platformLabel="Antigravity"
      title={title}
      logo={<VendorLogo vendor="google" size={18} />}
      plan={rawPlan ? formatTierLabel(rawPlan) : null}
      planClass={planClassName(rawPlan)}
      health={deviceHealth(a, worst)}
      checked={usageStamp(usage?.checkedAt)}
      reauth={{ label: deviceCanServe(a) ? "重新授权" : "授权" }}
      actions={(ctx) => (
        <>
          {ctx.usable || clientActive ? (
            <ClientSwitchKey
              client="Antigravity"
              active={clientActive}
              shown={ctx.shown}
              confirmMessage={SWITCH_WARNING}
              onSwitch={async () => {
                const out = await antigravity.switchToClient(a.id);
                // 后端那句完成提示写的是「反重力…！」，界面上照我们的说法讲。
                return out?.hotSwitched ? "语言服务正在重载，几秒后就是这个号。" : "已打开 Antigravity，用这个号登录。";
              }}
              onSwitched={onSwitchedClient}
            />
          ) : null}
          <button
            type="button"
            className="btn btn-sm btn-soft"
            title="导出该 Antigravity 账号的明文 JSON 凭证"
            onClick={() =>
              void exportAccountsJson({
                platform: "antigravity",
                ids: [a.id],
                format: "cliproxy",
                filenamePrefix: `antigravity-${title}`,
              })
            }
          >
            <Icon name="export" size={13} />
            导出 JSON
          </button>
        </>
      )}
      overview={(ctx) => (
        <>
          <UsageSections usage={usage} ctx={ctx} />
          <ModelsSection usage={usage} />
        </>
      )}
      config={(ctx) => (
        <>
          <DrawerSection title="身份">
            <div className="kv">
              <DrawerRow label="账号" value={ctx.shown} copy={title} mono />
              {a.accountRef !== title && a.accountRef !== a.email ? (
                <DrawerRow label="账号 ID" value={ctx.mask(a.accountRef)} copy={a.accountRef} mono />
              ) : null}
              <DrawerRow label="GCP 项目" value={project ?? "—"} copy={project} mono={Boolean(project)} faint={!project} />
            </div>
          </DrawerSection>
          <DrawerSection title="凭证" aside={stampText(a.lastCheckedAt, "检查过") ?? undefined}>
            <div className="kv">
              <TokenRows account={a} />
              {ctx.usable && a.lastError ? <DrawerRow label="上次出错" value={a.lastError} tone="bad" /> : null}
            </div>
          </DrawerSection>
        </>
      )}
      source="Google 登录"
      // 删的只是 AetherHub 里这一份；本机客户端正登着它时补一句，免得以为 Antigravity 也会被登出。
      deleteWarning={
        clientActive
          ? "会连同它的凭证一起从 AetherHub 删除，不可恢复；本机 Antigravity 的登录不受影响。"
          : "会连同它的凭证一起从 AetherHub 删除，不可恢复。"
      }
    />
  );
}

/** 每个模型族一节，组内短窗口在前（先答「眼下还能不能用」）。没查到的窗口不补。 */
function UsageSections({ usage, ctx }: { usage: AntigravityUsage | null; ctx: DeviceDrawerCtx }) {
  const groups: Array<{ name: string; tag?: string; rows: MeterRow[] }> = [];
  for (const r of antigravityQuotaRows(usage)) {
    const row: MeterRow = { key: r.key, label: r.label, detail: r.resetText, percent: r.percent, hint: r.hint };
    const last = groups.at(-1);
    if (last && last.name === r.group) {
      last.rows.push(row);
      if (r.groupTag && !last.tag) last.tag = r.groupTag;
    } else {
      groups.push({ name: r.group, tag: r.groupTag, rows: [row] });
    }
  }
  if (groups.length === 0) return <UsageEmpty ctx={ctx} />;
  return (
    <>
      {groups.map((g, i) => (
        <DrawerSection
          key={`${g.name}-${i}`}
          title={
            <span>
              {g.tag ? <span className="qc-argon-star" style={{ marginRight: 4 }}>✦</span> : null}
              {g.name}
            </span>
          }
          aside={g.tag ? <span className="dd-frontier-badge">{g.tag} 等前沿模型</span> : undefined}
        >
          <DrawerMeters rows={g.rows} />
        </DrawerSection>
      ))}
    </>
  );
}

/** 上游这次给了额度的模型：就是这个号此刻能用的那些。只列出来，网关里怎么写见模型页。 */
function ModelsSection({ usage }: { usage: AntigravityUsage | null }) {
  const seen = new Set<string>();
  const models: Array<{ id: string; name: string; frontier: boolean }> = [];
  for (const b of usage?.modelBuckets ?? []) {
    const id = b.modelId.trim();
    if (!id || seen.has(id)) continue;
    seen.add(id);
    models.push({ id, name: b.displayName?.trim() || id, frontier: isFrontierModel(id) });
  }
  if (models.length === 0) return null;
  return (
    <DrawerSection title={`模型 · ${models.length}`}>
      <div className="dd-models">
        {models.map((m) => (
          <span
            key={m.id}
            className={`dd-model mono${m.frontier ? " is-frontier" : ""}`}
            title={m.name !== m.id ? (m.frontier ? `${m.name}（前沿旗舰）` : m.name) : (m.frontier ? "前沿旗舰模型" : undefined)}
          >
            {m.frontier ? <span className="qc-argon-star" style={{ marginRight: 3 }}>✦</span> : null}
            {m.id}
          </span>
        ))}
      </div>
    </DrawerSection>
  );
}
