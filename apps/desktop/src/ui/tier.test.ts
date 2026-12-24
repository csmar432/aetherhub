import { describe, expect, it } from "vitest";
import { chatgptTier, claudeTier, googleTier, kiroTier, qoderTier, tierClass } from "./tier";

describe("subscription tiers", () => {
  it("ranks each platform's plans by where they sit in that platform, not by the word", () => {
    // 同一个「Pro」：Cursor 的是入门档，ChatGPT 的是最高档。
    expect(chatgptTier("plus")).toBe("pro");
    expect(chatgptTier("prolite")).toBe("max");
    expect(chatgptTier("pro")).toBe("ultra");
    expect(chatgptTier("team")).toBe("team");
    expect(chatgptTier("free")).toBe("free");
    expect(chatgptTier(null)).toBeNull();

    expect(googleTier("TIER_PRO")).toBe("pro");
    expect(googleTier("g1-ultra-tier")).toBe("ultra");
    expect(googleTier("free-tier")).toBe("free");
    expect(googleTier("something-new")).toBeNull();

    expect(claudeTier("Max 20x")).toBe("ultra");
    expect(claudeTier("Max")).toBe("max");
    expect(claudeTier("Pro")).toBe("pro");
    expect(claudeTier("Team")).toBe("team");

    expect(kiroTier("KIRO POWER")).toBe("ultra");
    expect(kiroTier("KIRO PRO+")).toBe("max");
    expect(kiroTier("KIRO PRO")).toBe("pro");
    expect(kiroTier("KIRO FREE")).toBe("free");

    expect(qoderTier("Pro")).toBe("pro");
    expect(qoderTier("团队版")).toBe("team");
    expect(qoderTier("Free")).toBe("free");
  });

  it("builds the badge class, neutral when the tier is unknown", () => {
    expect(tierClass("ultra")).toBe("plan plan-ultra");
    expect(tierClass("pro", { trial: true })).toBe("plan plan-pro is-trial");
    expect(tierClass(null)).toBe("plan");
  });
});
