/**
 * 接入配置的生成器。纯函数：给地址、访问口令、模型，吐出能直接抄进客户端的配置。
 *
 * 对客户端来说网关只是一个地址和一个访问口令，配置文件的写法与接任何 OpenAI / Anthropic
 * 兼容服务一模一样。
 */
import { splitModelId, type LocalChannel } from "../gateway/channels";
import type { ClientRoute } from "../ipc/types";
import type { ClientId } from "../shell/nav";
import { homePath, PLATFORM, type Platform } from "../ui/platform";

export type Tool =
  | "claude"
  | "codex"
  | "opencode"
  | "grok"
  | "pi"
  | "dsh"
  | "gemini"
  | "qwencode"
  | "droid"
  | "aider"
  | "goose"
  | "cline"
  | "sdk";
export type Protocol = "openai" | "anthropic" | "responses" | "gemini";
export type Lang = "curl" | "python" | "js";

export interface ToolMeta {
  id: Tool;
  label: string;
  /** 这是给谁 / 什么场景用的，一句短话。 */
  sub: string;
  /** 卡片上的一个字符标识。 */
  glyph: string;
  /** 这个工具对中转讲哪种方言。SDK 卡可切。 */
  protocol: Protocol;
  /**
   * 配置文件相对家目录的位置。写相对形式而不是 `~/…`，是因为它在 Windows 上要显示成
   * `%USERPROFILE%\…`——同一份数据两种写法，只能存不带前缀的那部分。
   * 没有配置文件的工具（填面板、写代码）为 `null`，改看 [`where`]。
   */
  configRel: string | null;
  /** 没有配置文件时，东西填在哪。 */
  where: string;
}

/** 这个工具的配置该放在哪，按当前系统写。 */
export function toolWhere(tool: ToolMeta, platform: Platform = PLATFORM): string {
  return tool.configRel ? homePath(tool.configRel, platform) : tool.where;
}

export const TOOLS: ToolMeta[] = [
  {
    id: "claude",
    label: "Claude Code",
    sub: "Anthropic 协议",
    glyph: "C",
    protocol: "anthropic",
    configRel: ".claude/settings.json",
    where: "",
  },
  {
    id: "codex",
    label: "Codex CLI",
    sub: "Responses 协议",
    glyph: "≥",
    protocol: "responses",
    configRel: ".codex/config.toml",
    where: "",
  },
  {
    id: "opencode",
    label: "OpenCode",
    sub: "OpenAI 兼容",
    glyph: "○",
    protocol: "openai",
    configRel: ".config/opencode/opencode.json",
    where: "",
  },
  {
    id: "grok",
    label: "Grok CLI",
    sub: "Responses 协议",
    glyph: "G",
    protocol: "responses",
    configRel: ".grok/config.toml",
    where: "",
  },
  {
    id: "pi",
    label: "Pi",
    sub: "OpenAI 兼容",
    glyph: "π",
    protocol: "openai",
    configRel: ".pi/agent/models.json",
    where: "",
  },
  {
    id: "dsh",
    label: "DeepSeek Harness",
    sub: "OpenAI 兼容",
    glyph: "D",
    protocol: "openai",
    configRel: ".dsh/profiles/web/cordis.patch.yml",
    where: "",
  },
  {
    id: "gemini",
    label: "Gemini CLI",
    sub: "Gemini v1beta",
    glyph: "✦",
    protocol: "gemini",
    configRel: ".gemini/settings.json",
    where: "",
  },
  {
    id: "qwencode",
    label: "Qwen Code",
    sub: "OpenAI 兼容",
    glyph: "Q",
    protocol: "openai",
    configRel: ".qwen/settings.json",
    where: "",
  },
  {
    id: "droid",
    label: "Factory Droid",
    sub: "Anthropic 协议",
    glyph: "F",
    protocol: "anthropic",
    configRel: ".factory/settings.json",
    where: "",
  },
  {
    id: "aider",
    label: "Aider",
    sub: "OpenAI 兼容",
    glyph: "A",
    protocol: "openai",
    configRel: ".aider.conf.yml",
    where: "",
  },
  {
    id: "goose",
    label: "Goose",
    sub: "OpenAI 兼容",
    glyph: "g",
    protocol: "openai",
    configRel: ".config/goose/config.yaml",
    where: "",
  },
  {
    id: "cline",
    label: "Cline / 其他兼容客户端",
    sub: "OpenAI 兼容",
    glyph: "◇",
    protocol: "openai",
    configRel: null,
    where: "API Provider",
  },
  {
    id: "sdk",
    label: "SDK / cURL",
    sub: "自己写代码",
    glyph: "{}",
    protocol: "openai",
    configRel: null,
    where: "代码示例",
  },
];

