/**
 * 供应商表单用到的纯函数与预设。
 *
 * 供应商就是网关通道里的一个「号」：一把 API Key、一个兼容地址、一张模型清单。客户端怎么叫这些模型
 * （Claude Code 的四档、Codex 的一个模型）在「接入」里按客户端配，不存在供应商身上。
 */
import type { ApiFormat, AuthField, GatewayCandidateState, KeyProvider, ProviderPing } from "../../ipc/types";
import { API_PRESETS, builtinPoolByFormat } from "../../registry/channels";
import type { ProviderCategory } from "../../shell/nav";

export type { ApiFormat, AuthField };

export function formatLabel(format: ApiFormat): string {
  switch (format) {
    case "anthropic":
      return "Anthropic";
    case "openai_chat":
      return "OpenAI Chat";
    case "openai_responses":
      return "Responses";
    case "amazon_quick":
      return "Amazon Quick";
    case "trae":
      return "Trae IDE";
    case "loomy":
      return "Loomy";
    case "quwork":
      return "QuWork";
    case "raccoon":
      return "商汤小浣熊";
    case "codearts":
      return "华为 CodeArts";
    case "kimicode":
      return "Kimi Code";
    case "catpaw":
      return "美团 CatPaw";
    case "workbuddy":
      return "WorkBuddy";
    case "doubao":
      return "豆包";
    case "qwen_code":
      return "Qwen Code";
    case "iflow":
      return "iFlow";
    case "bailian_coding":
      return "百炼 Coding Plan";
    case "opencode_zen":
      return "OpenCode Zen";
    case "copilot":
      return "Copilot";
  }
}

/** 筛子和下拉里的顺序。 */
export const FORMAT_ORDER: ApiFormat[] = [
  "anthropic",
  "openai_chat",
  "openai_responses",
  "amazon_quick",
  "trae",
  "loomy",
  "quwork",
  "raccoon",
  "codearts",
  "kimicode",
  "catpaw",
  "workbuddy",
  "doubao",
  "qwen_code",
  "iflow",
  "bailian_coding",
  "opencode_zen",
  "copilot",
];

/** 下拉里每种格式右边那一小段：网关打的是它哪个路径。 */
export function formatPath(format: ApiFormat): string {
  switch (format) {
    case "anthropic":
      return "/v1/messages";
    case "openai_chat":
      return "/chat/completions";
    case "openai_responses":
      return "/responses";
    case "copilot":
      return "/chat/completions (Copilot)";
    case "amazon_quick":
      return "/streaming/quickwork-chat-bidirectional-stream (WS)";
    case "trae":
      return "/api/agent/v3/llm_utils_chat";
    case "loomy":
      return "/api/v1/chat/completions";
    case "quwork":
      return "/v1/chat/completions";
    case "raccoon":
      return "/api/web/llm/v2/chat/completions";
    case "codearts":
      return "/api/v2/chat/completions";
    case "kimicode":
      return "/coding/v1/chat/completions";
    case "catpaw":
      return "/api/agent/conversation/turn";
    case "workbuddy":
      return "/v2/chat/completions";
    case "doubao":
      return "/chat/completion";
    case "qwen_code":
      return "/v1/chat/completions";
    case "iflow":
      return "/v1/chat/completions";
    case "bailian_coding":
      return "/v1/chat/completions";
    case "opencode_zen":
      return "/zen/v1/chat/completions";
  }
}

/** Key 放在哪个请求头里。OpenAI 兼容的两种只认 Bearer，`authField` 只对 Anthropic 有意义。 */
export function authHeaderLabel(format: ApiFormat, auth: AuthField): string {
  switch (format) {
    case "amazon_quick":
      return "OIDC Bearer + EventStream";
    case "trae":
      return "Cloud-IDE-JWT + DeviceId";
    case "loomy":
      return "Bearer + token + traceparent";
    case "quwork":
      return "Bearer + X-QurWork-*";
    case "raccoon":
      return "Bearer (桌面 1.3.2 桌面头)";
    case "codearts":
      return "SDK-HMAC-SHA256";
    case "kimicode":
      return "OAuth Bearer + X-Msh-*";
    case "catpaw":
      return "X-Passport-Token + Direct SSE";
    case "doubao":
      return "Cookie";
    case "qwen_code":
      return "OAuth Bearer (PKCE)";
    case "iflow":
      return "Bearer / BXAuth → API Key";
    case "bailian_coding":
      return "Bearer (sk-sp-* + Coding UA)";
    case "opencode_zen":
      return "Bearer (oc_sk_* / public)";
    case "copilot":
      return "GitHub OAuth → Copilot Token";
    case "workbuddy":
    case "openai_chat":
    case "openai_responses":
      return "Authorization: Bearer";
    case "anthropic":
      return auth === "api_key" ? "x-api-key" : "Authorization: Bearer";
  }
}

