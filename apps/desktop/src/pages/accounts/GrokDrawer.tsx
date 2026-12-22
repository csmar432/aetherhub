/**
 * Grok Build 账号详情抽屉。骨架（标题区、通道、页签、页脚）在 `DeviceDrawer`，这里给 Grok 自己的几样。
 *
 * 订阅号分两页：
 * - 概览与用量：这一周期用了多少、几时重置；上游在响应头里给过的限流余量、让等到几点（有才写）；
 * - 凭证与配置：账号、refresh / access token，生图 / 生视频的资格 —— 能手动放行 / 关掉，也能改回自动探测。
 *
 * API Key 号没有套餐用量，内容只有一页、不出页签：怎么计费、生图 / 生视频、Key 尾号。它也没有可重走的
 * 授权（Key 坏了只能删了重加），不给刷新用量。
 */
import { useState } from "react";
import { grok } from "../../ipc/api";
import type { DeviceAccount, GrokQuota } from "../../ipc/types";
import { gatewayChanged } from "../../relay/gatewayBus";
import { VendorLogo } from "../../relay/VendorLogo";
import { Switch } from "../../ui/primitives";
import { grokTier, tierClass } from "../../ui/tier";
import { toast } from "../../ui/toast";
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

export function GrokDrawer({
  onMediaChanged,
  ...base
}: DeviceDrawerBase & {
  /** 改完生图 / 生视频资格之后：页面重读列表，开关跟着变。 */
  onMediaChanged: () => Promise<void>;
}) {
  const a = base.account;
  const isApiKey = deviceIsApiKey(a);
  const quota = a.usage ?? null;
  // 和卡片同一个名字、同一个档位说法。
  const title = a.label || a.email || `${base.prefix}…${a.accountRef.slice(-6)}`;
  const plan = isApiKey ? "API Key" : a.subscriptionTier || quota?.subscriptionTier || a.planType || "SuperGrok";
  const pct = !isApiKey && quota?.creditUsagePercent != null ? pct100(quota.creditUsagePercent) : null;
  const keyTail = `••••${a.keyHint || a.accountRef.slice(-6)}`;

  // 生图 / 生视频资格的手动覆盖：`null` 改回自动探测。页面不管这件事，成败在这里报。
  async function setMedia(value: boolean | null) {
    try {
      await grok.setMediaOverride(a.id, value);
    } catch (err) {
      toast.error("没能改生图 / 生视频资格", { detail: err });
      return;
    }
    // 已经改上了：重读失败也不能报成「没改成」，那只是开关晚一点跟上。
    await onMediaChanged().catch(() => undefined);
    // 网关照资格派媒体请求：通道那头「能不能出图」跟着变。
    gatewayChanged();
    toast.ok(value === null ? "生图 / 生视频改回自动探测" : value ? "已手动放行生图 / 生视频" : "已手动关掉生图 / 生视频");
  }

  return (
    <DeviceDrawer
      {...base}
      platform="grok"
      platformLabel="Grok Build"
      title={title}
      logo={<VendorLogo vendor="xai" size={18} />}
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
                <DrawerRow label="方式" value="按 Tokens 扣 xAI 余额" />
              </div>
              <p className="cgp-none">没有周期额度，这里也查不到它用了多少；余额和账单在 console.x.ai 上看。</p>
            </DrawerSection>
            <MediaSection account={a} apiKey />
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
                    <TokenRows account={a} />
                    {ctx.usable && a.lastError ? <DrawerRow label="上次出错" value={a.lastError} tone="bad" /> : null}
                  </div>
                </DrawerSection>
                <MediaSection account={a} onChange={setMedia} />
              </>
            )
      }
      source={isApiKey ? "API Key" : "xAI 账号登录"}
      // 删的只是 AetherHub 里这一份：xAI 那边的 Key 不会被吊销，免得以为删了就安全了。
      deleteWarning={
        isApiKey
          ? "会把这把 API Key 从 AetherHub 删除，不可恢复；xAI 那边的 Key 仍然有效，要作废去 console.x.ai。"
          : "会连同它的凭证一起从 AetherHub 删除，不可恢复。"
      }
    />
  );
}