export function toolMeta(id: Tool): ToolMeta {
  return TOOLS.find((t) => t.id === id)!;
}

/** 一个号源对外的两个地址。 */
export interface Endpoint {
  /** 不带 `/v1` 的根地址：Anthropic 协议填这个。 */
  root: string;
  /** 带 `/v1`：OpenAI / Responses 协议填这个。 */
  v1: string;
}

/** 去掉尾部斜杠和多余的 `/v1` 或 `/v1beta`，再拼出 root / v1 两个地址。 */
export function endpointOf(baseUrl: string): Endpoint {
  const root = baseUrl.trim().replace(/\/+$/, "").replace(/\/v1beta$/, "").replace(/\/v1$/, "");
  return { root, v1: `${root}/v1` };
}

export const PROTOCOL_INFO: Record<Protocol, { label: string; path: string; base: "v1" | "root" | "v1beta" }> = {
  openai: { label: "OpenAI Chat", path: "/v1/chat/completions", base: "v1" },
  anthropic: { label: "Anthropic", path: "/v1/messages", base: "root" },
  responses: { label: "Responses", path: "/v1/responses", base: "v1" },
  gemini: { label: "Google Gemini v1beta", path: "/v1beta/models/{model}:generateContent", base: "v1beta" },
};

/** 某种协议要填的 Base URL。 */
export function protocolBase(p: Protocol, ep: Endpoint): string {
  const base = PROTOCOL_INFO[p].base;
  if (base === "root") return ep.root;
  if (base === "v1beta") return `${ep.root}/v1beta`;
  return ep.v1;
}

/**
 * 写进客户端配置的模型名：去掉通道前缀。客户端配置指的是网关上它自己的口
 * （`/client/codex`），那里裸名就走这个客户端路由所在的通道；而 Codex 这类客户端要认得模型名
 * 才开得了对应能力，`chatgpt/gpt-5.4` 它不认。与 Rust `commands::connect::written_model` 同一条规则。
 */
export function clientModelId(id: string, channels?: LocalChannel[]): string {
  const m = id.trim();
  const s = splitModelId(m, channels);
  if (s.channel === "mesh") {
    const slash = s.name.indexOf("/");
    if (slash > 0) {
      const inner = s.name.slice(slash + 1).trim();
      if (inner) return inner;
    }
    return s.name.trim();
  }
  return s.channel ? s.name : m;
}

/** 网关上这个客户端自己的口：`http://127.0.0.1:8787/client/claude`。 */
export function clientEndpoint(ep: Endpoint, client: ClientId): Endpoint {
  const suffix = `/client/${client}`;
  return ep.root.endsWith(suffix) ? ep : endpointOf(`${ep.root}${suffix}`);
}

// ── 各工具的配置 ─────────────────────────────────────────────────────────────

/** 写给 Claude Code 的四个稳定档名。与 Rust `aetherhub_connect::claude::ALIAS_*` 一致。 */
export const CLAUDE_ALIASES = {
  sonnet: "claude-sonnet-4-6",
  opus: "claude-opus-4-8",
  haiku: "claude-haiku-4-5",
  fable: "claude-fable-5",
} as const;

export type ClaudeRole = keyof typeof CLAUDE_ALIASES;

