import { describe, expect, it } from "vitest";
import {
  authHeaderLabel,
  cleanModels,
  formatLabel,
  formatPath,
  hostOf,
  primaryModel,
  providerBucket,
  providerHealth,
  providerMatches,
  splitModels,
  type ProviderPingResult,
} from "./keyModel";

describe("provider model lists", () => {
  it("dedupes case-insensitively, drops [1m] and blanks, keeps order", () => {
    expect(cleanModels([" deepseek-v4-pro[1m] ", "deepseek-v4-flash", "DeepSeek-V4-Pro", "", "has space"])).toEqual([
      "deepseek-v4-pro",
      "deepseek-v4-flash",
    ]);
  });

  it("splits pasted lists on commas, spaces and newlines", () => {
    expect(splitModels("a, b\nc；a")).toEqual(["a", "b", "c"]);
  });

  it("uses the first model as the one to connect with", () => {
    expect(primaryModel({ models: ["x", "y"] })).toBe("x");
    expect(primaryModel({ models: [] })).toBe("");
  });

  it("labels formats, their paths and where the key goes", () => {
    expect(formatLabel("openai_chat")).toBe("OpenAI Chat");
    expect(formatLabel("bailian_coding")).toBe("百炼 Coding Plan");
    expect(formatLabel("opencode_zen")).toBe("OpenCode Zen");
    expect(formatPath("anthropic")).toBe("/v1/messages");
    expect(formatPath("openai_responses")).toBe("/responses");
    expect(formatPath("bailian_coding")).toBe("/v1/chat/completions");
    expect(formatPath("opencode_zen")).toBe("/zen/v1/chat/completions");
    expect(authHeaderLabel("anthropic", "api_key")).toBe("x-api-key");
    expect(authHeaderLabel("anthropic", "auth_token")).toBe("Authorization: Bearer");
    expect(authHeaderLabel("bailian_coding", "auth_token")).toBe("Bearer (sk-sp-* + Coding UA)");
    expect(authHeaderLabel("opencode_zen", "auth_token")).toBe("Bearer (oc_sk_* / public)");
    // OpenAI 兼容的两种只认 Bearer：表单里存着的 authField 对它们不起作用。
    expect(authHeaderLabel("openai_chat", "api_key")).toBe("Authorization: Bearer");
  });

  it("shows only the host on cards and survives a bad URL", () => {
    expect(hostOf("https://api.deepseek.com/anthropic")).toBe("api.deepseek.com");
    expect(hostOf("not a url")).toBe("not a url");
  });
});

const ok: ProviderPingResult = { ok: true, r: { text: "pong", model: "m", durationMs: 820 }, at: 1 };
const failed: ProviderPingResult = { ok: false, error: "上游 403", at: 1 };

describe("provider lane health", () => {
  it("only flags the states that are news", () => {
    expect(providerHealth(null)).toBeNull();
    expect(providerHealth({ kind: "ready" })).toBeNull();
    expect(providerHealth({ kind: "current" })).toEqual({ tone: "ok", text: "正在用" });
    expect(providerHealth({ kind: "cooled", models: ["a", "b"], secsLeft: 30 })).toEqual({ tone: "warn", text: "a、b 冷却中" });
    expect(providerHealth({ kind: "exhausted", reason: "额度用尽", retryInSecs: 121 })).toEqual({ tone: "bad", text: "额度用尽 · 3 分钟后重试" });
    expect(providerHealth({ kind: "exhausted", reason: "403", retryInSecs: 0 })).toEqual({ tone: "bad", text: "403 · 1 分钟后重试" });
    expect(providerHealth({ kind: "quota_line" })).toEqual({ tone: "bad", text: "额度到线" });
  });
});

describe("provider toolbar buckets / search", () => {
  it("splits every provider into exactly one bucket, paused first", () => {
    expect(providerBucket({ enabled: true }, null, undefined)).toBe("ok");
    expect(providerBucket({ enabled: true }, { kind: "current" }, ok)).toBe("ok");
    // 冷却只是某几个模型歇一会儿，不算要人动手。
    expect(providerBucket({ enabled: true }, { kind: "cooled", models: ["a"], secsLeft: 5 }, undefined)).toBe("ok");
    expect(providerBucket({ enabled: true }, null, failed)).toBe("attention");
    expect(providerBucket({ enabled: true }, { kind: "exhausted", reason: "r", retryInSecs: 60 }, ok)).toBe("attention");
    expect(providerBucket({ enabled: true }, { kind: "quota_line" }, undefined)).toBe("attention");
    expect(providerBucket({ enabled: false }, null, failed)).toBe("paused");
  });

  it("searches name, address and model ids", () => {
    const p = { name: "DeepSeek", baseUrl: "https://api.deepseek.com/anthropic", models: ["deepseek-v4-pro", "kimi-k3"] };
    expect(providerMatches(p, "")).toBe(true);
    expect(providerMatches(p, "deep")).toBe(true);
    expect(providerMatches(p, "API.DEEPSEEK")).toBe(true);
    expect(providerMatches(p, "kimi")).toBe(true);
    expect(providerMatches(p, "glm")).toBe(false);
  });
});
