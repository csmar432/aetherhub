import { describe, expect, it } from "vitest";
import type { ChannelSnapshot, GatewayStatus } from "../../ipc/types";
import { nextSetupStep, setupProgress } from "./setup";

const lane = { current: null, candidates: [], missing: [], available: [] };

function status(over: Partial<GatewayStatus> = {}): GatewayStatus {
  return { running: null, lane, channels: [], routes: {}, ...over } as unknown as GatewayStatus;
}

function channel(over: Partial<ChannelSnapshot> = {}): ChannelSnapshot {
  return { id: "chatgpt", platform: "chatgpt", label: "ChatGPT", members: [], ready: false, lane, ...over } as unknown as ChannelSnapshot;
}

describe("setupProgress", () => {
  it("没读到网关时四步都没完成，下一步是开启网关", () => {
    const done = setupProgress({ gateway: null, cursorAccounts: 0 });
    expect(done).toEqual({ gateway: false, source: false, channel: false, client: false });
    expect(nextSetupStep(done)).toBe("gateway");
  });

  it("号源：有 Cursor 账号，或任一通道挑了号", () => {
    expect(setupProgress({ gateway: status(), cursorAccounts: 2 }).source).toBe(true);
    const withMember = status({ channels: [channel({ members: [{ id: "a", label: "a@x.com" }] })] });
    expect(setupProgress({ gateway: withMember, cursorAccounts: 0 }).source).toBe(true);
    expect(setupProgress({ gateway: status({ channels: [channel()] }), cursorAccounts: 0 }).source).toBe(false);
  });

  it("通道：有就绪的通道，或 Cursor 号池有候选", () => {
    expect(setupProgress({ gateway: status({ channels: [channel({ ready: true })] }), cursorAccounts: 0 }).channel).toBe(true);
    const pooled = status({ lane: { ...lane, candidates: [{ email: "a@x.com" }] } as unknown as GatewayStatus["lane"] });
    expect(setupProgress({ gateway: pooled, cursorAccounts: 0 }).channel).toBe(true);
  });

  it("接入：任一客户端路由写了模型；跳过已完成的找下一步", () => {
    const g = status({ running: { addr: "127.0.0.1:8787" } as GatewayStatus["running"], routes: { claude: { model: "" }, codex: { model: "chatgpt/gpt-5.4" } } });
    const done = setupProgress({ gateway: g, cursorAccounts: 0 });
    expect(done.gateway).toBe(true);
    expect(done.client).toBe(true);
    expect(nextSetupStep(done)).toBe("source");
    expect(nextSetupStep({ gateway: true, source: true, channel: true, client: true })).toBeNull();
  });
});
