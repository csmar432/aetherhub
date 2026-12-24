import { describe, expect, it } from "vitest";
import type { LocalModel } from "../ipc/models";
import type { ChannelSnapshot, GatewayCandidate, GatewayStatus } from "../ipc/types";
import {
  channelOf,
  channelOfModel,
  channelSummary,
  channelsOfPlatform,
  defaultChannelId,
  defaultChannelOf,
  laneOf,
  localChannels,
  peerPrefix,
  splitModelId,
  starved,
} from "./channels";

const candidate = (label: string, state: GatewayCandidate["state"]): GatewayCandidate =>
  ({ label, state, pinned: false, percentUsed: null, source: "chatgpt", storedId: "id" }) as GatewayCandidate;

const channel = (over: Partial<ChannelSnapshot>): ChannelSnapshot => ({
  id: "chatgpt",
  platform: "chatgpt",
  label: "ChatGPT",
  vendor: "openai",
  members: [],
  ready: false,
  mediaReady: false,
  lane: { current: null, candidates: [], missing: [], available: [] },
  chatModels: ["gpt-5.4"],
  imageModels: ["gpt-image-2"],
  videoModels: [],
  prefixes: ["chatgpt/", "codex/"],
  ...over,
});

const base: GatewayStatus = {
  running: null,
  settings: { port: 8787, autostart: false, forceModel: null, defaultChannel: "cursor" },
  restartNeeded: false,
  apiKeySet: true,
  channels: [],
  mediaJobs: [],
  routes: {},
  lane: { current: null, candidates: [], missing: [], available: [] },
};

describe("channelSummary", () => {
  it("says a prefixed id is required when the channel has no account", () => {
    const s = channelSummary(channel({}));
    expect(s.tone).toBe("default");
    expect(s.text).toContain("chatgpt/");
    expect(s.text).not.toContain("会走 Cursor");
  });

  it("counts usable accounts, names the one in use, and reports media readiness", () => {
    const s = channelSummary(
      channel({
        ready: true,
        mediaReady: true,
        lane: {
          current: "a@x.ai",
          candidates: [candidate("a@x.ai", { kind: "current" }), candidate("b@x.ai", { kind: "quota_line" })],
          missing: [],
          available: [],
        },
      }),
    );
    expect(s.tone).toBe("ok");
    expect(s.text).toContain("1 / 2");
    expect(s.text).toContain("a@x.ai");
    expect(s.text).toContain("出图");
  });

  it("warns when every account is out", () => {
    const s = channelSummary(
      channel({ lane: { current: null, candidates: [candidate("a@x.ai", { kind: "quota_line" })], missing: ["b@x.ai"], available: [] } }),
    );
    expect(s.tone).toBe("warn");
    expect(s.text).toContain("2 个");
  });

  it("does not say bare claude-* goes to Kiro", () => {
    const s = channelSummary(channel({ id: "kiro", platform: "kiro", label: "Kiro", chatModels: ["kiro-claude-sonnet-4.5"], imageModels: [], videoModels: [] }));
    expect(s.text).toContain("kiro/");
    expect(s.text).not.toMatch(/(?<!kiro-)claude-\*/);
  });

  it("speaks about providers by platform, whatever the channel is called", () => {
    const s = channelSummary(channel({ id: "team-a", platform: "provider", label: "A 组", chatModels: [], imageModels: [], videoModels: [] }));
    expect(s.text).toContain("还没有供应商");
    expect(s.text).toContain("team-a/");
  });
});

