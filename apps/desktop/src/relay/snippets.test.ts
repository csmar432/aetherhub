/**
 * 配置生成器是用户会**逐字照抄**的东西，这里钉住几条抄错就跑不起来的规则。
 */
import { describe, expect, it } from "vitest";
import type { LocalChannel } from "../gateway/channels";
import {
  aiderConfigYaml,
  CLAUDE_ALIASES,
  claudeSettings,
  clientEndpoint,
  clientModelId,
  roleModel,
  clineFields,
  codexToml,
  continueYaml,
  droidSettingsJson,
  endpointOf,
  envLines,
  geminiEnv,
  geminiSettingsJson,
  gooseConfigYaml,
  gooseEnv,
  grokToml,
  KEY_PLACEHOLDER,
  opencodeJson,
  piModelsJson,
  piSettingsJson,
  protocolBase,
  qwencodeEnv,
  qwencodeSettingsJson,
  sdkSnippet,
  shellLabel,
  toolMeta,
  toolWhere,
} from "./snippets";

const LOCAL = endpointOf("http://127.0.0.1:8787");
const CLOUD = endpointOf("https://relay.example.com/v1");

describe("endpointOf", () => {
  it("normalises trailing slashes and a stray /v1", () => {
    expect(CLOUD).toEqual({ root: "https://relay.example.com", v1: "https://relay.example.com/v1" });
    expect(endpointOf("http://127.0.0.1:8787/")).toEqual({ root: "http://127.0.0.1:8787", v1: "http://127.0.0.1:8787/v1" });
  });

  it("Anthropic takes the root, OpenAI-style protocols take /v1, Gemini takes /v1beta", () => {
    expect(protocolBase("anthropic", LOCAL)).toBe("http://127.0.0.1:8787");
    expect(protocolBase("openai", LOCAL)).toBe("http://127.0.0.1:8787/v1");
    expect(protocolBase("responses", CLOUD)).toBe("https://relay.example.com/v1");
    expect(protocolBase("gemini", LOCAL)).toBe("http://127.0.0.1:8787/v1beta");
    expect(endpointOf("https://relay.example.com/v1beta/")).toEqual({
      root: "https://relay.example.com",
      v1: "https://relay.example.com/v1",
    });
  });
});

describe("Claude Code settings", () => {
  it("points at its own client scope and writes stable role aliases with real display names", () => {
    const env = JSON.parse(
      claudeSettings(LOCAL, "sk-x", { model: "cursor/claude-sonnet-5", opus: "cursor/claude-opus-5", haiku: "zcode/glm-4.7" }),
    ).env as Record<string, string>;
    expect(env.ANTHROPIC_BASE_URL).toBe("http://127.0.0.1:8787/client/claude");
    expect(env.ANTHROPIC_AUTH_TOKEN).toBe("sk-x");
    expect(env.ANTHROPIC_MODEL).toBeUndefined();
    expect(env.ANTHROPIC_DEFAULT_SONNET_MODEL).toBe(CLAUDE_ALIASES.sonnet);
    expect(env.ANTHROPIC_DEFAULT_OPUS_MODEL).toBe(CLAUDE_ALIASES.opus);
    expect(env.ANTHROPIC_DEFAULT_HAIKU_MODEL).toBe(CLAUDE_ALIASES.haiku);
    expect(env.ANTHROPIC_SMALL_FAST_MODEL).toBe(CLAUDE_ALIASES.haiku);
    expect(env.ANTHROPIC_DEFAULT_SONNET_MODEL_NAME).toBe("cursor/claude-sonnet-5");
    expect(env.ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME).toBe("zcode/glm-4.7");
    // Fable 没配：跟 Opus。
    expect(env.ANTHROPIC_DEFAULT_FABLE_MODEL_NAME).toBe("cursor/claude-opus-5");
    expect(env.CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC).toBe("1");
  });

  it("marks lowercase [1m] context on every role but Haiku", () => {
    const env = JSON.parse(claudeSettings(LOCAL, "k", { model: "cursor/claude-sonnet-5", context1m: true })).env as Record<string, string>;
    expect(env.ANTHROPIC_DEFAULT_SONNET_MODEL).toBe(`${CLAUDE_ALIASES.sonnet}[1m]`);
    expect(env.ANTHROPIC_DEFAULT_OPUS_MODEL).toBe(`${CLAUDE_ALIASES.opus}[1m]`);
    expect(env.ANTHROPIC_DEFAULT_FABLE_MODEL).toBe(`${CLAUDE_ALIASES.fable}[1m]`);
    expect(env.ANTHROPIC_DEFAULT_HAIKU_MODEL).toBe(CLAUDE_ALIASES.haiku);
  });

  it("follows the same role fallback as the gateway", () => {
    const route = { model: "a/x", opus: " ", fable: null };
    expect(roleModel(route, "opus")).toBe("a/x");
    expect(roleModel({ ...route, opus: "b/y" }, "fable")).toBe("b/y");
  });
});

