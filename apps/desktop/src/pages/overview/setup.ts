/**
 * 首次使用的四步：每一步完成没有，全从现有的数推出来（网关状态、Cursor 账号数、通道、客户端路由），
 * 不另记一份「做过没」—— 用户在别的页做完了，回到概览自然打上勾；做了又撤掉，勾也跟着没。
 */
import type { GatewayStatus } from "../../ipc/types";
import { usableCandidate } from "../../gateway/channels";

export type SetupStepId = "gateway" | "source" | "channel" | "client";

export const SETUP_ORDER: SetupStepId[] = ["gateway", "source", "channel", "client"];

export interface SetupFacts {
  /** 还没读到时是 null：四步都按没完成算，读到了再打勾。 */
  gateway: GatewayStatus | null;
  /** 没归档的 Cursor 账号数。 */
  cursorAccounts: number;
  /** 全平台账号总数（缺省时回退 cursorAccounts）。 */
  totalAccounts?: number;
}

export function setupProgress({ gateway, cursorAccounts, totalAccounts }: SetupFacts): Record<SetupStepId, boolean> {
  const channels = gateway?.channels ?? [];
  const accountsCount = totalAccounts ?? cursorAccounts;
  const cursorReady = (gateway?.lane?.candidates ?? []).some((c) => !c.state || usableCandidate(c));
  return {
    gateway: Boolean(gateway?.running),
    source: accountsCount > 0 || channels.some((c) => (c.members?.length ?? 0) > 0),
    channel: channels.some((c) => c.ready) || cursorReady,
    client: Object.values(gateway?.routes ?? {}).some((r) => Boolean(r?.model?.trim())),
  };
}

/** 第一处没完成的：标成「下一步」。四步都完成了是 null。 */
export function nextSetupStep(done: Record<SetupStepId, boolean>): SetupStepId | null {
  return SETUP_ORDER.find((id) => !done[id]) ?? null;
}