/** 这一档实际走的模型。与 Rust `ClientRoute::role_model` 同一条规则：Fable 没配先跟 Opus。 */
export function roleModel(route: ClientRoute, role: ClaudeRole): string {
  const pick = (v: string | null | undefined) => (v?.trim() ? v.trim() : "");
  const main = route.model.trim();
  switch (role) {
    case "sonnet":
      return main;
    case "opus":
      return pick(route.opus) || main;
    case "haiku":
      return pick(route.haiku) || main;
    case "fable":
      return pick(route.fable) || pick(route.opus) || main;
  }
}

/**
 * Claude Code 接本地网关：四档写稳定档名（网关按档名换成路由里的模型，之后换模型不用再改这份
 * 文件），`*_MODEL_NAME` 写真实模型给菜单显示，`ANTHROPIC_MODEL` 不写（默认档交给 Claude Code）。
 * 与 `aetherhub-connect` 的 `claude::merge` 是同一份键表。
 */
export function claudeSettings(ep: Endpoint, key: string, route: ClientRoute): string {
  const oneM = (role: ClaudeRole) => (route.context1m && role !== "haiku" ? "[1m]" : "");
  const slot = (role: ClaudeRole) => `${CLAUDE_ALIASES[role]}${oneM(role)}`;
  return JSON.stringify(
    {
      env: {
        ANTHROPIC_BASE_URL: clientEndpoint(ep, "claude").root,
        ANTHROPIC_AUTH_TOKEN: key,
        ANTHROPIC_SMALL_FAST_MODEL: slot("haiku"),
        ANTHROPIC_DEFAULT_SONNET_MODEL: slot("sonnet"),
        ANTHROPIC_DEFAULT_SONNET_MODEL_NAME: roleModel(route, "sonnet"),
        ANTHROPIC_DEFAULT_OPUS_MODEL: slot("opus"),
        ANTHROPIC_DEFAULT_OPUS_MODEL_NAME: roleModel(route, "opus"),
        ANTHROPIC_DEFAULT_HAIKU_MODEL: slot("haiku"),
        ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME: roleModel(route, "haiku"),
        ANTHROPIC_DEFAULT_FABLE_MODEL: slot("fable"),
        ANTHROPIC_DEFAULT_FABLE_MODEL_NAME: roleModel(route, "fable"),
        // 429 防限频与长会话优化：长上下文提前 75% 自动压缩，防止超长上下文消耗单次巨大 Token 并发
        CLAUDE_AUTOCOMPACT_PCT_OVERRIDE: "75",
        CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: "1",
      },
    },
    null,
    2,
  );
}

/**
 * 口令内联进 config.toml：这是 Codex 三条取口令的路里唯一不依赖终端环境、也不会误发
 * ChatGPT 登录态的一条（`requires_openai_auth = false` 就是为了后者）。0.46 及更早只认
 * `auth.json`，所以那份另给一段当兜底。
 */
export function codexToml(
  ep: Endpoint,
  key: string,
  model: string,
  wire: "responses" | "chat" = "responses",
): string {
  model = clientModelId(model);
  return [
    `model_provider = "nexus"`,
    `model = "${model}"`,
    "",
    "[model_providers.nexus]",
    `name = "nexus"`,
    `base_url = "${ep.v1}"`,
    `wire_api = "${wire}"`,
    `requires_openai_auth = false`,
    `experimental_bearer_token = "${key}"`,
  ].join("\n");
}

export function codexAuth(key: string): string {
  return JSON.stringify({ OPENAI_API_KEY: key }, null, 2);
}

/**
 * 注册独立的自定义供应商 `provider.nexus`（`@ai-sdk/openai-compatible`），顶层模型写成 `nexus/{id}`。
 * 不劫持内置 `openai` provider——避免破坏原生 OpenAI OAuth 或非 OpenAI 模型名报 `ModelNotFoundError`。
 */