describe("Codex config", () => {
  it("inlines the key and refuses ChatGPT auth", () => {
    const toml = codexToml(LOCAL, "nx-local-1", "gpt-5.6-sol");
    expect(toml).toContain('base_url = "http://127.0.0.1:8787/v1"');
    expect(toml).toContain('wire_api = "responses"');
    expect(toml).toContain("requires_openai_auth = false");
    expect(toml).toContain('experimental_bearer_token = "nx-local-1"');
    expect(toml).toContain('model = "gpt-5.6-sol"');
  });

  it("strips the channel prefix Codex would reject", () => {
    expect(clientModelId("chatgpt/gpt-5.4")).toBe("gpt-5.4");
    expect(clientModelId("chatgpt/gpt-6-astra")).toBe("gpt-6-astra");
    expect(codexToml(LOCAL, "k", "chatgpt/gpt-5.4")).toContain('model = "gpt-5.4"');
    expect(codexToml(LOCAL, "k", "chatgpt/gpt-5.4")).not.toContain("chatgpt/");
  });

  it("strips every channel prefix but keeps slashes that belong to the model", () => {
    expect(clientModelId("provider/deepseek-v4-pro")).toBe("deepseek-v4-pro");
    expect(clientModelId("qoder/Qwen3.8-Max")).toBe("Qwen3.8-Max");
    expect(clientModelId("codex/gpt-5.5")).toBe("gpt-5.5");
    expect(clientModelId("anthropic/claude-sonnet")).toBe("anthropic/claude-sonnet");
  });

  it("keeps the channel prefix for clients that hit the unscoped /v1", () => {
    expect(clineFields(LOCAL, "k", "chatgpt/gpt-5.4")[3]!.value).toBe("chatgpt/gpt-5.4");
    expect(sdkSnippet("curl", "openai", LOCAL, "k", "provider/deepseek-v4-pro", "macos")).toContain('"model":"provider/deepseek-v4-pro"');
  });

  it("points at the codex client scope", () => {
    expect(codexToml(clientEndpoint(LOCAL, "codex"), "k", "gpt-5.4")).toContain('base_url = "http://127.0.0.1:8787/client/codex/v1"');
  });
});


/**
 * 这几条盯的是同一件事：Windows 用户复制走的东西，在 PowerShell 里能原样跑。
 * bash 语法贴进 PowerShell 不会「大致能用」，是直接报错。
 */
