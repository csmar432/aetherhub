/**
 * 渠道元数据唯一真相源（Single Source of Truth）。
 *
 * 统一承载 7 个主力订阅平台 + 14 个内置协议号池 + 1 个通用 API 渠道的标识、品牌分组、
 * 能力矩阵、路由映射与 API 预设，消除跨页面手写映射表造成的漂移。
 */
import type { ApiFormat, AuthField } from "../ipc/types";
import { go, type AccountPlatform, type ProviderCategory, type Route } from "../shell/nav";

export type ChannelGroupId = "subscriptions" | "pools" | "api";

export type KeepaliveStrategy =
  | "jwt_refresh"
  | "pat_exchange"
  | "session_heartbeat"
  | "health_probe";

export type BuiltinPoolCategory = Exclude<ProviderCategory, "presets">;
export type SubscriptionChannelId = Exclude<AccountPlatform, "provider">;
export type CanonicalChannelId = SubscriptionChannelId | BuiltinPoolCategory | "provider";

export interface ChannelCapabilities {
  localHarvest: boolean;
  qrLogin: boolean;
  keepaliveStrategy: KeepaliveStrategy;
  maxMarginSecs?: number;
}

export interface ChannelRegionOption {
  value: string;
  label: string;
  baseUrl: string;
}

export interface ChannelMeta {
  id: CanonicalChannelId;
  group: ChannelGroupId;
  label: string;
  logoId: string;
  keywords: string;
  apiFormat?: ApiFormat;
  capabilities: ChannelCapabilities;
  regionOptions?: readonly ChannelRegionOption[];
}

export interface BrandTabMeta {
  id: Exclude<AccountPlatform, "provider"> | `brand:${ProviderCategory}`;
  label: string;
  logoId: string;
  platform: AccountPlatform;
  category?: ProviderCategory;
  keywords: string;
}

export interface BrandGroupMeta {
  id: ChannelGroupId;
  label: string;
  items: BrandTabMeta[];
}

export interface AssignablePlatform {
  id: string;
  label: string;
}

export interface ApiPreset {
  id: string;
  label: string;
  website: string;
  baseUrl: string;
  format: ApiFormat;
  auth: AuthField;
  /** 支持后端 `batch_import_preset_provider` 一键批量速导时的提示信息。 */
  batch?: {
    label?: string;
    hint: string;
    placeholder: string;
  };
}

