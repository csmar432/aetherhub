import { describe, expect, it } from "vitest";
import type { LocalModel } from "../ipc/models";
import {
  ALL_SOURCES,
  filterCards,
  formatModelName,
  groupLocal,
  modalityRail,
  sourceModels,
  sourceRail,
  VENDOR_ORDER,
  vendorLabel,
  vendorRail,
  type SourceInput,
} from "./models";

const local = (over: Partial<LocalModel> & { id: string }): LocalModel => ({
  vendor: "anthropic",
  vendorLabel: "Anthropic",
  series: over.id,
  variant: "standard",
  aliases: [],
  note: null,
  ...over,
});

const LOCAL: LocalModel[] = [
  local({ id: "auto", vendor: "cursor", vendorLabel: "Cursor", aliases: ["haiku", "gpt-4o-mini"], note: "让 Cursor 挑" }),
  local({ id: "claude-sonnet-5", aliases: ["claude-3-5-sonnet", "claude-sonnet-4"] }),
  local({ id: "claude-opus-5" }),
  local({ id: "claude-opus-5-thinking-max-fast", series: "claude-opus-5", variant: "thinking-max-fast" }),
  local({ id: "gpt-5.6-sol", vendor: "openai", vendorLabel: "OpenAI", aliases: ["gpt-4o", "gpt-5"] }),
  local({ id: "gpt-image-1", vendor: "openai", vendorLabel: "OpenAI", modality: "image" }),
];

const ALL = { query: "", vendor: "all", modality: "all" } as const;

describe("groupLocal", () => {
  it("folds reasoning tiers into one card and titles single-tier cards by their real id", () => {
    const groups = groupLocal(LOCAL);
    const opus = groups.find((g) => g.series === "claude-opus-5")!;
    expect(opus.variants.map((v) => v.id)).toEqual(["claude-opus-5", "claude-opus-5-thinking-max-fast"]);
    expect(opus.title).toBe("claude-opus-5");
    const sonnet = groups.find((g) => g.series === "claude-sonnet-5")!;
    expect(sonnet.title).toBe("claude-sonnet-5");
  });

  it("carries a fixed image size onto the card, and nothing when the catalog does not say", () => {
    const groups = groupLocal([
      local({ id: "cursor/nano-banana-2", vendor: "google", modality: "image", fixedSize: "1536x1024" }),
      local({ id: "chatgpt/gpt-image-2", vendor: "openai", modality: "image", fixedSize: null }),
    ]);
    expect(groups.find((g) => g.title === "cursor/nano-banana-2")?.fixedSize).toBe("1536x1024");
    expect(groups.find((g) => g.title === "chatgpt/gpt-image-2")?.fixedSize).toBeUndefined();
  });

  it("orders vendors, puts chat before image, and cursor's auto last", () => {
    const groups = groupLocal(LOCAL);
    expect(groups.map((g) => g.vendor)).toEqual(["anthropic", "anthropic", "openai", "openai", "cursor"]);
    expect(groups.at(-1)?.series).toBe("auto");
    const openai = groups.filter((g) => g.vendor === "openai");
    expect(openai.map((g) => g.modality)).toEqual(["chat", "image"]);
  });
});

describe("filterCards", () => {
  const groups = groupLocal(LOCAL);

  it("searches aliases so a Claude Code name finds its mapping target", () => {
    expect(filterCards(groups, { ...ALL, query: "claude-3-5-sonnet" }).map((g) => g.series)).toEqual(["claude-sonnet-5"]);
    expect(filterCards(groups, { ...ALL, query: "GPT-4O" }).map((g) => g.series)).toEqual(["gpt-5.6-sol", "auto"]);
  });

  it("vendor and modality filters compose", () => {
    expect(filterCards(groups, { ...ALL, vendor: "openai", modality: "image" }).map((g) => g.title)).toEqual(["gpt-image-1"]);
    expect(filterCards(groups, { ...ALL, vendor: "google" })).toEqual([]);
  });

  it("rails count everything except their own dimension", () => {
    expect(vendorRail(groups, { ...ALL, vendor: "anthropic" })).toEqual([
      { vendor: "anthropic", label: "Anthropic", n: 2 },
      { vendor: "openai", label: "OpenAI", n: 2 },
      { vendor: "cursor", label: "Cursor", n: 1 },
    ]);
    // 模态 Tab 保持稳定总计，不随次级厂商下拉改变
    expect(modalityRail(groups, { ...ALL, vendor: "openai" })).toEqual([
      { id: "chat", n: 4 },
      { id: "image", n: 1 },
    ]);
  });
});