describe("Windows 上的配置与命令", () => {
  it("环境变量用 PowerShell 的写法，POSIX 用单引号防 zsh 通配符展开", () => {
    expect(envLines("claude", CLOUD, "sk-x", "claude-sonnet-4-6[1m]", "windows")).toEqual([
      '$env:ANTHROPIC_BASE_URL = "https://relay.example.com/client/claude"',
      '$env:ANTHROPIC_AUTH_TOKEN = "sk-x"',
      '$env:ANTHROPIC_MODEL = "claude-sonnet-4-6[1m]"',
    ]);
    expect(envLines("claude", CLOUD, "a'b", "claude-sonnet-4-6[1m]", "macos")).toEqual([
      "export ANTHROPIC_BASE_URL='https://relay.example.com/client/claude'",
      "export ANTHROPIC_AUTH_TOKEN='a'\\''b'",
      "export ANTHROPIC_MODEL='claude-sonnet-4-6[1m]'",
    ]);
  });

  it("配置文件路径写成 %USERPROFILE% 形式", () => {
    expect(toolWhere(toolMeta("claude"), "windows")).toBe("%USERPROFILE%\\.claude\\settings.json");
    expect(toolWhere(toolMeta("codex"), "windows")).toBe("%USERPROFILE%\\.codex\\config.toml");
    expect(toolWhere(toolMeta("claude"), "macos")).toBe("~/.claude/settings.json");
    // 没有配置文件的工具返回简洁的位置名。
    expect(toolWhere(toolMeta("cline"), "windows")).toBe("API Provider");
  });

  it("curl 用 curl.exe、单行、双引号包 JSON", () => {
    const cmd = sdkSnippet("curl", "openai", CLOUD, "k", "m", "windows");
    // PowerShell 5.1 把 curl 别名成 Invoke-WebRequest，必须写全名绕开。
    expect(cmd.startsWith("curl.exe ")).toBe(true);
    // 反斜杠续行是 POSIX 的写法，PowerShell 不认。
    expect(cmd).not.toContain("\\\n");
    expect(cmd.split("\n")).toHaveLength(1);
    // 单引号在 PowerShell / cmd 里包不住 JSON。
    expect(cmd).not.toContain("-d '");
    expect(cmd).toContain('-d "{\\"model\\":\\"m\\"');
    expect(cmd).toContain("https://relay.example.com/v1/chat/completions");
  });

  it("POSIX 那份保持多行续行不变", () => {
    const cmd = sdkSnippet("curl", "anthropic", CLOUD, "k", "m", "macos");
    expect(cmd).toContain(" \\\n");
    expect(cmd).toContain("-d '{");
    expect(cmd.startsWith("curl -sS ")).toBe(true);
  });

  it("代码块标题说明这是给哪个 shell 的", () => {
    expect(shellLabel("windows")).toBe("powershell");
    expect(shellLabel("macos")).toBe("shell");
  });
});