describe("channelOfModel / defaultChannelId", () => {
  it("reads the prefix, and bare names go to the user default", () => {
    const status = {
      ...base,
      settings: { ...base.settings, defaultChannel: "chatgpt" },
      channels: [
        channel({ id: "chatgpt", platform: "chatgpt", label: "ChatGPT", vendor: "openai", prefixes: ["chatgpt/", "codex/"] }),
        channel({ id: "grokbot", platform: "cursor", label: "Grok Bot", vendor: "xai", prefixes: ["grokbot/", "gb/"], chatModels: ["grok-4.5"], imageModels: [], videoModels: [] }),
      ],
    };
    const channels = localChannels(status, []);
    expect(defaultChannelId(status)).toBe("chatgpt");
    expect(channelOfModel(channels, "cursor/claude-opus-5")).toBe("cursor");
    expect(channelOfModel(channels, "chatgpt/gpt-5.4")).toBe("chatgpt");
    expect(channelOfModel(channels, "codex/gpt-5.4")).toBe("chatgpt");
    expect(channelOfModel(channels, "grokbot/grok-4.5")).toBe("grokbot");
    expect(channelOfModel(channels, "gb/grok-4.5")).toBe("grokbot");
    expect(splitModelId("grokbot/grok-4.5").channel).toBe("grokbot");
    expect(splitModelId("gb/grok-4.5").channel).toBe("grokbot");
    expect(splitModelId("grok/grok-4.5").channel).toBeNull();
    expect(splitModelId("xai/grok-4.5").channel).toBeNull();
    expect(channelOfModel(channels, "gpt-5.4")).toBe("chatgpt");
  });

  it("routes both zcode/ and glm/ to the ZCode channel", () => {
    const status = {
      ...base,
      settings: { ...base.settings, defaultChannel: "zcode" },
      channels: [channel({ id: "zcode", platform: "zcode", label: "ZCode", vendor: "zhipu", prefixes: ["zcode/", "glm/"] })],
    };
    const channels = localChannels(status, []);
    expect(defaultChannelId(status)).toBe("zcode");
    expect(channelOfModel(channels, "zcode/glm-4.7")).toBe("zcode");
    expect(channelOfModel(channels, "glm/glm-4.7")).toBe("zcode");
    // 裸名走用户设的默认通道，和别的平台一个规矩。
    expect(channelOfModel(channels, "glm-4.7")).toBe("zcode");
  });

  it("routes qoder/ and provider/ to their own channels", () => {
    const status: GatewayStatus = {
      ...base,
      settings: { ...base.settings, defaultChannel: "provider" },
      channels: [
        channel({ id: "qoder", platform: "qoder", label: "Qoder", vendor: "qoder", prefixes: ["qoder/", "qoder-cn/"], chatModels: [], imageModels: [], videoModels: [] }),
        channel({ id: "provider", platform: "provider", label: "供应商", vendor: "provider", prefixes: ["provider/"], chatModels: ["provider/deepseek-v4-pro"], imageModels: [], videoModels: [] }),
      ],
    };
    const channels = localChannels(status);
    expect(defaultChannelId(status)).toBe("provider");
    expect(channelOfModel(channels, "qoder/Qwen3.8-Max")).toBe("qoder");
    expect(channelOfModel(channels, "provider/deepseek-v4-pro")).toBe("provider");
    expect(splitModelId("qoder-cn/Auto").channel).toBe("qoder");
    expect(splitModelId("claude/claude-opus-4-6").channel).toBe("claude");
    expect(splitModelId("antigravity/gemini-3.1-pro").channel).toBe("antigravity");
    expect(splitModelId("agy/claude-3-7-sonnet").channel).toBe("antigravity");
    expect(splitModelId("google/gemini-2.5-pro").channel).toBe("antigravity");
    // 供应商的模型 id 自己带斜杠：不是已知前缀就当裸名。
    expect(splitModelId("anthropic/claude-sonnet").channel).toBeNull();
    expect(channelSummary({ ...channels[2]!, isDefault: false }).text).toContain("还没有供应商");
  });

  it("knows user-named channels and sends platform aliases to the first one", () => {
    const status: GatewayStatus = {
      ...base,
      settings: { ...base.settings, defaultChannel: "claude-home" },
      channels: [
        channel({ id: "claude-work", platform: "claude", label: "工作", vendor: "anthropic", prefixes: ["claude-work/", "claude/"] }),
        channel({ id: "claude-home", platform: "claude", label: "个人", vendor: "anthropic", prefixes: ["claude-home/"] }),
      ],
    };
    const channels = localChannels(status, []);
    expect(splitModelId("claude-home/claude-sonnet-5", channels)).toEqual({ channel: "claude-home", name: "claude-sonnet-5" });
    expect(splitModelId("claude/claude-sonnet-5", channels).channel).toBe("claude-work");
    expect(channelOfModel(channels, "claude/claude-sonnet-5")).toBe("claude-work");
    expect(channelOfModel(channels, "claude-sonnet-5")).toBe("claude-home");
    expect(channels.find((c) => c.id === "claude-home")?.isDefault).toBe(true);
    expect(channels.find((c) => c.id === "claude-work")?.platform).toBe("claude");
    expect(channelsOfPlatform(status, "claude").map((c) => c.id)).toEqual(["claude-work", "claude-home"]);
  });

  it("does not pretend a deleted default channel is still there", () => {
    const status: GatewayStatus = {
      ...base,
      settings: { ...base.settings, defaultChannel: "claude-gone" },
      channels: [channel({ id: "claude", platform: "claude", prefixes: ["claude/"] })],
    };
    const channels = localChannels(status, []);
    expect(channels.some((c) => c.isDefault)).toBe(false);
    expect(defaultChannelOf(status, channels)).toEqual({ id: "claude-gone", channel: null });
    expect(defaultChannelId(status, channels)).toBe("cursor");
  });

  it("does not dump bare catalog names onto Cursor", () => {
    const local: LocalModel[] = [
      { id: "cursor/claude-sonnet-5", vendor: "anthropic", vendorLabel: "Anthropic", series: "cursor/claude-sonnet-5", variant: "standard", aliases: [], note: null },
      { id: "chatgpt/gpt-5.4", vendor: "openai", vendorLabel: "OpenAI", series: "chatgpt/gpt-5.4", variant: "standard", aliases: [], note: null },
      { id: "bare-old-name", vendor: "cursor", vendorLabel: "Cursor", series: "bare-old-name", variant: "standard", aliases: [], note: null },
    ];
    expect(localChannels(base, local)[0]!.chatModels).toEqual(["cursor/claude-sonnet-5"]);
  });
});

