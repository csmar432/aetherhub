/**
 * Claude 账号详情抽屉。骨架（标题区、通道、页签、页脚）在 `DeviceDrawer`，这里给 Claude 自己的几样。
 *
 * 订阅号（OAuth / setup-token）分两页：
 * - 概览与用量：套餐窗口用了多少、几时重置。后端只给 5 小时、7 天里更紧的那一个窗口，和卡片同一份；
 * - 凭证与配置：账号、登录方式，refresh / access token（setup-token 是长期票，没有续期这回事）。
 *
 * Console API Key 号没有套餐用量，内容只有一页、不出页签：怎么计费、Key 尾号。它也没有可重走的
 * 授权（Key 坏了只能删了重加），不给刷新用量。
 */
import type { DeviceAccount, GrokQuota } from "../../ipc/types";
import { VendorLogo } from "../../relay/VendorLogo";
import { claudeTier, tierClass } from "../../ui/tier";
import { resetInShort, shortDateTime, untilText } from "../../ui/usage";
import { DrawerSection } from "./ChatGptProviderParts";
import {
  DeviceDrawer,
  deviceHealth,
  DrawerMeters,
  DrawerRow,
  TokenRows,
  UsageEmpty,
  usageStamp,
  type DeviceDrawerBase,
  type DeviceDrawerCtx,
} from "./DeviceDrawer";
import { deviceCanServe, deviceIsApiKey, pct100, stampText, windowLabel } from "./DeviceListParts";

export function ClaudeDrawer(base: DeviceDrawerBase) {
  const a = base.account;
  const isApiKey = deviceIsApiKey(a);
  const setup = !isApiKey && isSetupToken(a);
  const quota = a.usage ?? null;
  // 和卡片同一个名字、同一个档位说法。
  const title = a.label || a.email || `${base.prefix}…${a.accountRef.slice(-6)}`;
  const plan = isApiKey ? "API Key" : quota?.subscriptionTier || a.planType || a.tier || "Pro";
  const pct = !isApiKey && quota?.creditUsagePercent != null ? pct100(quota.creditUsagePercent) : null;
  // 后端存的尾号已经带着「••••」。
  const keyTail = a.keyHint?.startsWith("•") ? a.keyHint : `••••${a.keyHint || a.accountRef.slice(-6)}`;
  const auth = isApiKey ? "Console API Key" : setup ? "setup-token" : "Claude 账号授权";

  return (
    <DeviceDrawer
      {...base}
      platform="claude"
      platformLabel="Claude"
      title={title}
      logo={<VendorLogo vendor="anthropic" size={18} />}
      plan={plan}
      planClass={planClass(plan, isApiKey)}
      health={deviceHealth(a, pct, isApiKey ? "Key 用不了了" : undefined)}
      meta={isApiKey ? <span className="mono">{keyTail}</span> : undefined}
      checked={isApiKey ? null : usageStamp(quota?.checkedAt)}
      problem={isApiKey ? "这把 Key 用不了了" : undefined}
      canRefresh={!isApiKey}
      reauth={isApiKey ? null : { label: deviceCanServe(a) ? "重新授权" : "授权" }}
      overview={(ctx) =>
        isApiKey ? (
          <>
            <DrawerSection title="计费">
              <div className="kv">
                <DrawerRow label="方式" value="按 Tokens 扣 Console 余额" />
              </div>
              <p className="cgp-none">没有套餐窗口，这里也查不到它用了多少；余额和账单在 Anthropic Console 上看。</p>
            </DrawerSection>
            <DrawerSection title="凭证" aside={stampText(a.lastCheckedAt, "检查过") ?? undefined}>
              <div className="kv">
                <DrawerRow label="API Key" value={keyTail} mono />
                {ctx.usable && a.lastError ? <DrawerRow label="上次出错" value={a.lastError} tone="bad" /> : null}
              </div>
              <p className="cgp-none">Key 只存在本机，这里只看得到尾号。要换一把，删了重新添加。</p>
            </DrawerSection>
          </>
        ) : (
          <UsageSections quota={quota} percent={pct} ctx={ctx} />
        )
      }
      config={
        isApiKey
          ? null
          : (ctx) => (
              <>
                <DrawerSection title="身份">
                  <div className="kv">
                    <DrawerRow label="账号" value={ctx.shown} copy={title} mono />
                    {a.accountRef !== title && a.accountRef !== a.email ? (
                      <DrawerRow label="账号 ID" value={ctx.mask(a.accountRef)} copy={a.accountRef} mono />
                    ) : null}
                  </div>
                </DrawerSection>
                <DrawerSection title="凭证" aside={stampText(a.lastCheckedAt, "检查过") ?? undefined}>
                  <div className="kv">
                    <DrawerRow label="登录方式" value={auth} />
                    {setup ? (
                      // setup-token 本来就没有 refresh token：别照 OAuth 号的样子标红。
                      <DrawerRow label="access token" value="长期有效，不用续期" hint="claude setup-token 打出来的长期推理票" />
                    ) : (
                      <TokenRows account={a} />
                    )}
                    {ctx.usable && a.lastError ? <DrawerRow label="上次出错" value={a.lastError} tone="bad" /> : null}
                  </div>
                </DrawerSection>
              </>
            )
      }
      source={auth}
      // 删的只是 AetherHub 里这一份：Console 那边的 Key 不会被吊销，免得以为删了就安全了。
      deleteWarning={
        isApiKey
          ? "会把这把 API Key 从 AetherHub 删除，不可恢复；它在 Anthropic 那边仍然有效，要作废去 Console 里删。"
          : "会连同它的凭证一起从 AetherHub 删除，不可恢复。"
      }
    />
  );
}

/** 套餐窗口：一条用量条，下面是几时重置。 */
function UsageSections({ quota, percent, ctx }: { quota: GrokQuota | null; percent: number | null; ctx: DeviceDrawerCtx }) {
  if (!quota || percent == null) return <UsageEmpty ctx={ctx} />;
  const endMs = quota.periodEnd ? Date.parse(quota.periodEnd) : Number.NaN;
  const hasEnd = Number.isFinite(endMs);
  const span = windowLabel(quota.periodType);

  return (
    <>
      <DrawerSection title="用量">
        <DrawerMeters
          rows={[
            {
              key: "credit",
              label: span,
              detail: hasEnd ? resetInShort(endMs) : null,
              percent,
              hint: `${span}已用 ${percent}%`,
            },
          ]}
        />
        <p className="cgp-none">套餐按 5 小时和 7 天两个窗口限额，这里是更紧的那一个。</p>
      </DrawerSection>
      <DrawerSection title="账期">
        <div className="kv">
          <DrawerRow
            label="重置"
            value={hasEnd ? `${shortDateTime(endMs)} · ${untilText(endMs)}` : "—"}
            faint={!hasEnd}
          />
        </div>
      </DrawerSection>
    </>
  );
}

/**
 * setup-token 是 `claude setup-token` 打出来的长期推理票，没有 refresh token。后端带着 `authMode`
 * （oauth / setup_token / api_key），`DeviceAccount` 的类型里还没写这一位；没带时按「有票、没 refresh」认。
 */
function isSetupToken(a: DeviceAccount): boolean {
  const mode = (a as DeviceAccount & { authMode?: string }).authMode;
  return mode ? mode === "setup_token" : !a.hasRefresh && Boolean(a.hasToken);
}

/** 和卡片同一套档位配色，档位见 `ui/tier`。 */
function planClass(plan: string, isApiKey: boolean): string {
  return isApiKey ? "plan pill-key" : tierClass(claudeTier(plan));
}