export function opencodeJson(ep: Endpoint, key: string, model: string): string {
  model = clientModelId(model);
  return (
    JSON.stringify(
      {
        $schema: "https://opencode.ai/config.json",
        provider: {
          nexus: {
            npm: "@ai-sdk/openai-compatible",
            name: "AetherHub",
            options: {
              baseURL: ep.v1,
              apiKey: key,
            },
            models: {
              [model]: {
                name: model,
                tool_call: true,
                reasoning: true,
                attachment: true,
                limit: {
                  context: 200000,
                  output: 32000,
                },
              },
            },
          },
        },
        model: `nexus/${model}`,
      },
      null,
      2,
    ) + "\n"
  );
}

/** 对齐 Grok CLI / CLIProxyAPI 的 named model，走 Responses。 */
export function grokToml(ep: Endpoint, key: string, model: string): string {
  model = clientModelId(model);
  return [
    `[models]`,
    `default = "grok"`,
    "",
    `[model.grok]`,
    `model = "${model}"`,
    `base_url = "${ep.v1}"`,
    `api_key = "${key}"`,
    `api_backend = "responses"`,
  ].join("\n");
}

/** Pi 把 `$NAME` 当环境变量、开头的 `!` 当命令：口令按字面量写要转义。与 Rust `pi::literal` 一致。 */
function piLiteral(key: string): string {
  const escaped = key.replace(/\$/g, "$$$$");
  return escaped.startsWith("!") ? `$${escaped}` : escaped;
}

/**
 * Pi 的 models.json：加一个自定义供应商 `nexus`（OpenAI Chat 协议），内置的供应商一个不动。
 * 与 Rust `aetherhub_connect::pi::merge_models` 同一份键表。
 */
export function piModelsJson(ep: Endpoint, key: string, model: string): string {
  model = clientModelId(model);
  return (
    JSON.stringify(
      {
        providers: {
          nexus: {
            name: "AetherHub",
            baseUrl: ep.v1,
            api: "openai-completions",
            apiKey: piLiteral(key),
            models: [
              {
                id: model,
                reasoning: true,
                input: ["text", "image"],
                contextWindow: 200000,
                maxTokens: 32000,
              },
            ],
          },
        },
      },
      null,
      2,
    ) + "\n"
  );
}

/** Pi 的 settings.json：启动默认的供应商和模型。 */
export function piSettingsJson(model: string): string {
  return JSON.stringify({ defaultProvider: "nexus", defaultModel: clientModelId(model) }, null, 2) + "\n";
}

/** 能不加引号写的 YAML 字串；其余用 JSON 字串（本身就是合法的 YAML）。与 Rust `yamlx::plain_ok` 一致。 */
function yamlStr(s: string): string {
  const plain = /^[A-Za-z_][A-Za-z0-9_./-]*$/.test(s) && !/^(true|false|null|yes|no|on|off|y|n)$/i.test(s);
  return plain ? s : JSON.stringify(s);
}

/**
 * DeepSeek Harness 的 profile 补丁层（`~/.dsh/profiles/web/cordis.patch.yml`）：`llm-pi-ai` 里加一个
 * OpenAI Chat 协议的自定义供应商，默认模型指过去。口令不在这份文件里，`apiKeyEnv` 只是引用，值在
 * 凭证文件（`dshCredentialsYaml`）。与 Rust `aetherhub_connect::dsh::merge_patch` 同一份键表。
 */
export function dshPatchYaml(ep: Endpoint, model: string): string {
  model = yamlStr(clientModelId(model));
  return [
    "- id: llm-pi-ai",
    `  name: ${yamlStr("@deepseek-ai/dsh-llm-pi-ai")}`,
    "  config:",
    "    providers:",
    "      nexus:",
    "        displayName: AetherHub",
    "        api: openai-completions",
    `        baseURL: ${yamlStr(ep.v1)}`,
    "        apiKeyEnv: NEXUS_API_KEY",
    "        defaultContextWindow: 200000",
    "        defaultMaxTokens: 32000",
    "        models:",
    `          - id: ${model}`,
    "- id: agent-default-model",
    `  name: ${yamlStr("@deepseek-ai/dsh-agent-default-model")}`,
    "  config:",
    "    provider: nexus",
    `    model: ${model}`,
  ].join("\n");
}

