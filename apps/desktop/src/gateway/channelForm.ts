/**
 * 新建 / 编辑通道表单的纯函数：前缀怎么起、哪些名字不能用、默认挑哪些号。
 *
 * 规矩和 Rust 的 `platform::validate_slug` 一致——那边是最后的裁判，这里只为了在用户敲字时
 * 就说清楚，不必等点了「创建」才报错。
 */
import type { PlatformAccountView } from "../ipc/types";

/**
 * 每个平台在请求里认的前缀（和 Rust 各平台的 `ROUTE_PREFIXES` 一致）：落到这个平台排在最前的那条通道。
 */
export const PLATFORM_ROUTE_PREFIXES: Record<string, string[]> = {
  chatgpt: ["chatgpt", "codex", "openai-oauth"],
  kiro: ["kiro"],
  zcode: ["zcode", "glm"],
  qoder: ["qoder"],
  claude: ["claude"],
  antigravity: ["antigravity", "agy", "google"],
  provider: ["provider"],
};

/** 不能拿来给别的平台当通道前缀的名字：请求前缀，再加上设置里认的写法（`qoder-cn`）。 */
export const PLATFORM_PREFIXES: Record<string, string[]> = {
  chatgpt: ["chatgpt", "codex", "openai-oauth"],
  kiro: ["kiro"],
  zcode: ["zcode", "glm"],
  qoder: ["qoder", "qoder-cn"],
  claude: ["claude"],
  antigravity: ["antigravity", "agy", "google"],
  provider: ["provider"],
};

const RESERVED = ["cursor", "mesh", "p2p", "auto", "default", "nexus", "client", "v1"];

export const MAX_SLUG_LEN = 32;

/** 敲进来的前缀先规整一下：小写、空白换成连字符、去掉末尾的斜杠。 */
export function normalizeSlug(raw: string): string {
  return raw.trim().toLowerCase().replace(/\s+/g, "-").replace(/\/+$/, "");
}

/**
 * 这个前缀能不能用；能用返回 null，不能用返回一句给人看的原因。
 * `taken` 是已有通道的 id（编辑时不含自己）。
 */
export function slugProblem(raw: string, platform: string, taken: readonly string[], platformLabel?: (id: string) => string): string | null {
  const slug = normalizeSlug(raw);
  if (!slug) return "前缀不能为空";
  if (slug.length > MAX_SLUG_LEN) return `最长 ${MAX_SLUG_LEN} 个字符`;
  if (!/^[a-z0-9-]+$/.test(slug)) return "只能用小写字母、数字和连字符";
  if (slug.startsWith("-") || slug.endsWith("-")) return "不能以连字符开头或结尾";
  if (RESERVED.includes(slug)) return `「${slug}」是保留的名字`;
  const own = PLATFORM_PREFIXES[platform] ?? [];
  if (!own.includes(slug)) {
    const other = Object.entries(PLATFORM_PREFIXES).find(([id, list]) => id !== platform && list.includes(slug));
    if (other) return `「${slug}/」是 ${platformLabel?.(other[0]) ?? other[0]} 的前缀`;
  }
  if (taken.some((t) => t.toLowerCase() === slug)) return `已经有一条叫「${slug}」的通道了`;
  return null;
}

/** 新建时建议的前缀：平台 id 没人用就用它，否则 `{平台}-2`、`{平台}-3`…（和 Rust 一致）。 */
export function suggestSlug(platform: string, taken: readonly string[]): string {
  const free = (s: string) => !taken.some((t) => t.toLowerCase() === s);
  if (free(platform)) return platform;
  for (let n = 2; ; n++) {
    const s = `${platform}-${n}`;
    if (free(s)) return s;
  }
}

/** 新建时建议的名字：这个平台的第一条就叫平台名，之后是「Claude 2」「Claude 3」。 */
export function suggestLabel(platformLabel: string, sameCount: number): string {
  return sameCount === 0 ? platformLabel : `${platformLabel} ${sameCount + 1}`;
}

/**
 * 选中（或改选）一个平台时建议的名字和前缀。`existing` 是本机已有的通道。
 * 这个平台已经有通道时，平台名本身是那条通道的别名（`claude/…` 落在它上面）：默认前缀不去抢它，
 * 从 `{平台}-2` 起。
 */
export function suggestChannel(
  platform: string,
  platformLabel: string,
  existing: readonly { id: string; platform: string }[],
): { label: string; slug: string } {
  const same = existing.filter((c) => c.platform === platform).length;
  const taken = existing.map((c) => c.id);
  return {
    label: suggestLabel(platformLabel, same),
    slug: suggestSlug(platform, same > 0 ? [...taken, platform] : taken),
  };
}

/**
 * 号「也在」哪几条通道：写通道的名字（「工作」），不写 id（`claude-work`）。id 是写进客户端配置的，
 * 挑号时人认的是自己起的名字。查不到的（刚删掉、列表还没刷新）照写 id。
 */
export function channelNames(ids: readonly string[], channels: readonly { id: string; label: string }[]): string[] {
  return ids.map((id) => channels.find((c) => c.id.toLowerCase() === id.toLowerCase())?.label || id);
}

/**
 * 新建时默认勾上的号：能用的、还没进任何通道的。这个平台的第一条通道就是「全部能用的号」，
 * 和以前一个平台一池号的样子一样；再建一条时默认只勾新来的，不去抢已经分好的。
 */
export function defaultPicks(accounts: readonly PlatformAccountView[]): string[] {
  return accounts.filter((a) => a.enabled && a.usable && a.channels.length === 0).map((a) => a.id);
}

/** 一个号在挑选列表里的一句状态。 */
export function accountState(a: PlatformAccountView): { text: string; tone: "ok" | "warn" | "muted" } {
  if (!a.enabled) return { text: "已暂停", tone: "muted" };
  if (!a.usable) return { text: "不可用", tone: "warn" };
  return { text: "可用", tone: "ok" };
}
