import { describe, expect, it } from "vitest";
import { CLIENT_IDS, DEFAULT_ROUTE, go, NAV_GROUPS, navOwns, parseRoute, routeHash, SECTIONS, SETTINGS_TABS } from "./nav";
import { API_PRESETS, channelMeta, routeForChannel } from "../registry/channels";

describe("route ⇄ hash", () => {
  it("round-trips every primary section", () => {
    for (const s of SECTIONS) {
      const r = go(s.id);
      expect(parseRoute(routeHash(r))).toEqual(r);
    }
  });

  it("carries connect tabs, client, channel and model", () => {
    const r = go("connect", { channel: "chatgpt", model: "gpt-5.6-sol" });
    expect(routeHash(r)).toBe("#connect?channel=chatgpt&model=gpt-5.6-sol");
    expect(parseRoute(routeHash(r))).toEqual(r);
    expect(parseRoute("#models?channel=kiro")).toEqual({ section: "models", channel: "kiro" });
    expect(parseRoute("#connect?model=gpt-5.6-sol")).toEqual({ section: "connect", model: "gpt-5.6-sol" });
    expect(parseRoute("#connect/local")).toEqual({ section: "connect" });
    expect(parseRoute("#models/local")).toEqual({ section: "models" });

    const rRouting = go("connect", { connectTab: "routing" });
    expect(routeHash(rRouting)).toBe("#connect?tab=routing");
    expect(parseRoute(routeHash(rRouting))).toEqual(rRouting);

    const rPool = go("connect", { connectTab: "pool" });
    expect(routeHash(rPool)).toBe("#connect?tab=pool");
    expect(parseRoute(routeHash(rPool))).toEqual(rPool);

    const rCh = go("connect", { connectTab: "channels", sub: "subkeys" });
    expect(routeHash(rCh)).toBe("#connect?tab=channels&sub=subkeys");
    expect(parseRoute(routeHash(rCh))).toEqual(rCh);
  });

  it("puts the playground's view in the path and its model in the query", () => {
    for (const view of ["chat", "image", "video", "assets"] as const) {
      const r = go("playground", { view });
      expect(routeHash(r)).toBe(`#playground/${view}`);
      expect(parseRoute(routeHash(r))).toEqual(r);
    }
    const r = go("playground", { view: "image", model: "gpt-image-1" });
    expect(routeHash(r)).toBe("#playground/image?model=gpt-image-1");
    expect(parseRoute(routeHash(r))).toEqual(r);
    expect(parseRoute("#playground")).toEqual({ section: "playground" });
    expect(parseRoute("#playground/nope?source=mars")).toEqual({ section: "playground" });
    expect(parseRoute("#playground?model=a/b c")).toEqual({ section: "playground", model: "a/b c" });
    expect(go("connect", { view: "assets" })).toEqual({ section: "connect" });
    const odd = go("connect", { model: "a/b c&d" });
    expect(parseRoute(routeHash(odd))).toEqual(odd);
  });

  it("redirects switcher & panel routes into accounts/cursor sub-tabs", () => {
    const sw = go("switcher", { email: "a+b@example.com" });
    expect(sw).toEqual({ section: "accounts", platform: "cursor", accountTab: "switcher", email: "a+b@example.com" });
    expect(routeHash(sw)).toBe("#accounts/cursor?tab=switcher&email=a%2Bb%40example.com");
    expect(parseRoute(routeHash(sw))).toEqual(sw);
    expect(parseRoute("#switcher?email=a%2Bb%40example.com")).toEqual(sw);

    const pnl = go("panel", { mode: "crsr" });
    expect(pnl).toEqual({ section: "accounts", platform: "cursor", accountTab: "panel", mode: "crsr" });
    expect(routeHash(pnl)).toBe("#accounts/cursor?tab=panel&mode=crsr");
    expect(parseRoute(routeHash(pnl))).toEqual(pnl);
    expect(parseRoute("#panel/crsr")).toEqual(pnl);
    expect(parseRoute("#crsr")).toEqual(pnl);
    expect(parseRoute("#sand")).toEqual({ section: "accounts", platform: "cursor", accountTab: "panel" });
    expect(parseRoute("#use/sand")).toEqual({ section: "accounts", platform: "cursor", accountTab: "panel" });
    expect(parseRoute("#panel/sand")).toEqual({ section: "accounts", platform: "cursor", accountTab: "panel" });
    expect(parseRoute("#panel/whatever")).toEqual({ section: "accounts", platform: "cursor", accountTab: "panel" });
    expect(parseRoute("#use")).toEqual({ section: "accounts", platform: "cursor", accountTab: "switcher" });
  });

  it("puts the settings tab in the path so other pages can land on it", () => {
    for (const t of SETTINGS_TABS) {
      const r = go("settings", { tab: t.id });
      expect(routeHash(r)).toBe(`#settings/${t.id}`);
      expect(parseRoute(routeHash(r))).toEqual(r);
    }
    expect(parseRoute("#settings")).toEqual({ section: "settings" });
    expect(parseRoute("#settings/nope")).toEqual({ section: "settings" });
    expect(go("connect", { tab: "advanced" })).toEqual({ section: "connect" });
  });

  it("maps legacy gateway and channels routes onto overview / connect", () => {
    expect(parseRoute("#gateway")).toEqual({ section: "overview" });
    expect(parseRoute("#use/gateway")).toEqual({ section: "overview" });
    expect(parseRoute("#gateway/pool")).toEqual({ section: "overview" });
    expect(go("accounts", { sub: "pool" })).toEqual({ section: "accounts" });

    expect(parseRoute("#channels")).toEqual({ section: "connect", connectTab: "channels" });
    expect(parseRoute("#channels?sub=priority")).toEqual({ section: "connect", connectTab: "routing" });
    expect(parseRoute("#channels?sub=pool")).toEqual({ section: "connect", connectTab: "pool" });
    expect(parseRoute("#channels?sub=subkeys")).toEqual({ section: "connect", connectTab: "channels", sub: "subkeys" });
    expect(parseRoute("#channels?channel=chatgpt&sub=pool")).toEqual({
      section: "connect",
      connectTab: "channels",
      channel: "chatgpt",
      sub: "pool",
    });
    expect(parseRoute("#channels?channel=cursor&sub=models")).toEqual({
      section: "models",
      channel: "cursor",
    });
  });

  it("ignores params on pages that do not take them", () => {
    expect(
      go("accounts", {
        channel: "chatgpt",
        model: "x",
        email: "a@b.com",
      }),
    ).toEqual({
      section: "accounts",
    });
    expect(routeHash(go("accounts", { channel: "chatgpt" }))).toBe("#accounts");
    expect(parseRoute("#gateway/cloud?model=x")).toEqual({ section: "overview" });
    expect(go("connect", { email: "a@b.com" })).toEqual({ section: "connect" });
    expect(parseRoute("#accounts?email=a@b.com")).toEqual({ section: "accounts" });
  });

  it("carries the account platform as a sub-path, defaulting to Cursor", () => {
    for (const p of ["chatgpt", "kiro", "zcode", "qoder", "claude", "antigravity", "provider"] as const) {
      expect(go("accounts", { platform: p })).toEqual({ section: "accounts", platform: p });
      expect(routeHash(go("accounts", { platform: p }))).toBe(`#accounts/${p}`);
      expect(parseRoute(`#accounts/${p}`)).toEqual({ section: "accounts", platform: p });
    }
    for (const cat of [
      "amazon-quick",
      "trae",
      "loomy",
      "quwork",
      "raccoon",
      "codearts",
      "kimicode",
      "catpaw",
      "workbuddy",
      "doubao",
      "qwen-code",
      "iflow",
      "bailian-coding",
      "opencode-zen",
      "presets",
    ] as const) {
      expect(routeHash(go("accounts", { platform: "provider", category: cat }))).toBe(`#accounts/provider?cat=${cat}`);
      expect(parseRoute(`#accounts/provider?cat=${cat}`)).toEqual({ section: "accounts", platform: "provider", category: cat });
    }
    expect(routeHash(go("connect", { client: "codex", channel: "chatgpt" }))).toBe("#connect?client=codex&channel=chatgpt");
    expect(parseRoute("#connect?client=codex&channel=chatgpt")).toEqual({ section: "connect", client: "codex", channel: "chatgpt" });
    for (const client of ["gemini", "qwencode", "droid", "aider", "goose"] as const) {
      expect(routeHash(go("connect", { client }))).toBe(`#connect?client=${client}`);
      expect(parseRoute(`#connect?client=${client}`)).toEqual({ section: "connect", client });
    }
    expect(parseRoute("#connect?client=nope")).toEqual({ section: "connect" });
    expect(parseRoute("#connect?provider=abc")).toEqual({ section: "connect", channel: "provider" });
    expect(go("models", { client: "claude" })).toEqual({ section: "models" });
    expect(routeHash(go("accounts"))).toBe("#accounts");
    expect(parseRoute("#accounts/nope")).toEqual({ section: "accounts" });
    expect(go("overview", { platform: "chatgpt" })).toEqual({ section: "overview" });
  });

  it("falls back to the default instead of failing on garbage", () => {
    expect(parseRoute("")).toEqual(DEFAULT_ROUTE);
    expect(parseRoute("#nope")).toEqual(DEFAULT_ROUTE);
    expect(parseRoute("#connect/whatever")).toEqual({ section: "connect" });
    expect(parseRoute("#/models")).toEqual({ section: "models" });
  });
});