export const CHANNELS: readonly ChannelMeta[] = [
  // ── 7 个主力订阅平台 ───────────────────────────────────────────────────
  {
    id: "cursor",
    group: "subscriptions",
    label: "Cursor",
    logoId: "cursor",
    keywords: "ide crsr",
    capabilities: {
      localHarvest: true,
      qrLogin: false,
      keepaliveStrategy: "jwt_refresh",
      maxMarginSecs: 3600,
    },
  },
  {
    id: "chatgpt",
    group: "subscriptions",
    label: "ChatGPT",
    logoId: "chatgpt",
    keywords: "openai codex",
    capabilities: {
      localHarvest: true,
      qrLogin: false,
      keepaliveStrategy: "jwt_refresh",
      maxMarginSecs: 900,
    },
  },
  {
    id: "antigravity",
    group: "subscriptions",
    label: "Antigravity",
    logoId: "antigravity",
    keywords: "google gemini 反重力",
    capabilities: {
      localHarvest: true,
      qrLogin: false,
      keepaliveStrategy: "jwt_refresh",
      maxMarginSecs: 600,
    },
  },
  {
    id: "claude",
    group: "subscriptions",
    label: "Claude",
    logoId: "claude",
    keywords: "anthropic",
    capabilities: {
      localHarvest: true,
      qrLogin: false,
      keepaliveStrategy: "jwt_refresh",
      maxMarginSecs: 900,
    },
  },
  {
    id: "kiro",
    group: "subscriptions",
    label: "Kiro",
    logoId: "kiro",
    keywords: "aws amazon",
    capabilities: {
      localHarvest: true,
      qrLogin: false,
      keepaliveStrategy: "jwt_refresh",
      maxMarginSecs: 600,
    },
  },
  {
    id: "qoder",
    group: "subscriptions",
    label: "Qoder",
    logoId: "qoder",
    keywords: "alibaba 阿里",
    capabilities: {
      localHarvest: false,
      qrLogin: false,
      keepaliveStrategy: "pat_exchange",
      maxMarginSecs: 900,
    },
  },
  {
    id: "zcode",
    group: "subscriptions",
    label: "ZCode",
    logoId: "zcode",
    keywords: "zhipu glm 智谱",
    capabilities: {
      localHarvest: true,
      qrLogin: false,
      keepaliveStrategy: "health_probe",
    },
  },

  // ── 14 个内置协议号池 ──────────────────────────────────────────────────
  {
    id: "amazon-quick",
    group: "pools",
    label: "Amazon Quick",
    logoId: "amazon-quick",
    keywords: "aws quick",
    apiFormat: "amazon_quick",
    capabilities: {
      localHarvest: true,
      qrLogin: false,
      keepaliveStrategy: "jwt_refresh",
      maxMarginSecs: 600,
    },
  },
  {
    id: "trae",
    group: "pools",
    label: "Trae IDE",
    logoId: "trae",
    keywords: "bytedance 字节 solo",
    apiFormat: "trae",
    capabilities: {
      localHarvest: true,
      qrLogin: false,
      keepaliveStrategy: "jwt_refresh",
      maxMarginSecs: 600,
    },
    regionOptions: [
      { value: "cn", label: "国内版 (trae.cn)", baseUrl: "https://trae-api-cn.mchost.guru" },
      { value: "intl", label: "国际版 (trae.ai)", baseUrl: "https://coresg-normal.trae.ai" },
    ],
  },
  {
    id: "loomy",
    group: "pools",
    label: "Loomy",
    logoId: "loomy",
    keywords: "iflytek 科大讯飞",
    apiFormat: "loomy",
    capabilities: {
      localHarvest: true,
      qrLogin: false,
      keepaliveStrategy: "session_heartbeat",
    },
  },
  {
    id: "quwork",
    group: "pools",
    label: "QuWork",
    logoId: "quwork",
    keywords: "微服",
    apiFormat: "quwork",
    capabilities: {
      localHarvest: true,
      qrLogin: false,
      keepaliveStrategy: "session_heartbeat",
    },
  },
  {
    id: "raccoon",
    group: "pools",
    label: "商汤小浣熊",
    logoId: "raccoon",
    keywords: "xhx sensetime",
    apiFormat: "raccoon",
    capabilities: {
      localHarvest: true,
      qrLogin: false,
      keepaliveStrategy: "jwt_refresh",
      maxMarginSecs: 600,
    },
  },
  {
    id: "codearts",
    group: "pools",
    label: "华为 CodeArts",
    logoId: "codearts",
    keywords: "huawei 码道",
    apiFormat: "codearts",
    capabilities: {
      localHarvest: true,
      qrLogin: false,
      keepaliveStrategy: "jwt_refresh",
      maxMarginSecs: 600,
    },
  },
  {
    id: "kimicode",
    group: "pools",
    label: "Kimi Code",
    logoId: "kimicode",
    keywords: "moonshot cli",
    apiFormat: "kimicode",
    capabilities: {
      localHarvest: true,
      qrLogin: false,
      keepaliveStrategy: "jwt_refresh",
      maxMarginSecs: 600,
    },
    regionOptions: [
      { value: "cn", label: "国内站 (kimi.com)", baseUrl: "https://api.kimi.com/coding/v1" },
      { value: "intl", label: "国际站 (kimi.ai)", baseUrl: "https://api.kimi.ai/coding/v1" },
    ],
  },
  {
    id: "catpaw",
    group: "pools",
    label: "美团 CatPaw",
    logoId: "catpaw",
    keywords: "meituan",
    apiFormat: "catpaw",
    capabilities: {
      localHarvest: true,
      qrLogin: false,
      keepaliveStrategy: "session_heartbeat",
    },
  },
  {
    id: "workbuddy",
    group: "pools",
    label: "WorkBuddy",
    logoId: "workbuddy",
    keywords: "tencent 腾讯",
    apiFormat: "workbuddy",
    capabilities: {
      localHarvest: true,
      qrLogin: false,
      keepaliveStrategy: "jwt_refresh",
      maxMarginSecs: 120,
    },
    regionOptions: [
      { value: "cn", label: "国内版 (copilot.tencent.com)", baseUrl: "https://copilot.tencent.com" },
      { value: "intl", label: "国际版 (workbuddy.ai)", baseUrl: "https://www.workbuddy.ai" },
    ],
  },
  {
    id: "doubao",
    group: "pools",
    label: "豆包",
    logoId: "doubao",
    keywords: "bytedance 字节 扫码",
    apiFormat: "doubao",
    capabilities: {
      localHarvest: true,
      qrLogin: true,
      keepaliveStrategy: "session_heartbeat",
    },
  },
  {
    id: "qwen-code",
    group: "pools",
    label: "通义 Qwen Code",
    logoId: "qwen-code",
    keywords: "alibaba qwen coder 通义千问 cli oauth",
    apiFormat: "qwen_code",
    capabilities: {
      localHarvest: true,
      qrLogin: true,
      keepaliveStrategy: "jwt_refresh",
      maxMarginSecs: 600,
    },
  },
  {
    id: "iflow",
    group: "pools",
    label: "心流 iFlow",
    logoId: "iflow",
    keywords: "iflow 心流 cli bxauth",
    apiFormat: "iflow",
    capabilities: {
      localHarvest: true,
      qrLogin: false,
      keepaliveStrategy: "session_heartbeat",
    },
  },
  {
    id: "bailian-coding",
    group: "pools",
    label: "百炼 Coding Plan",
    logoId: "bailian-coding",
    keywords: "alibaba dashscope sk-sp 阿里云百炼 编程套餐",
    apiFormat: "bailian_coding",
    capabilities: {
      localHarvest: true,
      qrLogin: false,
      keepaliveStrategy: "health_probe",
    },
    regionOptions: [
      { value: "cn", label: "国内版 (coding.dashscope.aliyuncs.com)", baseUrl: "https://coding.dashscope.aliyuncs.com/v1" },
      { value: "intl", label: "国际版 (coding-intl.dashscope.aliyuncs.com)", baseUrl: "https://coding-intl.dashscope.aliyuncs.com/v1" },
    ],
  },
  {
    id: "opencode-zen",
    group: "pools",
    label: "OpenCode Zen",
    logoId: "opencode-zen",
    keywords: "opencode zen free oc_sk",
    apiFormat: "opencode_zen",
    capabilities: {
      localHarvest: true,
      qrLogin: false,
      keepaliveStrategy: "health_probe",
    },
  },

  // ── 通用 API 渠道 ──────────────────────────────────────────────────────
  {
    id: "provider",
    group: "api",
    label: "API 渠道",
    logoId: "provider",
    keywords: "25 预设 deepseek openrouter gemini ollama",
    capabilities: {
      localHarvest: false,
      qrLogin: false,
      keepaliveStrategy: "health_probe",
    },
  },
] as const;