describe("sourceRail", () => {
  const BY_SOURCE = new Map<string, LocalModel[]>([
    [
      "cursor",
      [
        local({ id: "cursor/claude-opus-5", series: "cursor/claude-opus-5" }),
        local({ id: "cursor/claude-opus-5-thinking-max-fast", series: "cursor/claude-opus-5", variant: "thinking-max-fast" }),
        local({ id: "cursor/nano-banana-2", vendor: "google", modality: "image" }),
      ],
    ],
    ["chatgpt", [local({ id: "chatgpt/gpt-5.4", vendor: "openai" }), local({ id: "chatgpt/gpt-5.5", vendor: "openai" })]],
    ["studio", [local({ id: "studio/claude-sonnet-5", vendor: "aetherhub-mesh" })]],
  ]);
  const CURSOR: SourceInput = { id: "cursor", label: "Cursor" };
  const CHATGPT: SourceInput = { id: "chatgpt", label: "ChatGPT" };
  const KIRO: SourceInput = { id: "kiro", label: "Kiro" };
  const STUDIO: SourceInput = { id: "studio", label: "Studio", mesh: true };

  it("counts merged cards, the same unit as the grid, and drops sources without any", () => {
    const rail = sourceRail([CURSOR, CHATGPT, KIRO, STUDIO], BY_SOURCE);
    // Cursor：opus 两档并成一张 + 出图一张 = 2，不是 3。
    expect(rail.tabs.map((t) => [t.id, t.n])).toEqual([
      ["cursor", 2],
      ["chatgpt", 2],
      ["studio", 1],
    ]);
    // Kiro 报了模型、目录里却没有：不出页签，不会再「写着 1、点进去是空的」。
    expect(rail.tabs.some((t) => t.id === "kiro")).toBe(false);
    expect(rail.all).toBe(5);
    expect(sourceModels([CURSOR, CHATGPT, KIRO, STUDIO], BY_SOURCE, ALL_SOURCES)).toHaveLength(6);
  });

  it("keeps an unavailable source out of 「全部」 and moves its tab after the others", () => {
    const down = { ...CURSOR, unavailable: "Cursor 标准对话中转当前不可用" };
    const sources = [down, CHATGPT, STUDIO];
    const rail = sourceRail(sources, BY_SOURCE);
    expect(rail.tabs.map((t) => t.id)).toEqual(["chatgpt", "studio", "cursor"]);
    expect(rail.tabs.at(-1)?.unavailable).toBe("Cursor 标准对话中转当前不可用");
    expect(rail.all).toBe(3);
    expect(sourceModels(sources, BY_SOURCE, ALL_SOURCES).some((m) => m.id.startsWith("cursor/"))).toBe(false);
    // 点进它自己的页签照样能看。
    expect(sourceModels(sources, BY_SOURCE, "cursor")).toHaveLength(3);
  });

  it("gives nothing for a source that is not listed (not ready)", () => {
    expect(sourceModels([CHATGPT], BY_SOURCE, "cursor")).toEqual([]);
    expect(sourceModels([CHATGPT], BY_SOURCE, "kiro")).toEqual([]);
  });
});