/** DeepSeek Harness 的凭证文件（`~/.dsh/.credentials.yaml`）里我们那一把。 */
export function dshCredentialsYaml(key: string): string {
  return ["version: 1", "refs:", `  NEXUS_API_KEY: ${yamlStr(key)}`].join("\n");
}

/** Gemini CLI 的 `.gemini/settings.json`：与 `aetherhub_connect::gemini::merge_settings` 对齐，仅设置认证方式，模型与端点放在同目录 `.env`。 */
export function geminiSettingsJson(): string {
  return (
    JSON.stringify(
      {
        security: { auth: { selectedType: "gemini-api-key" } },
      },
      null,
      2,
    ) + "\n"
  );
}

/** Gemini CLI 的 `.gemini/.env`：指向网关 `/client/gemini` 根地址（SDK 自行拼 `/v1beta`）。 */
export function geminiEnv(ep: Endpoint, key: string, model: string): string {
  const m = clientModelId(model);
  return [
    `GOOGLE_GEMINI_BASE_URL=${clientEndpoint(ep, "gemini").root}`,
    `GEMINI_API_KEY=${key}`,
    `GEMINI_MODEL=${m}`,
  ].join("\n");
}

/** Qwen Code CLI 的 `.qwen/settings.json`：与 `aetherhub_connect::qwencode::merge_settings` 对齐，写入 `modelProviders.openai`，密钥放在同目录 `.env`。 */
export function qwencodeSettingsJson(ep: Endpoint, model: string): string {
  const m = clientModelId(model);
  const v1 = clientEndpoint(ep, "qwencode").v1;
  return (
    JSON.stringify(
      {
        security: { auth: { selectedType: "openai" } },
        model: { name: m },
        modelProviders: {
          openai: [
            {
              id: m,
              name: m,
              baseUrl: v1,
              envKey: "OPENAI_API_KEY",
            },
          ],
        },
      },
      null,
      2,
    ) + "\n"
  );
}

/** Qwen Code CLI 的 `.qwen/.env`：指向网关 `/client/qwencode/v1`。 */
export function qwencodeEnv(ep: Endpoint, key: string, model: string): string {
  const m = clientModelId(model);
  return [
    `OPENAI_BASE_URL=${clientEndpoint(ep, "qwencode").v1}`,
    `OPENAI_API_KEY=${key}`,
    `OPENAI_MODEL=${m}`,
  ].join("\n");
}

/** Factory Droid CLI 的 `.factory/settings.json`：与 `aetherhub_connect::droid::merge` 对齐，写入 `customModels`（Anthropic 协议）。 */
export function droidSettingsJson(ep: Endpoint, key: string, model: string): string {
  const m = clientModelId(model);
  return (
    JSON.stringify(
      {
        customModels: [
          {
            displayName: `AetherHub (${m})`,
            model: m,
            baseUrl: clientEndpoint(ep, "droid").root,
            apiKey: key,
            provider: "anthropic",
            maxOutputTokens: 65536,
          },
        ],
      },
      null,
      2,
    ) + "\n"
  );
}

