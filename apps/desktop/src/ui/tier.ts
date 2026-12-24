/**
 * 订阅档徽章的档位：各平台的档名 → 五档之一，徽章按档上色（样式在 styles.css 的 `.plan`）。
 *
 * 按「这一档在自家排第几」分，不按名字：Cursor 的 Pro 是入门档，ChatGPT 的 Pro 是最高档，
 * 同一个颜色在哪个平台都是同一个意思。
 *
 * | 档 | 意思 | 例子 |
 * |---|---|---|
 * | free  | 没付费 | Free、免费体验版 |
 * | pro   | 入门付费档 | Cursor Pro、ChatGPT Plus、Google AI Pro、Claude Pro、Kiro Pro |
 * | max   | 加量档 | Cursor Pro+、ChatGPT Pro Lite、Claude Max、Kiro Pro+ |
 * | ultra | 最高档 | Cursor Ultra、ChatGPT Pro、Google AI Ultra、Claude Max 20x、Kiro Power |
 * | team  | 团队 / 企业 | Team、Business、Enterprise、团队版 |
 *
 * 认不出的档给 null，徽章是中性的 `plan`：不该凭空给一个没见过的档安上颜色。
 */
import type { PlanGroup } from "./usage";

export type Tier = "free" | "pro" | "max" | "ultra" | "team";

/** 徽章的类名：`plan plan-<档>`，试用中的号多一个 `is-trial`（描边换虚线）。 */
export function tierClass(tier: Tier | null, opts?: { trial?: boolean }): string {
  return ["plan", tier ? `plan-${tier}` : "", opts?.trial ? "is-trial" : ""].filter(Boolean).join(" ");
}

const norm = (s: string | null | undefined) => (s ?? "").trim().toLowerCase();
const has = (s: string, ...words: string[]) => words.some((w) => s.includes(w));

/**
 * Cursor：沿用 `planGroup` 的分组（列表的档位筛子也按它），这里只把组归到五档。
 *
 * 两代套餐按价钱并到同一条梯子上——库里两种号都有，同一个颜色在两代之间得是同一个意思：
 *
 * | 档 | The X Subscription（2026-10-12 起） | 旧版 Cursor 套餐 |
 * |---|---|---|
 * | free  | Free $0           | Hobby $0 |
 * | pro   | Plus $8           | Pro $20 |
 * | max   | Premium $30 · Super $100 | Pro+ $60 |
 * | ultra | Ultra $200        | Ultra $200 |
 * | team  | Teams 席位 · Enterprise | Teams Standard / Premium 席位 |
 *
 * 五个颜色装不下七八个档位，Premium 和 Super 只能同色；它们的**名字**照自己的写
 * （`planLabel`），分得清是哪一档的是那行字，颜色只回答「大概多高」。
 */
export function cursorTier(group: PlanGroup): Tier {
  switch (group) {
    case "ultra":
      return "ultra";
    case "super":
    case "premium":
    case "proplus":
      return "max";
    case "pro":
    case "plus":
      return "pro";
    case "team":
      return "team";
    // 认不出的档沿用 Free 那身灰（`planGroup` 的「未知」是没查过或没见过，不冒充付费档）。
    default:
      return "free";
  }
}

/** ChatGPT：Plus 是入门档，Pro 是最高档（不是 Cursor 那个 Pro）。 */
export function chatgptTier(plan: string | null | undefined): Tier | null {
  const p = norm(plan);
  if (!p) return null;
  if (has(p, "team", "business", "enterprise", "edu")) return "team";
  if (has(p, "prolite", "pro_lite", "pro-lite", "pro lite")) return "max";
  if (has(p, "pro")) return "ultra";
  if (has(p, "plus") || p === "go") return "pro";
  if (has(p, "free")) return "free";
  return null;
}

/** Google AI（Antigravity）：Plus / Pro 是付费档，Ultra 最高。 */
export function googleTier(tier: string | null | undefined): Tier | null {
  const t = norm(tier);
  if (!t) return null;
  if (has(t, "ultra", "helium")) return "ultra";
  if (has(t, "pro", "premium", "advanced", "plus")) return "pro";
  if (has(t, "free", "starter")) return "free";
  return null;
}

/** Claude：Pro < Max（5x）< Max 20x；Team / Enterprise 单列。 */
export function claudeTier(plan: string | null | undefined): Tier | null {
  const p = norm(plan);
  if (!p) return null;
  if (has(p, "team", "enterprise")) return "team";
  if (has(p, "20x")) return "ultra";
  if (has(p, "max")) return "max";
  if (has(p, "pro")) return "pro";
  if (has(p, "free")) return "free";
  return null;
}

/** Kiro：Pro < Pro+ < Power。认不出的按免费算（订阅名缺省就是 Free）。 */
export function kiroTier(plan: string | null | undefined): Tier {
  const p = norm(plan);
  if (has(p, "power")) return "ultra";
  if (has(p, "pro+", "pro plus", "proplus", "pro_plus")) return "max";
  if (has(p, "pro")) return "pro";
  if (has(p, "team", "enterprise")) return "team";
  return "free";
}

/** Qoder：同 Kiro 的分法，团队版有中文名。 */
export function qoderTier(plan: string | null | undefined): Tier {
  const p = norm(plan);
  if (has(p, "ultra")) return "ultra";
  if (has(p, "pro+", "pro plus", "proplus")) return "max";
  if (has(p, "pro")) return "pro";
  if (has(p, "team", "enterprise", "团队")) return "team";
  return "free";
}