describe("laneOf / starved", () => {
  it("returns an empty lane for a platform without channels", () => {
    expect(laneOf(base, "kiro").candidates).toEqual([]);
    expect(channelOf(null, "kiro")).toBeNull();
  });

  it("merges every channel of a platform for the account cards", () => {
    const status: GatewayStatus = {
      ...base,
      channels: [
        channel({
          id: "claude-work",
          platform: "claude",
          lane: {
            current: "a@x",
            candidates: [candidate("a@x", { kind: "current" }), candidate("b@x", { kind: "ready" })],
            missing: [],
            available: [{ label: "c@x", source: "claude", pinned: false, percentUsed: null }, { label: "d@x", source: "claude", pinned: false, percentUsed: null }],
          },
        }),
        channel({
          id: "claude-home",
          platform: "claude",
          lane: {
            current: null,
            candidates: [candidate("b@x", { kind: "exhausted", reason: "额度", retryInSecs: 60 }), candidate("c@x", { kind: "ready" })],
            missing: ["gone@x"],
            available: [{ label: "a@x", source: "claude", pinned: false, percentUsed: null }, { label: "d@x", source: "claude", pinned: false, percentUsed: null }],
          },
        }),
        channel({ id: "kiro", platform: "kiro", label: "Kiro" }),
      ],
    };
    const lane = laneOf(status, "claude");
    const states = Object.fromEntries(lane.candidates.map((c) => [c.label, c.state.kind]));
    expect(states).toEqual({ "a@x": "current", "b@x": "exhausted", "c@x": "ready" });
    expect(lane.current).toBe("a@x");
    expect(lane.missing).toEqual(["gone@x"]);
    expect(lane.available.map((a) => a.label)).toEqual(["d@x"]);
  });

  it("is starved only when running and no channel has a usable account", () => {
    expect(starved(base)).toBe(false);
    const running = { ...base, running: { addr: "a", baseUrl: "b", startedAt: "" } };
    expect(starved(running)).toBe(true);
    const withChannel = { ...running, channels: [channel({ lane: { current: null, candidates: [candidate("a", { kind: "ready" })], missing: [], available: [] } })] };
    expect(starved(withChannel)).toBe(false);
  });

  it("lists mesh peers as their own channels and keeps unknown latency out of the model", () => {
    const meshPeers = [
      { node_id: "node-123", device_name: "home-pc", remote_models: ["gpt-6.1-sol", "grok-4.7"], latency_ms: 22 },
      { node_id: "node-456", device_name: "Office Mac", remote_models: ["claude-sonnet-5"], latency_ms: 0 },
    ];
    const channels = localChannels(base, null, meshPeers);

    const home = channels.find((c) => c.id === "home-pc");
    expect(home?.kind).toBe("mesh");
    expect(home?.platform).toBe("mesh");
    expect(home?.latencyMs).toBe(22);
    expect(home?.chatModels).toEqual(["home-pc/gpt-6.1-sol", "home-pc/grok-4.7"]);

    // 设备名里的空格在前缀里变成连字符，模型 id 也跟着。
    const office = channels.find((c) => c.label === "Office Mac");
    expect(office?.prefixes).toContain("office-mac/");
    expect(office?.chatModels).toEqual(["office-mac/claude-sonnet-5"]);
    // 没量过延迟的节点照样可用，只是不带延迟。
    expect(office?.ready).toBe(true);
    expect(office?.latencyMs).toBe(0);
  });

  it("writes a peer's prefix the same way as its model ids", () => {
    expect(peerPrefix("家中台式机 (Mac Studio)")).toBe("家中台式机-(mac-studio)");
    // 网关认设备名时先去掉首尾空白：前后的空格不该变成连字符。
    expect(peerPrefix("  Office Mac ")).toBe("office-mac");
    expect(peerPrefix("home-pc")).toBe("home-pc");
    // 和网关逐字一致：只换半角空格、只转 ASCII 大小写。连着的空格、全角空格再多规整一步，网关就对不上了。
    expect(peerPrefix("Mac  Studio")).toBe("mac--studio");
    expect(peerPrefix("张工的\u3000MacBook")).toBe("张工的\u3000macbook");

    const [, studio] = localChannels(base, null, [
      { node_id: "node_studio", device_name: "家中台式机 (Mac Studio)", remote_models: ["claude-sonnet-5"], latency_ms: 18 },
    ]);
    // 远端卡上显示的前缀就是模型 id 的头：照着卡片抄进客户端的写法能用。
    expect(studio?.chatModels).toEqual([`${peerPrefix("家中台式机 (Mac Studio)")}/claude-sonnet-5`]);
    expect(splitModelId("家中台式机-(mac-studio)/claude-sonnet-5", [studio!]).channel).toBe(studio?.id);
  });
});
