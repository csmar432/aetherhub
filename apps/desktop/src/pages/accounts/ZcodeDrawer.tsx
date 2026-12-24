/**
 * ZCode 账号详情抽屉。骨架（标题区、通道、页脚）在 `DeviceDrawer`，这里给 ZCode 自己的几样。
 *
 * ZCode 查不到用量，只验凭证还在不在：标题区写「几时检查过」而不是「用量几时更新」，内容只有一页、
 * 不出页签 —— 套餐（走哪个上游）和凭证（什么形式、Key 前几位）。
 *
 * 也没有授权登录：凭证是官方客户端登录后留在本机的，「授权」那枚键是「重新导入」，打开添加弹窗
 * 再读一次客户端的凭证文件（或贴一把 Key），按账号合并。
 */
import { VendorLogo } from "../../relay/VendorLogo";
import { DrawerSection } from "./ChatGptProviderParts";
import { DeviceDrawer, deviceHealth, DrawerRow, type DeviceDrawerBase } from "./DeviceDrawer";
import { stampText } from "./DeviceListParts";

export function ZcodeDrawer(
  base: DeviceDrawerBase & {
    balanceText?: string | null;
    balanceSummary?: string | null;
  },
) {
  const a = base.account;
  // 和卡片同一个名字、同一个档位说法。
  const title = a.label || a.email || `${base.prefix}…${a.accountRef.slice(-6)}`;
  const isStartPlan = a.plan === "start-plan" || (!a.hasApiKey && a.hasJwt);
  const team = a.family?.includes("team") ?? false;
  const plan = isStartPlan ? "体验套餐" : team ? "团队版" : a.family?.includes("individual") ? "个人版" : "编码套餐";
  const planClass = isStartPlan ? "plan plan-free" : team ? "plan plan-team" : "plan plan-pro";
  const upstream = a.provider === "bigmodel" ? "智谱开放平台" : "Z.ai";
  const form = a.hasApiKey ? "永久 API Key" : "客户端令牌";
  // ZCode 的 keyHint 是 key 的**前**几位，后端已经在后面补了省略号。
  const keyText = a.keyHint ? (a.keyHint.endsWith("…") ? a.keyHint : `${a.keyHint}…`) : null;
  // 名字常是「邮箱 · 档位」拼的（同一个邮箱下有好几条号）：那时账号那一行单写邮箱，复制的也是它。
  // 名字就是邮箱时不写这一行，标题区已经有了。
  const email = a.email?.trim() || null;

  return (
    <DeviceDrawer
      {...base}
      platform="zcode"
      platformLabel="ZCode"
      title={title}
      logo={<VendorLogo vendor="zhipu" size={18} />}
      plan={plan}
      planClass={planClass}
      health={deviceHealth(a, null, "需要重新导入")}
      checked={stampText(a.lastCheckedAt, "检查")}
      problem={a.status === "dead" ? undefined : "官方客户端里的登录失效了"}
      canRefresh={true}
      reauth={{ label: "重新导入", icon: "download" }}
      overview={(ctx) => (
        <>
          <DrawerSection title="套餐与余额">
            <div className="kv">
              <DrawerRow label="上游" value={upstream} />
              <DrawerRow
                label="实时余额"
                value={base.balanceText || "未检测（点击顶部「刷新」查询）"}
                faint={!base.balanceText}
              />
              {base.balanceSummary && base.balanceSummary !== base.balanceText ? (
                <DrawerRow label="说明" value={base.balanceSummary} />
              ) : null}
            </div>
          </DrawerSection>
          {/* 几时检查过已经写在标题区，这一节不再挂第二遍。 */}
          <DrawerSection title="凭证">
            <div className="kv">
              {email && email !== title ? <DrawerRow label="账号" value={ctx.mask(email)} copy={email} mono /> : null}
              <DrawerRow label="形式" value={form} />
              {/* 体验套餐是一张 JWT，没有 Key 可认，不写一行空的。 */}
              {a.hasApiKey || keyText ? (
                <DrawerRow
                  label="Key"
                  value={keyText ?? "—"}
                  mono={Boolean(keyText)}
                  faint={!keyText}
                  hint={keyText ? "只留了前几位，给人认是哪一把" : undefined}
                />
              ) : null}
              {a.accountRef !== title && a.accountRef !== a.email ? (
                <DrawerRow label="账号 ID" value={ctx.mask(a.accountRef)} copy={a.accountRef} mono />
              ) : null}
              {ctx.usable && a.lastError ? <DrawerRow label="上次出错" value={a.lastError} tone="bad" /> : null}
            </div>
          </DrawerSection>
        </>
      )}
      source={a.hasApiKey ? "API Key" : "客户端令牌"}
      // 导入时客户端的凭证文件没动过，删这一份也不会把官方客户端登出。
      deleteWarning="会连同它的凭证一起从 AetherHub 删除，不可恢复；官方 ZCode 客户端里的登录不受影响。"
    />
  );
}