const GROUP_LABELS: Record<ChannelGroupId, string> = {
  subscriptions: "主力订阅",
  pools: "内置号池",
  api: "API 渠道",
};

const CHANNEL_BY_ID = new Map<string, ChannelMeta>(CHANNELS.map((c) => [c.id, c]));

export const BUILTIN_POOL_CHANNELS: readonly (ChannelMeta & {
  id: BuiltinPoolCategory;
  apiFormat: ApiFormat;
})[] = CHANNELS.filter(
  (c): c is ChannelMeta & { id: BuiltinPoolCategory; apiFormat: ApiFormat } =>
    c.group === "pools" && Boolean(c.apiFormat),
);

export const BUILTIN_POOL_API_FORMAT: Record<BuiltinPoolCategory, ApiFormat> = Object.fromEntries(
  BUILTIN_POOL_CHANNELS.map((c) => [c.id, c.apiFormat]),
) as Record<BuiltinPoolCategory, ApiFormat>;

const BUILTIN_POOL_BY_FORMAT = new Map<ApiFormat, ChannelMeta & { id: BuiltinPoolCategory }>(
  BUILTIN_POOL_CHANNELS.map((c) => [c.apiFormat, c]),
);

const SUBSCRIPTION_IDS = new Set<string>(
  CHANNELS.filter((c) => c.group === "subscriptions").map((c) => c.id),
);