/** 将协议格式映射到供应商页签下的品牌直达分类（14 大内置号池各自独立，其余归入 API 预设）。 */
export function builtinPoolCategoryOf(format: ApiFormat): ProviderCategory {
  return builtinPoolByFormat(format)?.id ?? "presets";
}

/** 卡上只放主机名：完整地址在抽屉里。解析不了就原样给。 */
export function hostOf(url: string): string {
  try {
    return new URL(url).host || url;
  } catch {
    return url;
  }
}

/** 一次直连测试的结果。只在这次打开应用期间记着，不落盘。 */
export type ProviderPingResult = { ok: true; r: ProviderPing; at: number } | { ok: false; error: string; at: number };

export type ProviderHealth = { tone: "ok" | "warn" | "bad"; text: string } | null;

/** 接力队里这家的处境。「待命」是常态，不标。 */
export function providerHealth(state: GatewayCandidateState | null | undefined): ProviderHealth {
  if (!state) return null;
  switch (state.kind) {
    case "current":
      return { tone: "ok", text: "正在用" };
    case "ready":
      return null;
    case "cooled":
      return { tone: "warn", text: `${state.models.join("、")} 冷却中` };
    case "exhausted":
      return { tone: "bad", text: `${state.reason} · ${Math.max(1, Math.ceil(state.retryInSecs / 60))} 分钟后重试` };
    case "quota_line":
      return { tone: "bad", text: "额度到线" };
  }
}

/**
 * 工具栏状态胶囊的三档，互斥。暂停的排最前（用户自己关的）；「需要处理」是开着却出不了流量的：
 * 直连测试没通，或者网关正因为报错把它晾着。冷却只是某几个模型歇一会儿，不算。
 */
export type ProviderBucket = "ok" | "attention" | "paused";

export function providerBucket(
  p: Pick<KeyProvider, "enabled">,
  state: GatewayCandidateState | null | undefined,
  ping: ProviderPingResult | undefined,
): ProviderBucket {
  if (!p.enabled) return "paused";
  if (ping && !ping.ok) return "attention";
  if (state?.kind === "exhausted" || state?.kind === "quota_line") return "attention";
  return "ok";
}

/** 搜索框：名称、地址、模型 id，不分大小写。 */
export function providerMatches(p: Pick<KeyProvider, "name" | "baseUrl" | "models">, query: string): boolean {
  const q = query.trim().toLowerCase();
  if (!q) return true;
  return p.name.toLowerCase().includes(q) || p.baseUrl.toLowerCase().includes(q) || p.models.some((m) => m.toLowerCase().includes(q));
}