describe("formatModelName and ordering", () => {
  it("formats opus-5-5 and thinking variants properly", () => {
    expect(formatModelName("kiro-claude-opus-5.5")).toBe("Claude Opus 5.5");
    expect(formatModelName("kiro/kiro-claude-opus-5.5-thinking")).toBe("Claude Opus 5.5 (Thinking)");
    expect(formatModelName("kiro-claude-sonnet-4.6")).toBe("Claude Sonnet 4.6");
  });

  it("ranks opus higher than sonnet and higher versions first", () => {
    const list: LocalModel[] = [
      local({ id: "kiro-claude-sonnet-4.5" }),
      local({ id: "kiro-claude-opus-5.5" }),
      local({ id: "kiro-claude-opus-5" }),
      local({ id: "kiro-claude-sonnet-5" }),
      local({ id: "kiro-claude-haiku-4.5" }),
    ];
    const groups = groupLocal(list);
    expect(groups.map((g) => g.title)).toEqual([
      "kiro-claude-opus-5.5",
      "kiro-claude-opus-5",
      "kiro-claude-sonnet-5",
      "kiro-claude-sonnet-4.5",
      "kiro-claude-haiku-4.5",
    ]);
  });

  it("folds thinking & reasoning effort tiers (low/medium/high/xhigh/thinking) into one card while preserving product names", () => {
    const list: LocalModel[] = [
      local({ id: "antigravity/claude-opus-5-5-high", vendor: "antigravity" }),
      local({ id: "antigravity/claude-opus-5-5-low", vendor: "antigravity" }),
      local({ id: "antigravity/claude-opus-5-5-medium", vendor: "antigravity" }),
      local({ id: "antigravity/claude-opus-5-5-thinking", vendor: "antigravity" }),
      local({ id: "antigravity/gemini-4-neon-xhigh", vendor: "antigravity" }),
      local({ id: "antigravity/gemini-4-neon-low", vendor: "antigravity" }),
      local({ id: "doubao/qwen4-max", vendor: "doubao" }),
    ];
    const groups = groupLocal(list);
    expect(groups).toHaveLength(3);
    const opus = groups.find((g) => g.series === "antigravity/claude-opus-5-5")!;
    expect(opus.title).toBe("antigravity/claude-opus-5-5");
    expect(opus.variants.map((v) => v.variant)).toEqual(["low", "medium", "high", "thinking"]);
    const neon = groups.find((g) => g.series === "antigravity/gemini-4-neon")!;
    expect(neon.variants.map((v) => v.variant)).toEqual(["low", "xhigh"]);
    const qwen = groups.find((g) => g.title === "doubao/qwen4-max")!;
    expect(qwen.variants).toHaveLength(1);
  });

  it("includes grokbot in vendor order and maps its display label", () => {
    expect(VENDOR_ORDER).toContain("grokbot");
    expect(vendorLabel("grokbot")).toBe("Cursor (Grok Bot)");
  });

  it("includes qwen-code and iflow in vendor order, label mapping, and grouping", () => {
    expect(VENDOR_ORDER).toContain("qwen-code");
    expect(VENDOR_ORDER).toContain("iflow");
    expect(VENDOR_ORDER.indexOf("qwen-code")).toBeLessThan(VENDOR_ORDER.indexOf("provider"));
    expect(VENDOR_ORDER.indexOf("iflow")).toBeLessThan(VENDOR_ORDER.indexOf("provider"));
    expect(vendorLabel("qwen-code")).toBe("通义 Qwen Code");
    expect(vendorLabel("iflow")).toBe("心流 iFlow");

    const list: LocalModel[] = [
      local({ id: "qwen-code/qwen3-coder-plus", vendor: "qwen-code", vendorLabel: "通义 Qwen Code" }),
      local({ id: "iflow/qwen3-coder", vendor: "iflow", vendorLabel: "心流 iFlow" }),
    ];
    const groups = groupLocal(list);
    expect(groups.map((g) => g.vendor)).toEqual(["qwen-code", "iflow"]);
    expect(vendorRail(groups, ALL)).toEqual([
      { vendor: "qwen-code", label: "通义 Qwen Code", n: 1 },
      { vendor: "iflow", label: "心流 iFlow", n: 1 },
    ]);
  });

  it("includes bailian-coding and opencode-zen in vendor order, label mapping, and grouping", () => {
    expect(VENDOR_ORDER).toContain("bailian-coding");
    expect(VENDOR_ORDER).toContain("opencode-zen");
    expect(VENDOR_ORDER.indexOf("bailian-coding")).toBeLessThan(VENDOR_ORDER.indexOf("provider"));
    expect(VENDOR_ORDER.indexOf("opencode-zen")).toBeLessThan(VENDOR_ORDER.indexOf("provider"));
    expect(vendorLabel("bailian-coding")).toBe("百炼 Coding Plan");
    expect(vendorLabel("opencode-zen")).toBe("OpenCode Zen");
    expect(vendorLabel("together")).toBe("Together AI");
    expect(vendorLabel("fireworks")).toBe("Fireworks AI");
    expect(vendorLabel("perplexity")).toBe("Perplexity Sonar");
    expect(vendorLabel("hunyuan")).toBe("腾讯混元");

    const list: LocalModel[] = [
      local({ id: "bailian-coding/qwen3-coder-plus", vendor: "bailian-coding", vendorLabel: "百炼 Coding Plan" }),
      local({ id: "opencode-zen/deepseek-v4-flash-free", vendor: "opencode-zen", vendorLabel: "OpenCode Zen" }),
    ];
    const groups = groupLocal(list);
    expect(groups.map((g) => g.vendor)).toEqual(["bailian-coding", "opencode-zen"]);
    expect(vendorRail(groups, ALL)).toEqual([
      { vendor: "bailian-coding", label: "百炼 Coding Plan", n: 1 },
      { vendor: "opencode-zen", label: "OpenCode Zen", n: 1 },
    ]);
    expect(filterCards(groups, { ...ALL, vendor: "bailian-coding" }).map((g) => g.title)).toEqual([
      "bailian-coding/qwen3-coder-plus",
    ]);
    expect(filterCards(groups, { ...ALL, vendor: "opencode-zen" }).map((g) => g.title)).toEqual([
      "opencode-zen/deepseek-v4-flash-free",
    ]);

    const bySource = new Map<string, LocalModel[]>([
      ["bailian-coding", [list[0]!]],
      ["opencode-zen", [list[1]!]],
    ]);
    const sources: SourceInput[] = [
      { id: "bailian-coding", label: "百炼 Coding Plan" },
      { id: "opencode-zen", label: "OpenCode Zen" },
    ];
    const rail = sourceRail(sources, bySource);
    expect(rail.tabs.map((t) => [t.id, t.n])).toEqual([
      ["bailian-coding", 1],
      ["opencode-zen", 1],
    ]);
    expect(sourceModels(sources, bySource, "opencode-zen").map((m) => m.id)).toEqual([
      "opencode-zen/deepseek-v4-flash-free",
    ]);
  });
});