const BUILTIN_POOL_IDS = new Set<string>(BUILTIN_POOL_CHANNELS.map((c) => c.id));

/** 聚合号池中按 `ApiFormat` 隔离的内置格式池（含历史 Copilot 协议）。 */
export const FORMAT_POOL_IDS: ReadonlySet<string> = new Set<string>([
  "copilot",
  ...BUILTIN_POOL_CHANNELS.map((c) => c.id),
]);

export const BRAND_GROUPS: BrandGroupMeta[] = (["subscriptions", "pools", "api"] as const).map(
  (groupId) => ({
    id: groupId,
    label: GROUP_LABELS[groupId],
    items: CHANNELS.filter((c) => c.group === groupId).map((c): BrandTabMeta => {
      if (c.group === "subscriptions") {
        return {
          id: c.id as SubscriptionChannelId,
          label: c.label,
          logoId: c.logoId,
          platform: c.id as AccountPlatform,
          keywords: c.keywords,
        };
      }
      const category: ProviderCategory = c.group === "api" ? "presets" : (c.id as BuiltinPoolCategory);
      return {
        id: `brand:${category}`,
        label: c.label,
        logoId: c.logoId,
        platform: "provider",
        category,
        keywords: c.keywords,
      };
    }),
  }),
);

export const ALL_BRANDS: BrandTabMeta[] = BRAND_GROUPS.flatMap((g) => g.items);

export const ASSIGNABLE_PLATFORMS: readonly AssignablePlatform[] = CHANNELS.map((c) => ({
  id: c.id,
  label: c.id === "provider" ? "API 渠道 / 自定义" : c.label,
}));

export function channelMeta(id: string): ChannelMeta | undefined {
  const normalized = id.trim().toLowerCase().replace(/^brand:/, "").replace(/_/g, "-");
  if (normalized === "presets") return CHANNEL_BY_ID.get("provider");
  return CHANNEL_BY_ID.get(normalized);
}

export function builtinPoolByFormat(format: ApiFormat): (ChannelMeta & { id: BuiltinPoolCategory }) | undefined {
  return BUILTIN_POOL_BY_FORMAT.get(format);
}

export function emptyProviderCats(): Record<ProviderCategory, number> {
  const out = { presets: 0 } as Record<ProviderCategory, number>;
  for (const pool of BUILTIN_POOL_CHANNELS) {
    out[pool.id] = 0;
  }
  return out;
}

