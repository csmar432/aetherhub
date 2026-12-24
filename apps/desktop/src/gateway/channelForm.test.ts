import { describe, expect, it } from "vitest";
import type { PlatformAccountView } from "../ipc/types";
import {
  accountState,
  channelNames,
  defaultPicks,
  MAX_SLUG_LEN,
  normalizeSlug,
  slugProblem,
  suggestChannel,
  suggestLabel,
  suggestSlug,
} from "./channelForm";

const acct = (id: string, over: Partial<PlatformAccountView> = {}): PlatformAccountView => ({
  id,
  label: `${id}@x.com`,
  enabled: true,
  usable: true,
  channels: [],
  ...over,
});

describe("channel prefixes", () => {
  it("follows the same rules as the gateway", () => {
    expect(slugProblem("claude-work", "claude", [])).toBeNull();
    expect(slugProblem("claude", "claude", []), "自己平台的名字能用").toBeNull();
    expect(slugProblem("codex", "chatgpt", []), "自己平台的别名也能用").toBeNull();
    expect(slugProblem("kiro", "claude", [], () => "Kiro")).toContain("Kiro 的前缀");
    expect(slugProblem("glm", "claude", [])).toContain("前缀");
    expect(slugProblem("cursor", "claude", [])).toContain("保留");
    expect(slugProblem("a/b", "claude", [])).toContain("小写字母");
    expect(slugProblem("中文", "claude", [])).toContain("小写字母");
    expect(slugProblem("-x", "claude", [])).toContain("连字符");
    expect(slugProblem("", "claude", [])).toContain("不能为空");
    expect(slugProblem("a".repeat(33), "claude", [])).toContain("32");
    expect(slugProblem("Claude", "claude", ["claude"])).toContain("已经有");
  });

  it("normalizes what people type", () => {
    expect(normalizeSlug(" Claude Work/ ")).toBe("claude-work");
  });

  it("suggests the platform name first, then numbered ones", () => {
    expect(suggestSlug("claude", [])).toBe("claude");
    expect(suggestSlug("claude", ["claude", "claude-2"])).toBe("claude-3");
    expect(suggestLabel("Claude", 0)).toBe("Claude");
    expect(suggestLabel("Claude", 1)).toBe("Claude 2");
  });

  it("caps the input at the same length the rule allows", () => {
    // 前缀输入框的 maxLength 用的就是它：敲得进去的长度和规则一致，不会敲到第 33 个字才报错。
    expect(MAX_SLUG_LEN).toBe(32);
    expect(slugProblem("a".repeat(MAX_SLUG_LEN), "claude", [])).toBeNull();
  });

  it("re-suggests name and prefix for whichever platform is picked", () => {
    const existing = [
      { id: "claude-work", platform: "claude" },
      { id: "kiro", platform: "kiro" },
    ];
    // 已经有一条 Claude 通道：`claude/` 是它的别名，新的一条不去抢，从 claude-2 起。
    expect(suggestChannel("claude", "Claude", existing)).toEqual({ label: "Claude 2", slug: "claude-2" });
    expect(suggestChannel("kiro", "Kiro", existing)).toEqual({ label: "Kiro 2", slug: "kiro-2" });
    expect(suggestChannel("zcode", "ZCode", existing)).toEqual({ label: "ZCode", slug: "zcode" });
  });
});

describe("where else an account is", () => {
  it("names the channels instead of showing their ids", () => {
    const channels = [
      { id: "claude-work", label: "工作" },
      { id: "claude-home", label: "个人" },
    ];
    expect(channelNames(["claude-work", "Claude-Home"], channels)).toEqual(["工作", "个人"]);
    // 刚删掉、列表还没刷新的通道：照写 id，不留空。
    expect(channelNames(["claude-gone"], channels)).toEqual(["claude-gone"]);
  });
});

describe("picking accounts", () => {
  it("pre-selects usable accounts that are in no channel yet", () => {
    const list = [acct("a"), acct("b", { channels: ["claude"] }), acct("c", { enabled: false }), acct("d", { usable: false })];
    expect(defaultPicks(list)).toEqual(["a"]);
  });

  it("describes each account in one word", () => {
    expect(accountState(acct("a")).text).toBe("可用");
    expect(accountState(acct("a", { enabled: false })).text).toBe("已暂停");
    expect(accountState(acct("a", { usable: false })).tone).toBe("warn");
  });
});