describe("sidebar groups", () => {
  it("organizes into 5 primary items across 3 clear groups (overview → sources/gateway → use)", () => {
    const placed = NAV_GROUPS.flatMap((g) => g.items);
    expect(new Set(placed).size).toBe(placed.length);
    expect(placed).toEqual(["overview", "accounts", "connect", "models", "playground"]);
  });

  it("keeps accounts/connect owning legacy sub-sections", () => {
    expect(NAV_GROUPS.flatMap((g) => g.items)).not.toContain("switcher");
    expect(NAV_GROUPS.flatMap((g) => g.items)).not.toContain("panel");
    expect(NAV_GROUPS.flatMap((g) => g.items)).not.toContain("channels");
    expect(navOwns("accounts", "panel")).toBe(true);
    expect(navOwns("accounts", "switcher")).toBe(true);
    expect(navOwns("connect", "channels")).toBe(true);
  });

  it("organizes sources group as 号源与网关", () => {
    const sources = NAV_GROUPS.find((g) => g.id === "sources")!;
    expect(sources.label).toBe("号源与网关");
    expect(sources.items).toEqual(["accounts", "connect"]);
  });

  it("organizes home group for overview", () => {
    const home = NAV_GROUPS.find((g) => g.id === "home")!;
    expect(home.label).toBeNull();
    expect(home.items).toEqual(["overview"]);
  });

  it("maps qwen-code and iflow pool categories, channel routes, and gemini/qwencode clients", () => {
    expect(CLIENT_IDS).toContain("gemini");
    expect(CLIENT_IDS).toContain("qwencode");
    expect(routeHash(go("connect", { client: "gemini", channel: "antigravity" }))).toBe("#connect?client=gemini&channel=antigravity");
    expect(parseRoute("#connect?client=gemini&channel=antigravity")).toEqual({ section: "connect", client: "gemini", channel: "antigravity" });
    expect(routeHash(go("connect", { client: "qwencode", channel: "qwen-code" }))).toBe("#connect?client=qwencode&channel=qwen-code");
    expect(parseRoute("#connect?client=qwencode&channel=qwen-code")).toEqual({ section: "connect", client: "qwencode", channel: "qwen-code" });

    expect(channelMeta("qwen-code")?.apiFormat).toBe("qwen_code");
    expect(channelMeta("iflow")?.apiFormat).toBe("iflow");
    expect(routeForChannel("provider", "qwen-code")).toEqual({ section: "accounts", platform: "provider", category: "qwen-code" });
    expect(routeForChannel("provider", "iflow")).toEqual({ section: "accounts", platform: "provider", category: "iflow" });
    expect(routeHash(go("accounts", { platform: "provider", category: "qwen-code" }))).toBe("#accounts/provider?cat=qwen-code");
    expect(routeHash(go("accounts", { platform: "provider", category: "iflow" }))).toBe("#accounts/provider?cat=iflow");
    expect(parseRoute("#accounts/provider?cat=qwen-code")).toEqual({ section: "accounts", platform: "provider", category: "qwen-code" });
    expect(parseRoute("#accounts/provider?cat=iflow")).toEqual({ section: "accounts", platform: "provider", category: "iflow" });
  });

  it("maps bailian-coding and opencode-zen pool categories, channel routes, and droid/aider/goose clients", () => {
    for (const client of ["droid", "aider", "goose"] as const) {
      expect(CLIENT_IDS).toContain(client);
      expect(routeHash(go("connect", { client }))).toBe(`#connect?client=${client}`);
      expect(parseRoute(`#connect?client=${client}`)).toEqual({ section: "connect", client });
    }

    expect(channelMeta("bailian-coding")?.apiFormat).toBe("bailian_coding");
    expect(channelMeta("bailian-coding")?.group).toBe("pools");
    expect(channelMeta("bailian-coding")?.logoId).toBe("bailian-coding");
    expect(channelMeta("opencode-zen")?.apiFormat).toBe("opencode_zen");
    expect(channelMeta("opencode-zen")?.group).toBe("pools");
    expect(channelMeta("opencode-zen")?.logoId).toBe("opencode-zen");
    expect(routeForChannel("provider", "bailian-coding")).toEqual({ section: "accounts", platform: "provider", category: "bailian-coding" });
    expect(routeForChannel("provider", "opencode-zen")).toEqual({ section: "accounts", platform: "provider", category: "opencode-zen" });
    expect(routeHash(go("accounts", { platform: "provider", category: "bailian-coding" }))).toBe("#accounts/provider?cat=bailian-coding");
    expect(routeHash(go("accounts", { platform: "provider", category: "opencode-zen" }))).toBe("#accounts/provider?cat=opencode-zen");
    expect(parseRoute("#accounts/provider?cat=bailian-coding")).toEqual({ section: "accounts", platform: "provider", category: "bailian-coding" });
    expect(parseRoute("#accounts/provider?cat=opencode-zen")).toEqual({ section: "accounts", platform: "provider", category: "opencode-zen" });

    for (const [client, channel] of [
      ["droid", "bailian-coding"],
      ["aider", "bailian-coding"],
      ["goose", "opencode-zen"],
    ] as const) {
      const r = go("connect", { client, channel });
      expect(routeHash(r)).toBe(`#connect?client=${client}&channel=${channel}`);
      expect(parseRoute(routeHash(r))).toEqual(r);
    }

    expect(API_PRESETS.find((p) => p.id === "moonshot")?.label).toBe("Kimi (Moonshot)");
    expect(API_PRESETS.find((p) => p.id === "moonshot")?.label).not.toContain("/");
  });

  it("organizes use group", () => {
    const use = NAV_GROUPS.find((g) => g.id === "use")!;
    expect(use.label).toBe("使用");
    expect(use.items).toEqual(["models", "playground"]);
  });
});