/** Aider CLI 的 `.aider.conf.yml`：与 `aetherhub_connect::aider::merge` 对齐，模型归一化为 `openai/<model>`。 */
export function aiderConfigYaml(ep: Endpoint, key: string, model: string): string {
  const bare = clientModelId(model).replace(/^openai\//, "");
  return [
    `model: ${yamlStr(`openai/${bare}`)}`,
    `openai-api-base: ${yamlStr(clientEndpoint(ep, "aider").v1)}`,
    `openai-api-key: ${yamlStr(key)}`,
  ].join("\n");
}

/** Block Goose CLI 的 `.config/goose/config.yaml`：与 `aetherhub_connect::goose::merge_config` 对齐，`OPENAI_HOST` 不带 `/v1`。 */
export function gooseConfigYaml(ep: Endpoint, model: string): string {
  const m = clientModelId(model);
  return [
    "GOOSE_PROVIDER: openai",
    `GOOSE_MODEL: ${yamlStr(m)}`,
    `OPENAI_HOST: ${yamlStr(clientEndpoint(ep, "goose").root)}`,
    "OPENAI_BASE_PATH: v1/chat/completions",
  ].join("\n");
}

/** Block Goose CLI 的 `.config/goose/.env`：仅存放 `OPENAI_API_KEY`。 */
export function gooseEnv(key: string): string {
  return `OPENAI_API_KEY=${key}`;
}

/** Continue IDE (`~/.continue/config.yaml`)：直接走通用 `/v1`，保留模型通道前缀以精确选路。 */
export function continueYaml(ep: Endpoint, key: string, model: string): string {
  const m = model.trim() || "auto";
  return [
    "name: AetherHub",
    "version: 1.0.0",
    "schema: v1",
    "models:",
    `  - name: ${yamlStr(`AetherHub (${m})`)}`,
    "    provider: openai",
    `    model: ${yamlStr(m)}`,
    `    apiBase: ${yamlStr(ep.v1)}`,
    `    apiKey: ${yamlStr(key)}`,
  ].join("\n");
}

export interface Field {
  label: string;
  value: string;
}

/**
 * Cline 这类只有设置面板的客户端：一行一个字段，各自能复制。它们打的是不分客户端的 `/v1`，
 * 模型名的通道前缀照原样留着——那里前缀就是选路。
 */
export function clineFields(ep: Endpoint, key: string, model: string): Field[] {
  return [
    { label: "API Provider", value: "OpenAI Compatible" },
    { label: "Base URL", value: ep.v1 },
    { label: "API Key", value: key },
    { label: "Model ID", value: model },
  ];
}

/**
 * 一段能贴进 shell 的环境变量。
 *
 * Windows 上给 PowerShell 的写法：`export` 在 PowerShell 里根本不是命令，照抄过去
 * 只会得到一句 "not recognized"，而这几行正是用户最可能整段复制的东西。
 */
export function envLines(
  tool: Tool,
  ep: Endpoint,
  key: string,
  model: string,
  platform: Platform = PLATFORM,
): string[] {
  const pairs: Array<[string, string]> =
    tool === "claude"
      ? [
          ["ANTHROPIC_BASE_URL", clientEndpoint(ep, "claude").root],
          ["ANTHROPIC_AUTH_TOKEN", key],
          ["ANTHROPIC_MODEL", model],
        ]
      : tool === "gemini"
        ? [
            ["GOOGLE_GEMINI_BASE_URL", clientEndpoint(ep, "gemini").root],
            ["GEMINI_API_KEY", key],
            ["GEMINI_MODEL", model],
          ]
        : tool === "qwencode"
          ? [
              ["OPENAI_BASE_URL", clientEndpoint(ep, "qwencode").v1],
              ["OPENAI_API_KEY", key],
              ["OPENAI_MODEL", model],
            ]
          : tool === "droid"
            ? [
                ["ANTHROPIC_BASE_URL", clientEndpoint(ep, "droid").root],
                ["ANTHROPIC_API_KEY", key],
                ["ANTHROPIC_MODEL", model],
              ]
            : tool === "aider"
              ? [
                  ["OPENAI_API_BASE", clientEndpoint(ep, "aider").v1],
                  ["OPENAI_API_KEY", key],
                ]
              : tool === "goose"
                ? [
                    ["GOOSE_PROVIDER", "openai"],
                    ["GOOSE_MODEL", model],
                    ["OPENAI_HOST", clientEndpoint(ep, "goose").root],
                    ["OPENAI_API_KEY", key],
                  ]
                : [
                    ["OPENAI_BASE_URL", ep.v1],
                    ["OPENAI_API_KEY", key],
                  ];
  return pairs.map(([k, v]) =>
    platform === "windows"
      ? `$env:${k} = "${v}"`
      : `export ${k}='${v.replace(/'/g, "'\\''")}'`,
  );
}

// ── SDK / cURL ───────────────────────────────────────────────────────────────

/**
 * 拼一条 curl。两个系统的差别不止换行符：
 *
 * - `curl.exe`：PowerShell 5.1 把 `curl` 别名成 `Invoke-WebRequest`，参数完全不通用。
 *   写全名才绕得过去，而且在 cmd 里也一样能跑。
 * - 反斜杠续行是 POSIX shell 的写法，PowerShell 的续行符是反引号。与其教用户换符号，
 *   不如在 Windows 上直接给一整行——反正是复制粘贴，不是给人读的排版。
 * - JSON body 不能用单引号：PowerShell / cmd 里单引号不阻止解析，双引号又会被外层吃掉，
 *   所以整体用双引号、内部的双引号用反斜杠转义。
 */
function geminiModelPath(model: string): string {
  const trimmed = model.trim() || "gemini-2.5-flash";
  return encodeURI(trimmed).replace(/[?#]/g, encodeURIComponent);
}

function quoteShellHeader(h: string, win: boolean): string {
  if (win) {
    return `"${h.replace(/([\\"`$])/g, (c) => (c === '"' ? '\\"' : c === "\\" ? "\\\\" : `\`${c}`))}"`;
  }
  return `"${h.replace(/([\\"$`])/g, "\\$1")}"`;
}