/** 将平台名或通道 ID 映射到目标账号页路由；无法归属到具体账号页时回落到网关选号。 */
export function routeForChannel(platformOrId: string, secondaryId?: string): Route {
  const candidates = [platformOrId, secondaryId]
    .filter((v): v is string => Boolean(v && v.trim()))
    .map((v) => v.trim().toLowerCase().replace(/^brand:/, "").replace(/_/g, "-"));

  let genericProvider = false;
  for (const key of candidates) {
    if (BUILTIN_POOL_IDS.has(key)) {
      return go("accounts", { platform: "provider", category: key as ProviderCategory });
    }
    if (key === "cursor" || key === "grokbot") {
      return go("accounts");
    }
    if (SUBSCRIPTION_IDS.has(key)) {
      return go("accounts", { platform: key as AccountPlatform });
    }
    if (key === "provider" || key === "presets") {
      genericProvider = true;
    }
  }
  if (genericProvider) {
    return go("accounts", { platform: "provider", category: "presets" });
  }
  return go("connect", { connectTab: "pool" });
}

/**
 * 通用 API 渠道预设（仅包含第三方 API 供应商，不含已有独立品牌页签的 14 大内置号池）。
 *
 * 所有带 `batch` 的预设 `id` 与 Rust `batch_import_preset_provider` 的 `preset_id` 严格一致
 *（如 `bailian`、`moonshot`）。
 */