/** 地址框下面那句提示：各格式填什么形状的地址。 */
export function baseUrlHint(format: ApiFormat): string {
  switch (format) {
    case "anthropic":
      return "根地址，后面会接 /v1/messages。填成 …/v1 也行，会自动去掉。";
    case "amazon_quick":
      return "Amazon Quick 端点（默认 https://cell001.dp.appintegrations.us-east-1.prod.plato.ai.aws.dev）；凭证填 OIDC Token / SSO 缓存 JSON，支持本机雷达一键导入。";
    case "trae":
      return "Trae IDE 后端地址（国内版 https://trae-api-cn.mchost.guru，国际版 https://coresg-normal.trae.ai）；凭证填 Cloud-IDE-JWT 或含 deviceId 的 JSON。";
    case "loomy":
      return 'Loomy 协议端点（默认 https://loomyad.xunfei.cn/api/v1）；凭证填 session 或 {"session":"...","userid":"..."}。';
    case "quwork":
      return "QuWork 协议端点（默认 https://llm.quwork.cn/v1）；凭证填 Bearer Token 或含 X-QurWork-* 请求头字段的 JSON。";
    case "raccoon":
      return "商汤小浣熊端点（默认 https://xiaohuanxiong.com/api/web/llm/v2）；凭证填桌面 1.3.2 桌面头 Bearer Token 或本机凭证 JSON。";
    case "codearts":
      return "华为云 CodeArts 地址（默认 https://snap-access.cn-north-4.myhuaweicloud.com）；凭证填 ak:sk[:security_token[:auth_token]] 或 JSON。";
    case "kimicode":
      return "Kimi Code 端点（国内站 https://api.kimi.com/coding/v1，国际站 https://api.kimi.ai/coding/v1）；凭证填 OAuth access_token / refresh_token 或 Kimi CLI 本地凭证 JSON。";
    case "catpaw":
      return "美团 CatPaw 端点（默认 https://ai.catpaw.meituan.com）；凭证填 X-Passport-Token / token::uid / auth.json。";
    case "workbuddy":
      return "WorkBuddy 根地址（国际版 https://www.workbuddy.ai，国内版 https://copilot.tencent.com）；凭证填 accessToken 或 token::userId。";
    case "doubao":
      return "豆包客户端协议地址（默认 https://www.doubao.com）；推荐使用「批量速导 → 一键同步本机豆包客户端」。";
    case "qwen_code":
      return "通义 Qwen Code 端点（默认 https://portal.qwen.ai/v1）；凭证填 OAuth access_token / refresh_token 或 ~/.qwen/oauth_creds.json。";
    case "iflow":
      return "心流 iFlow 端点（默认 https://apis.iflow.cn/v1）；凭证填 sk-... API Key、BXAuth Cookie 或 ~/.iflow/settings.json。";
    case "bailian_coding":
      return "百炼 Coding Plan 端点（国内版 https://coding.dashscope.aliyuncs.com/v1，国际版 https://coding-intl.dashscope.aliyuncs.com/v1）；凭证填 sk-sp-* API Key（自动附加 Coding UA）。";
    case "opencode_zen":
      return 'OpenCode Zen 端点（默认 https://opencode.ai/zen/v1）；凭证填 oc_sk_* API Key、auth.json 或 "public"（免注册免费公共池）。';
    case "copilot":
      return "GitHub Copilot 端点（默认 https://api.individual.githubcopilot.com）；凭证填 ghu_/gho_ GitHub OAuth Token，网关会自动换取短期会话票。";
    case "openai_chat":
    case "openai_responses":
      return "OpenAI SDK 里的 base URL，一般以 /v1 结尾（智谱是 /api/paas/v4）。没写版本段时会补 /v1。";
  }
}

/** 模型清单去空白、去 `[1m]`、去重（大小写不敏感），保留顺序。与 Rust `clean_models` 同一条规则。 */
export function cleanModels(models: string[]): string[] {
  const out: string[] = [];
  for (const raw of models) {
    const id = raw.trim().replace(/\[1m\]$/i, "").trim();
    if (!id || /\s/.test(id)) continue;
    if (out.some((m) => m.toLowerCase() === id.toLowerCase())) continue;
    out.push(id);
  }
  return out;
}

/** 一次粘进来好几个模型（逗号、空格、换行分隔）。 */
export function splitModels(text: string): string[] {
  return cleanModels(text.split(/[\s,，;；]+/));
}

/** 接入页「用它」时预选的模型：清单第一个。 */
export function primaryModel(p: Pick<KeyProvider, "models">): string {
  return p.models[0] ?? "";
}

export interface Preset {
  id: string;
  label: string;
  website: string;
  baseUrl: string;
  format: ApiFormat;
  auth: AuthField;
}

/** 常见的通用 API 供应商（由 `src/registry/channels.ts` 派生，不含已有独立品牌页签的内置号池）。 */
export const PRESETS: Preset[] = [
  { id: "custom", label: "自定义", website: "", baseUrl: "", format: "openai_chat", auth: "auth_token" },
  ...API_PRESETS.map(({ id, label, website, baseUrl, format, auth }) => ({
    id,
    label,
    website,
    baseUrl,
    format,
    auth,
  })),
];