function curl(p: Protocol, ep: Endpoint, key: string, model: string, platform: Platform): string {
  const win = platform === "windows";
  const geminiUrl = `${ep.root}/v1beta/models/${geminiModelPath(model)}:generateContent`;
  const [url, headers, payload] =
    p === "anthropic"
      ? [
          `${ep.root}/v1/messages`,
          [`x-api-key: ${key}`, "anthropic-version: 2023-06-01", "Content-Type: application/json"],
          JSON.stringify({ model, max_tokens: 1024, messages: [{ role: "user", content: "ping" }] }),
        ]
      : p === "responses"
        ? [
            `${ep.v1}/responses`,
            [`Authorization: Bearer ${key}`, "Content-Type: application/json"],
            JSON.stringify({ model, input: "ping" }),
          ]
        : p === "gemini"
          ? [
              geminiUrl,
              [`x-goog-api-key: ${key}`, "Content-Type: application/json"],
              JSON.stringify({ contents: [{ role: "user", parts: [{ text: "ping" }] }] }),
            ]
          : [
              `${ep.v1}/chat/completions`,
              [`Authorization: Bearer ${key}`, "Content-Type: application/json"],
              JSON.stringify({ model, messages: [{ role: "user", content: "ping" }] }),
            ];

  const body = win
    ? `"${payload.replace(/([\\"`$])/g, (c) => (c === '"' ? '\\"' : c === "\\" ? "\\\\" : `\`${c}`))}"`
    : `'${payload.replace(/'/g, "'\\''")}'`;
  const parts = [
    `${win ? "curl.exe" : "curl"} -sS ${url}`,
    ...headers.map((h) => `-H ${quoteShellHeader(h, win)}`),
    `-d ${body}`,
  ];
  return win ? parts.join(" ") : parts.join(" \\\n  ");
}

function python(p: Protocol, ep: Endpoint, key: string, model: string): string {
  const q = JSON.stringify;
  if (p === "anthropic") {
    return [
      "import anthropic",
      "",
      `client = anthropic.Anthropic(api_key=${q(key)}, base_url=${q(ep.root)})`,
      "r = client.messages.create(",
      `    model=${q(model)}, max_tokens=1024,`,
      '    messages=[{"role": "user", "content": "ping"}],',
      ")",
      "print(r.content[0].text)",
    ].join("\n");
  }
  if (p === "responses") {
    return [
      "from openai import OpenAI",
      "",
      `client = OpenAI(base_url=${q(ep.v1)}, api_key=${q(key)})`,
      `r = client.responses.create(model=${q(model)}, input="ping")`,
      "print(r.output_text)",
    ].join("\n");
  }
  if (p === "gemini") {
    const geminiUrl = `${ep.root}/v1beta/models/${geminiModelPath(model)}:generateContent`;
    return [
      "import json, urllib.request",
      "",
      `url = ${q(geminiUrl)}`,
      'data = json.dumps({"contents": [{"role": "user", "parts": [{"text": "ping"}]}]}).encode()',
      "req = urllib.request.Request(",
      "    url,",
      "    data=data,",
      `    headers={"x-goog-api-key": ${q(key)}, "Content-Type": "application/json"},`,
      ")",
      "with urllib.request.urlopen(req) as resp:",
      "    r = json.loads(resp.read().decode())",
      'print(r["candidates"][0]["content"]["parts"][0]["text"])',
    ].join("\n");
  }
  return [
    "from openai import OpenAI",
    "",
    `client = OpenAI(base_url=${q(ep.v1)}, api_key=${q(key)})`,
    "r = client.chat.completions.create(",
    `    model=${q(model)},`,
    '    messages=[{"role": "user", "content": "ping"}],',
    ")",
    "print(r.choices[0].message.content)",
  ].join("\n");
}