describe("SDK snippets", () => {
  it("use the right base per protocol in every language", () => {
    expect(sdkSnippet("curl", "anthropic", CLOUD, "k", "m")).toContain("https://relay.example.com/v1/messages");
    expect(sdkSnippet("python", "openai", LOCAL, "k", "m")).toContain('base_url="http://127.0.0.1:8787/v1"');
    expect(sdkSnippet("js", "responses", CLOUD, "k", "m")).toContain('baseURL: "https://relay.example.com/v1"');
    expect(sdkSnippet("js", "anthropic", LOCAL, "k", "m")).toContain('baseURL: "http://127.0.0.1:8787"');
  });

  it("Cline gets four copyable fields", () => {
    expect(clineFields(LOCAL, "k", "m").map((f) => f.label)).toEqual(["API Provider", "Base URL", "API Key", "Model ID"]);
  });

  it("strips custom channel prefixes, qwen-code/iflow aliases, and mesh/<peer>/", () => {
    const customChannel = {
      id: "team-openai",
      label: "Team OpenAI",
      vendor: "openai",
      platform: "provider",
      members: [],
      isDefault: false,
      unavailableReason: null,
      ready: true,
      mediaReady: false,
      lane: { current: null, candidates: [], missing: [], available: [] },
      chatModels: [],
      imageModels: [],
      videoModels: [],
      prefixes: ["team-openai/"],
    } as LocalChannel;
    expect(clientModelId("team-openai/gpt-5", [customChannel])).toBe("gpt-5");
    expect(clientModelId("qwen-code/qwen3-coder-plus")).toBe("qwen3-coder-plus");
    expect(clientModelId("iflow/qwen3-coder")).toBe("qwen3-coder");
    expect(clientModelId("mesh/mac-studio/gpt-6.2-sol")).toBe("gpt-6.2-sol");
    expect(clientModelId("mesh/mac-studio/anthropic/claude-3.5-sonnet")).toBe("anthropic/claude-3.5-sonnet");
  });

  it("generates Gemini v1beta snippets with generateContent and x-goog-api-key across all langs", () => {
    const c = sdkSnippet("curl", "gemini", LOCAL, "sk_test_123", "gemini-2.5-flash", "macos");
    expect(c).toContain("http://127.0.0.1:8787/v1beta/models/gemini-2.5-flash:generateContent");
    expect(c).toContain("x-goog-api-key: sk_test_123");
    const cWin = sdkSnippet("curl", "gemini", LOCAL, "sk_test_123", "qwen-code/qwen3-coder-plus", "windows");
    expect(cWin.startsWith("curl.exe ")).toBe(true);
    expect(cWin).toContain("http://127.0.0.1:8787/v1beta/models/qwen-code/qwen3-coder-plus:generateContent");
    expect(cWin).toContain('-H "x-goog-api-key: sk_test_123"');
    const py = sdkSnippet("python", "gemini", CLOUD, "sk_test_123", "gemini-2.5-pro");
    expect(py).toContain("https://relay.example.com/v1beta/models/gemini-2.5-pro:generateContent");
    expect(py).toContain('"x-goog-api-key": "sk_test_123"');
    const jsCode = sdkSnippet("js", "gemini", CLOUD, "sk_test_123", "gemini-2.5-flash");
    expect(jsCode).toContain("https://relay.example.com/v1beta/models/gemini-2.5-flash:generateContent");
    expect(jsCode).toContain('"x-goog-api-key": "sk_test_123"');
  });

  it("falls back to gemini-2.5-flash on whitespace-only model and escapes special chars in Gemini v1beta snippets", () => {
    for (const lang of ["curl", "python", "js"] as const) {
      const code = sdkSnippet(lang, "gemini", LOCAL, 'sk_"test$1', "   ", "macos");
      expect(code).toContain("/v1beta/models/gemini-2.5-flash:generateContent");
      expect(code).not.toContain("/v1beta/models/:generateContent");
    }
    const posix = sdkSnippet("curl", "gemini", LOCAL, 'sk_"test$1', "gemini 2.5?x=1", "macos");
    expect(posix).toContain("/v1beta/models/gemini%202.5%3Fx=1:generateContent");
    expect(posix).toContain('-H "x-goog-api-key: sk_\\"test\\$1"');
    const pyEsc = sdkSnippet("python", "gemini", CLOUD, 'sk_"test\\1', 'm"1');
    expect(pyEsc).toContain('"x-goog-api-key": "sk_\\"test\\\\1"');
    expect(pyEsc).toContain("/v1beta/models/m%221:generateContent");
    const jsEsc = sdkSnippet("js", "gemini", CLOUD, 'sk_"test\\1', "m#tag");
    expect(jsEsc).toContain('"x-goog-api-key": "sk_\\"test\\\\1"');
    expect(jsEsc).toContain("/v1beta/models/m%23tag:generateContent");
  });

  it("generates Gemini CLI and Qwen Code settings, .env, and envLines", () => {
    expect(toolMeta("gemini").configRel).toBe(".gemini/settings.json");
    expect(toolMeta("qwencode").configRel).toBe(".qwen/settings.json");
    expect(JSON.parse(geminiSettingsJson())).toEqual({
      security: { auth: { selectedType: "gemini-api-key" } },
    });
    expect(geminiEnv(LOCAL, "sk_test_123", "antigravity/gemini-2.5-pro")).toBe(
      "GOOGLE_GEMINI_BASE_URL=http://127.0.0.1:8787/client/gemini\nGEMINI_API_KEY=sk_test_123\nGEMINI_MODEL=gemini-2.5-pro",
    );
    expect(JSON.parse(qwencodeSettingsJson(LOCAL, "qwen-code/qwen3-coder-plus"))).toEqual({
      security: { auth: { selectedType: "openai" } },
      model: { name: "qwen3-coder-plus" },
      modelProviders: {
        openai: [
          {
            id: "qwen3-coder-plus",
            name: "qwen3-coder-plus",
            baseUrl: "http://127.0.0.1:8787/client/qwencode/v1",
            envKey: "OPENAI_API_KEY",
          },
        ],
      },
    });
    expect(JSON.parse(qwencodeSettingsJson(clientEndpoint(LOCAL, "qwencode"), "qwen3-coder-plus"))).toEqual(
      JSON.parse(qwencodeSettingsJson(LOCAL, "qwen-code/qwen3-coder-plus")),
    );
    expect(qwencodeEnv(LOCAL, "sk_test_123", "qwen-code/qwen3-coder-plus")).toBe(
      "OPENAI_BASE_URL=http://127.0.0.1:8787/client/qwencode/v1\nOPENAI_API_KEY=sk_test_123\nOPENAI_MODEL=qwen3-coder-plus",
    );
    expect(envLines("gemini", LOCAL, "sk_test_123", "gemini-2.5-flash", "macos")).toEqual([
      "export GOOGLE_GEMINI_BASE_URL='http://127.0.0.1:8787/client/gemini'",
      "export GEMINI_API_KEY='sk_test_123'",
      "export GEMINI_MODEL='gemini-2.5-flash'",
    ]);
    expect(envLines("gemini", LOCAL, "sk_test_123", "gemini-2.5-flash", "windows")).toEqual([
      '$env:GOOGLE_GEMINI_BASE_URL = "http://127.0.0.1:8787/client/gemini"',
      '$env:GEMINI_API_KEY = "sk_test_123"',
      '$env:GEMINI_MODEL = "gemini-2.5-flash"',
    ]);
    expect(envLines("qwencode", LOCAL, "sk_test_123", "qwen3-coder-plus", "macos")).toEqual([
      "export OPENAI_BASE_URL='http://127.0.0.1:8787/client/qwencode/v1'",
      "export OPENAI_API_KEY='sk_test_123'",
      "export OPENAI_MODEL='qwen3-coder-plus'",
    ]);
    expect(envLines("qwencode", LOCAL, "sk_test_123", "qwen3-coder-plus", "windows")).toEqual([
      '$env:OPENAI_BASE_URL = "http://127.0.0.1:8787/client/qwencode/v1"',
      '$env:OPENAI_API_KEY = "sk_test_123"',
      '$env:OPENAI_MODEL = "qwen3-coder-plus"',
    ]);
  });

  it("generates Droid, Aider, Goose, and Continue snippets and envLines", () => {
    expect(toolMeta("droid").configRel).toBe(".factory/settings.json");
    expect(toolMeta("aider").configRel).toBe(".aider.conf.yml");
    expect(toolMeta("goose").configRel).toBe(".config/goose/config.yaml");

    expect(JSON.parse(droidSettingsJson(LOCAL, "tok_test_1", "claude/claude-sonnet-5"))).toEqual({
      customModels: [
        {
          displayName: "AetherHub (claude-sonnet-5)",
          model: "claude-sonnet-5",
          baseUrl: "http://127.0.0.1:8787/client/droid",
          apiKey: "tok_test_1",
          provider: "anthropic",
          maxOutputTokens: 65536,
        },
      ],
    });

    expect(aiderConfigYaml(LOCAL, "tok_test_1", "bailian-coding/qwen3-coder-plus")).toBe(
      [
        "model: openai/qwen3-coder-plus",
        'openai-api-base: "http://127.0.0.1:8787/client/aider/v1"',
        "openai-api-key: tok_test_1",
      ].join("\n"),
    );

    expect(gooseConfigYaml(LOCAL, "opencode-zen/deepseek-v4-flash-free")).toBe(
      [
        "GOOSE_PROVIDER: openai",
        "GOOSE_MODEL: deepseek-v4-flash-free",
        'OPENAI_HOST: "http://127.0.0.1:8787/client/goose"',
        "OPENAI_BASE_PATH: v1/chat/completions",
      ].join("\n"),
    );
    expect(gooseEnv("tok_test_1")).toBe("OPENAI_API_KEY=tok_test_1");

    const cont = continueYaml(LOCAL, "oc_test_1", "opencode-zen/deepseek-v4-flash-free");
    expect(cont).toContain("name: AetherHub");
    expect(cont).toContain("provider: openai");
    expect(cont).toContain("model: opencode-zen/deepseek-v4-flash-free");
    expect(cont).toContain('apiBase: "http://127.0.0.1:8787/v1"');
    expect(cont).toContain("apiKey: oc_test_1");

    expect(envLines("droid", LOCAL, "tok_test_1", "claude-sonnet-5", "macos")).toEqual([
      "export ANTHROPIC_BASE_URL='http://127.0.0.1:8787/client/droid'",
      "export ANTHROPIC_API_KEY='tok_test_1'",
      "export ANTHROPIC_MODEL='claude-sonnet-5'",
    ]);
    expect(envLines("aider", LOCAL, "tok_test_1", "qwen3-coder-plus", "macos")).toEqual([
      "export OPENAI_API_BASE='http://127.0.0.1:8787/client/aider/v1'",
      "export OPENAI_API_KEY='tok_test_1'",
    ]);
    expect(envLines("goose", LOCAL, "tok_test_1", "deepseek-v4-flash-free", "macos")).toEqual([
      "export GOOSE_PROVIDER='openai'",
      "export GOOSE_MODEL='deepseek-v4-flash-free'",
      "export OPENAI_HOST='http://127.0.0.1:8787/client/goose'",
      "export OPENAI_API_KEY='tok_test_1'",
    ]);
  });

  it("handles Windows paths/envLines, prefix normalization, and YAML quoting for Droid/Aider/Goose/Continue", () => {
    expect(toolWhere(toolMeta("droid"), "windows")).toBe("%USERPROFILE%\\.factory\\settings.json");
    expect(toolWhere(toolMeta("aider"), "windows")).toBe("%USERPROFILE%\\.aider.conf.yml");
    expect(toolWhere(toolMeta("goose"), "windows")).toBe("%USERPROFILE%\\.config\\goose\\config.yaml");

    expect(envLines("droid", LOCAL, "sk-sp-test1", "claude-sonnet-5", "windows")).toEqual([
      '$env:ANTHROPIC_BASE_URL = "http://127.0.0.1:8787/client/droid"',
      '$env:ANTHROPIC_API_KEY = "sk-sp-test1"',
      '$env:ANTHROPIC_MODEL = "claude-sonnet-5"',
    ]);
    expect(envLines("aider", LOCAL, "sk-sp-test1", "qwen3-coder-plus", "windows")).toEqual([
      '$env:OPENAI_API_BASE = "http://127.0.0.1:8787/client/aider/v1"',
      '$env:OPENAI_API_KEY = "sk-sp-test1"',
    ]);
    expect(envLines("goose", LOCAL, "oc_test_1", "deepseek-v4-flash-free", "windows")).toEqual([
      '$env:GOOSE_PROVIDER = "openai"',
      '$env:GOOSE_MODEL = "deepseek-v4-flash-free"',
      '$env:OPENAI_HOST = "http://127.0.0.1:8787/client/goose"',
      '$env:OPENAI_API_KEY = "oc_test_1"',
    ]);

    // Already-scoped endpoints must not double up `/client/<tool>`.
    expect(JSON.parse(droidSettingsJson(clientEndpoint(LOCAL, "droid"), "tok_test_1", "claude-sonnet-5")).customModels[0].baseUrl).toBe(
      "http://127.0.0.1:8787/client/droid",
    );
    expect(gooseConfigYaml(clientEndpoint(LOCAL, "goose"), "opencode-zen/deepseek-v4-flash-free")).toContain(
      'OPENAI_HOST: "http://127.0.0.1:8787/client/goose"',
    );

    // Aider avoids double `openai/openai/` and safely quotes YAML-special values.
    expect(aiderConfigYaml(LOCAL, "tok:1 #comment", "openai/gpt-5.4")).toBe(
      [
        "model: openai/gpt-5.4",
        'openai-api-base: "http://127.0.0.1:8787/client/aider/v1"',
        'openai-api-key: "tok:1 #comment"',
      ].join("\n"),
    );

    // Continue preserves channel prefix, quotes special chars, and falls back to `auto`.
    const bailianCont = continueYaml(LOCAL, "sk-sp:test #1", "bailian-coding/qwen3-coder-plus");
    expect(bailianCont).toContain("model: bailian-coding/qwen3-coder-plus");
    expect(bailianCont).toContain('name: "AetherHub (bailian-coding/qwen3-coder-plus)"');
    expect(bailianCont).toContain('apiKey: "sk-sp:test #1"');
    const blankCont = continueYaml(CLOUD, "oc_test_1", "   ");
    expect(blankCont).toContain("model: auto");
    expect(blankCont).toContain('apiBase: "https://relay.example.com/v1"');
  });
});