export const API_PRESETS: readonly ApiPreset[] = [
  {
    id: "deepseek",
    label: "DeepSeek",
    website: "https://api-docs.deepseek.com",
    baseUrl: "https://api.deepseek.com/anthropic",
    format: "anthropic",
    auth: "auth_token",
    batch: {
      label: "DeepSeek 官方",
      hint: "deepseek-chat / deepseek-reasoner（高 Cache 命中折扣）",
      placeholder: "sk-...",
    },
  },
  {
    id: "gemini",
    label: "Google AI Studio",
    website: "https://aistudio.google.com",
    baseUrl: "https://generativelanguage.googleapis.com/v1beta/openai",
    format: "openai_chat",
    auth: "auth_token",
    batch: {
      hint: "gemini-2.5-flash / gemini-2.5-pro（慷慨免费层，免信用卡）",
      placeholder: "AIzaSy...",
    },
  },
  {
    id: "openrouter",
    label: "OpenRouter",
    website: "https://openrouter.ai",
    baseUrl: "https://openrouter.ai/api/v1",
    format: "openai_chat",
    auth: "auth_token",
    batch: {
      hint: ":free 免费池 + 全模型付费兜底",
      placeholder: "sk-or-v1-...",
    },
  },
  {
    id: "siliconflow",
    label: "硅基流动",
    website: "https://siliconflow.cn",
    baseUrl: "https://api.siliconflow.cn/v1",
    format: "openai_chat",
    auth: "auth_token",
    batch: {
      label: "硅基流动 SiliconFlow",
      hint: "国内直连高速 · DeepSeek / Qwen3 / GLM",
      placeholder: "sk-...",
    },
  },
  {
    id: "nvidia",
    label: "NVIDIA NIM",
    website: "https://build.nvidia.com",
    baseUrl: "https://integrate.api.nvidia.com/v1",
    format: "openai_chat",
    auth: "auth_token",
    batch: {
      hint: "build.nvidia.com 开发者免费层 · DeepSeek / Qwen / Llama",
      placeholder: "nvapi-...",
    },
  },
  {
    id: "groq",
    label: "Groq",
    website: "https://console.groq.com",
    baseUrl: "https://api.groq.com/openai/v1",
    format: "openai_chat",
    auth: "auth_token",
    batch: {
      hint: "LPU 极速推理免费层（30 RPM）",
      placeholder: "gsk_...",
    },
  },
  {
    id: "modelscope",
    label: "魔搭 ModelScope",
    website: "https://modelscope.cn",
    baseUrl: "https://api-inference.modelscope.cn/v1",
    format: "openai_chat",
    auth: "auth_token",
    batch: {
      hint: "国内高额免费每日推理额度 · Qwen / DeepSeek",
      placeholder: "ms-...",
    },
  },
  {
    id: "zhipu",
    label: "智谱 GLM",
    website: "https://open.bigmodel.cn",
    baseUrl: "https://open.bigmodel.cn/api/anthropic",
    format: "anthropic",
    auth: "auth_token",
    batch: {
      hint: "glm-4.5 / glm-4-plus / glm-4-flash",
      placeholder: "id.secret...",
    },
  },
  {
    id: "bailian",
    label: "阿里云百炼",
    website: "https://bailian.console.aliyun.com",
    baseUrl: "https://dashscope.aliyuncs.com/compatible-mode/v1",
    format: "openai_chat",
    auth: "auth_token",
    batch: {
      hint: "qwen3-coder-plus / qwen-max / deepseek-r1",
      placeholder: "sk-...",
    },
  },
  {
    id: "ark",
    label: "火山方舟",
    website: "https://console.volcengine.com/ark",
    baseUrl: "https://ark.cn-beijing.volces.com/api/v3",
    format: "openai_chat",
    auth: "auth_token",
    batch: {
      label: "火山方舟 Ark",
      hint: "doubao-seed-2.0-pro / deepseek-r1（官方稳定 API）",
      placeholder: "ark-api-key...",
    },
  },
  {
    id: "ark-coding",
    label: "火山方舟 Coding Plan (OpenAI)",
    website: "https://console.volcengine.com/ark",
    baseUrl: "https://ark.cn-beijing.volces.com/api/coding/v3",
    format: "openai_chat",
    auth: "auth_token",
    batch: {
      hint: "ark-code-latest / doubao-seed-code / deepseek-v3.2（编程套餐 OpenAI 端）",
      placeholder: "ark-api-key...",
    },
  },
  {
    id: "ark-coding-anthropic",
    label: "火山方舟 Coding Plan (Claude Code)",
    website: "https://console.volcengine.com/ark",
    baseUrl: "https://ark.cn-beijing.volces.com/api/coding",
    format: "anthropic",
    auth: "auth_token",
    batch: {
      label: "火山方舟 Coding Plan (Anthropic)",
      hint: "原生 Anthropic Messages 端点，Claude Code 零翻译直连",
      placeholder: "ark-api-key...",
    },
  },
  {
    id: "moonshot",
    label: "Kimi (Moonshot)",
    website: "https://platform.moonshot.cn",
    baseUrl: "https://api.moonshot.cn/anthropic",
    format: "anthropic",
    auth: "auth_token",
    batch: {
      hint: "kimi-k2-0905-preview / moonshot-v1-128k",
      placeholder: "sk-...",
    },
  },
  {
    id: "minimax",
    label: "MiniMax",
    website: "https://platform.minimaxi.com",
    baseUrl: "https://api.minimax.chat/v1",
    format: "openai_chat",
    auth: "auth_token",
    batch: {
      hint: "MiniMax-M1 / abab6.5s-chat",
      placeholder: "eyJ...",
    },
  },
  {
    id: "xai",
    label: "xAI Grok",
    website: "https://console.x.ai",
    baseUrl: "https://api.x.ai/v1",
    format: "openai_chat",
    auth: "auth_token",
    batch: {
      hint: "grok-4 / grok-4-fast / grok-3-mini（官方直连）",
      placeholder: "xai-...",
    },
  },
  {
    id: "cerebras",
    label: "Cerebras",
    website: "https://cloud.cerebras.ai",
    baseUrl: "https://api.cerebras.ai/v1",
    format: "openai_chat",
    auth: "auth_token",
    batch: {
      hint: "2000+ tok/s 超高速免费推理层 · Qwen3 / GPT-OSS / Llama",
      placeholder: "csk-...",
    },
  },
  {
    id: "mistral",
    label: "Mistral Codestral",
    website: "https://console.mistral.ai",
    baseUrl: "https://api.mistral.ai/v1",
    format: "openai_chat",
    auth: "auth_token",
    batch: {
      hint: "codestral-latest / devstral-medium-latest（编程友好）",
      placeholder: "...",
    },
  },
  {
    id: "infini",
    label: "无问芯穹 Infini-AI",
    website: "https://cloud.infini-ai.com",
    baseUrl: "https://cloud.infini-ai.com/maas/v1",
    format: "openai_chat",
    auth: "auth_token",
    batch: {
      hint: "国内高额体验金 · DeepSeek-V3/R1 / Qwen3 / GLM",
      placeholder: "sk-...",
    },
  },
  {
    id: "stepfun",
    label: "阶跃星辰 StepFun",
    website: "https://platform.stepfun.com",
    baseUrl: "https://api.stepfun.com/v1",
    format: "openai_chat",
    auth: "auth_token",
    batch: {
      hint: "step-3 / step-2-16k / 多模态推理",
      placeholder: "...",
    },
  },
  {
    id: "together",
    label: "Together AI",
    website: "https://api.together.ai",
    baseUrl: "https://api.together.xyz/v1",
    format: "openai_chat",
    auth: "auth_token",
    batch: {
      hint: "DeepSeek-R1 / Qwen3 / Llama-4 开源旗舰集群",
      placeholder: "tgp_v1_...",
    },
  },
  {
    id: "fireworks",
    label: "Fireworks AI",
    website: "https://fireworks.ai",
    baseUrl: "https://api.fireworks.ai/inference/v1",
    format: "openai_chat",
    auth: "auth_token",
    batch: {
      hint: "低延迟高吞吐开源推理 · DeepSeek / Qwen / Llama",
      placeholder: "fw_...",
    },
  },
  {
    id: "perplexity",
    label: "Perplexity Sonar",
    website: "https://docs.perplexity.ai",
    baseUrl: "https://api.perplexity.ai",
    format: "openai_chat",
    auth: "auth_token",
    batch: {
      hint: "sonar-pro / sonar-reasoning-pro（实时联网搜索增强）",
      placeholder: "pplx-...",
    },
  },
  {
    id: "hunyuan",
    label: "腾讯混元",
    website: "https://cloud.tencent.com/product/hunyuan",
    baseUrl: "https://api.hunyuan.cloud.tencent.com/v1",
    format: "openai_chat",
    auth: "auth_token",
    batch: {
      hint: "hunyuan-turbos-latest / hunyuan-t1-latest",
      placeholder: "sk-...",
    },
  },
  {
    id: "lmstudio",
    label: "本地 LM Studio",
    website: "https://lmstudio.ai",
    baseUrl: "http://127.0.0.1:1234/v1",
    format: "openai_chat",
    auth: "auth_token",
    batch: {
      hint: "http://127.0.0.1:1234/v1 · 本地 MLX/GGUF 离线推理兜底",
      placeholder: "lm-studio",
    },
  },
  {
    id: "ollama",
    label: "本地 Ollama",
    website: "https://ollama.com",
    baseUrl: "http://127.0.0.1:11434/v1",
    format: "openai_chat",
    auth: "auth_token",
    batch: {
      hint: "http://127.0.0.1:11434/v1 · 零成本离线兜底（Key 可随意填 ollama）",
      placeholder: "ollama",
    },
  },
  {
    id: "anthropic",
    label: "Anthropic",
    website: "https://docs.anthropic.com",
    baseUrl: "https://api.anthropic.com",
    format: "anthropic",
    auth: "api_key",
  },
  {
    id: "openai",
    label: "OpenAI",
    website: "https://platform.openai.com",
    baseUrl: "https://api.openai.com/v1",
    format: "openai_responses",
    auth: "auth_token",
  },
];

export type BatchApiPreset = ApiPreset & { batch: NonNullable<ApiPreset["batch"]> };

export const BATCH_API_PRESETS: readonly BatchApiPreset[] = API_PRESETS.filter(
  (p): p is BatchApiPreset => Boolean(p.batch),
);