function js(p: Protocol, ep: Endpoint, key: string, model: string): string {
  const q = JSON.stringify;
  if (p === "anthropic") {
    return [
      'import Anthropic from "@anthropic-ai/sdk";',
      "",
      `const client = new Anthropic({ apiKey: ${q(key)}, baseURL: ${q(ep.root)} });`,
      "const r = await client.messages.create({",
      `  model: ${q(model)}, max_tokens: 1024,`,
      '  messages: [{ role: "user", content: "ping" }],',
      "});",
      "console.log(r.content[0].text);",
    ].join("\n");
  }
  if (p === "responses") {
    return [
      'import OpenAI from "openai";',
      "",
      `const client = new OpenAI({ baseURL: ${q(ep.v1)}, apiKey: ${q(key)} });`,
      `const r = await client.responses.create({ model: ${q(model)}, input: "ping" });`,
      "console.log(r.output_text);",
    ].join("\n");
  }
  if (p === "gemini") {
    const geminiUrl = `${ep.root}/v1beta/models/${geminiModelPath(model)}:generateContent`;
    return [
      `const res = await fetch(${q(geminiUrl)}, {`,
      '  method: "POST",',
      "  headers: {",
      `    "x-goog-api-key": ${q(key)},`,
      '    "Content-Type": "application/json",',
      "  },",
      "  body: JSON.stringify({",
      '    contents: [{ role: "user", parts: [{ text: "ping" }] }],',
      "  }),",
      "});",
      "const r = await res.json();",
      "console.log(r.candidates[0].content.parts[0].text);",
    ].join("\n");
  }
  return [
    'import OpenAI from "openai";',
    "",
    `const client = new OpenAI({ baseURL: ${q(ep.v1)}, apiKey: ${q(key)} });`,
    "const r = await client.chat.completions.create({",
    `  model: ${q(model)},`,
    '  messages: [{ role: "user", content: "ping" }],',
    "});",
    "console.log(r.choices[0].message.content);",
  ].join("\n");
}

/**
 * SDK / cURL 打的是不分客户端的 `/v1`：那里模型名的通道前缀就是选路本身
 * （`chatgpt/gpt-5.4` 走 ChatGPT，裸名走默认通道），所以照原样写，不剥。
 */
export function sdkSnippet(
  lang: Lang,
  p: Protocol,
  ep: Endpoint,
  key: string,
  model: string,
  platform: Platform = PLATFORM,
): string {
  if (lang === "python") return python(p, ep, key, model);
  if (lang === "js") return js(p, ep, key, model);
  return curl(p, ep, key, model, platform);
}

export const LANG_LABEL: Record<Lang, string> = { curl: "cURL", python: "Python", js: "JavaScript" };

/** 代码块上那行小标题：命令片段是给哪个 shell 的。 */
export function shellLabel(platform: Platform = PLATFORM): string {
  return platform === "windows" ? "powershell" : "shell";
}

/**
 * 访问口令还没显示出来时配置里摆的占位：占着口令的位置，又一眼看出不是口令。
 * 只说点哪个键，不说「上面」「右边」——同一份配置在宽窗、窄窗里摆的位置不一样。
 */
export const KEY_PLACEHOLDER = "<点「显示口令」查看>";