describe("OpenCode / Grok CLI / Pi", () => {
  it("registers a dedicated nexus provider for OpenCode without hijacking openai", () => {
    const json = JSON.parse(opencodeJson(CLOUD, "nx-1", "cursor/claude-sonnet-5"));
    expect(json.$schema).toBe("https://opencode.ai/config.json");
    expect(json.provider.openai).toBeUndefined();
    expect(json.provider.nexus).toEqual({
      npm: "@ai-sdk/openai-compatible",
      name: "AetherHub",
      options: {
        baseURL: "https://relay.example.com/v1",
        apiKey: "nx-1",
      },
      models: {
        "claude-sonnet-5": {
          name: "claude-sonnet-5",
          tool_call: true,
          reasoning: true,
          attachment: true,
          limit: {
            context: 200000,
            output: 32000,
          },
        },
      },
    });
    expect(json.model).toBe("nexus/claude-sonnet-5");
  });

  it("enriches Pi models.json with vision, reasoning, and token limits", () => {
    const models = JSON.parse(piModelsJson(LOCAL, "!nx-$1", "cursor/claude-sonnet-5"));
    expect(models.providers.nexus.apiKey).toBe("$!nx-$$1");
    expect(models.providers.nexus.models).toEqual([
      {
        id: "claude-sonnet-5",
        reasoning: true,
        input: ["text", "image"],
        contextWindow: 200000,
        maxTokens: 32000,
      },
    ]);
    expect(JSON.parse(piSettingsJson("cursor/claude-sonnet-5"))).toEqual({
      defaultProvider: "nexus",
      defaultModel: "claude-sonnet-5",
    });
  });

  it("writes a named Responses model for Grok CLI", () => {
    const toml = grokToml(LOCAL, "nx-local-1", "grok-4.5");
    expect(toml).toContain('default = "grok"');
    expect(toml).toContain("[model.grok]");
    expect(toml).toContain('model = "grok-4.5"');
    expect(toml).toContain('base_url = "http://127.0.0.1:8787/v1"');
    expect(toml).toContain('api_key = "nx-local-1"');
    expect(toml).toContain('api_backend = "responses"');
  });
});

describe("口令占位", () => {
  it("只说点哪个键：不指方向，也不叫钥匙", () => {
    expect(KEY_PLACEHOLDER).toContain("显示口令");
    expect(KEY_PLACEHOLDER).not.toMatch(/钥匙|上面|下面|左边|右边/);
  });

  it("占位原样落进配置，一眼看出还没填真口令", () => {
    expect(codexToml(LOCAL, KEY_PLACEHOLDER, "m")).toContain(`experimental_bearer_token = "${KEY_PLACEHOLDER}"`);
    expect(clineFields(LOCAL, KEY_PLACEHOLDER, "m")[2]!.value).toBe(KEY_PLACEHOLDER);
  });
});