/** 订阅号的周期额度：一条用量条，下面是账期和上游给过的限流信号。 */
function UsageSections({ quota, percent, ctx }: { quota: GrokQuota | null; percent: number | null; ctx: DeviceDrawerCtx }) {
  if (!quota || percent == null) return <UsageEmpty ctx={ctx} />;
  const endMs = quota.periodEnd ? Date.parse(quota.periodEnd) : Number.NaN;
  const hasEnd = Number.isFinite(endMs);
  const span = windowLabel(quota.periodType);
  const limits = rateLimitText(quota);
  // 上游让等到的那一刻还没到：这段时间网关不派它。过了就不提。
  const waitMs = quota.retryAfterMs != null && quota.retryAfterMs > Date.now() ? quota.retryAfterMs : null;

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
      </DrawerSection>
      <DrawerSection title="账期">
        <div className="kv">
          <DrawerRow
            label="重置"
            value={hasEnd ? `${shortDateTime(endMs)} · ${untilText(endMs)}` : "—"}
            faint={!hasEnd}
          />
          {limits ? <DrawerRow label="限流余量" value={limits} hint="上一次成功请求的响应头里给的，不是整个周期的额度" /> : null}
          {waitMs ? <DrawerRow label="冷却到" value={`${shortDateTime(waitMs)}，之前网关不派它`} tone="bad" /> : null}
        </div>
      </DrawerSection>
    </>
  );
}

/**
 * 生图 / 生视频：网关只把媒体请求派给有资格的号。资格先看手动覆盖，再看自动探测；
 * 还没探过时，第一次有媒体请求就拿它试一次。API Key 一律放行，按余额扣。
 *
 * 订阅号给一枚开关：开 = 手动放行，关 = 手动关掉；手动过的，「依据」那行多一枚「改回自动」。
 */
function MediaSection({
  account: a,
  apiKey = false,
  onChange,
}: {
  account: DeviceAccount;
  apiKey?: boolean;
  /** 手动放行 / 关掉，`null` 改回自动。不给就只读（API Key 一律放行，没有可改的）。 */
  onChange?: (value: boolean | null) => Promise<void>;
}) {
  const [busy, setBusy] = useState(false);
  const editable = Boolean(onChange) && !apiKey;
  const eligible = apiKey ? true : a.mediaEligible;
  const value = apiKey
    ? "能出图和视频，按余额扣"
    : eligible === true
      ? "能出图和视频"
      : eligible === false
        ? "只出文字"
        : "还没探过";
  // 生效的资格 = 手动覆盖，没有覆盖就是探测结果：有资格又没覆盖，那就是探出来的。
  const basis = apiKey
    ? "API Key 一律放行"
    : a.mediaOverride != null
      ? a.mediaOverride
        ? "手动放行"
        : "手动关掉"
      : a.mediaProbe != null || eligible != null
        ? "自动探测"
        : "—";
  async function set(next: boolean | null) {
    if (!onChange || busy) return;
    setBusy(true);
    try {
      await onChange(next);
    } finally {
      setBusy(false);
    }
  }

  return (
    <DrawerSection title="生图 / 生视频">
      <div className="kv">
        <DrawerRow
          label="资格"
          value={value}
          faint={eligible == null}
          hint={editable ? "手动开关盖过自动探测的结果" : undefined}
          control={
            editable ? (
              <Switch checked={eligible === true} disabled={busy} label="生图 / 生视频资格" onChange={(next) => void set(next)} />
            ) : undefined
          }
        />
        <DrawerRow
          label="依据"
          value={basis}
          faint={basis === "—"}
          control={
            editable && a.mediaOverride != null ? (
              <button type="button" className="btn btn-xs btn-quiet" disabled={busy} onClick={() => void set(null)}>
                改回自动
              </button>
            ) : undefined
          }
        />
      </div>
      {eligible == null ? <p className="cgp-none">第一次有生图、生视频请求时，网关会拿它试一次再记下结果。</p> : null}
    </DrawerSection>
  );
}

/** 「1,200 次请求 · 85,000 Tokens」。两样都没有就不写这一行。 */
function rateLimitText(q: GrokQuota): string | null {
  const parts: string[] = [];
  if (q.remainingRequests != null) parts.push(`${q.remainingRequests.toLocaleString("zh-CN")} 次请求`);
  if (q.remainingTokens != null) parts.push(`${q.remainingTokens.toLocaleString("zh-CN")} Tokens`);
  return parts.length ? parts.join(" · ") : null;
}

/** 和卡片同一套档位配色，档位见 `ui/tier`。 */
function planClass(plan: string, isApiKey: boolean): string {
  return isApiKey ? "plan pill-key" : tierClass(grokTier(plan));
}
