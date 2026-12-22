import type { Account, SwitchProfile } from "../ipc/types";
import { hasLiveAccess } from "./accounts";

export interface SwitchPoolEntry {
  key: string;
  email: string;
  account: Account | null;
  profile: SwitchProfile;
  isCurrent: boolean;
}

/**
 * 一次切号会怎么走，和后端的判据一一对应：
 * - `hot`：Cursor 在跑、不重置机器码 → 热切，不退出 Cursor，十秒内换成新号；
 * - `reset`：勾了「切号时重置机器码」→ 退出 Cursor、换机器码、再启动；
 * - `launch`：Cursor 没在跑 → 写好登录态后把它启动起来。
 *
 * 界面上的键名、确认框正文都从这里取，三处说法不会各说各的。
 */
export type SwitchKind = "hot" | "reset" | "launch";

export function switchKind(cursorRunning: boolean, resetMachine: boolean): SwitchKind {
  if (resetMachine) return "reset";
  return cursorRunning ? "hot" : "launch";
}

export const SWITCH_ACTION_LABEL: Record<SwitchKind, string> = {
  hot: "热切上号",
  reset: "重启并换号",
  launch: "切换并启动",
};

/**
 * 热切的二次确认窗口：第一下把键变成「确认热切？」，这么久没再点就复原。
 * 热切不弹框（弹框会把「十秒换号」拖成一次对话），但也不能一碰就换掉 IDE 里正在用的号。
 */
export const HOT_SWITCH_ARM_MS = 3000;

/** 确认框正文：一句话说清这次切号对 Cursor 做什么。 */
export function switchConsequence(kind: SwitchKind, cursorRunning: boolean): string {
  switch (kind) {
    case "hot":
      return "Cursor 不会重启，十秒内换成这个号。";
    case "reset":
      return cursorRunning
        ? "会退出 Cursor、重置机器码，再重新启动。未保存的改动请先保存。"
        : "会重置机器码，然后启动 Cursor。";
    default:
      return "Cursor 没在运行，写好登录态后会自动启动它。";
  }
}

/**
 * 能不能加进切号池 / 一键切进 Cursor：有 refresh，**或**手上的 access JWT 还活着。
 *
 * 三类都能切，只是写盘前那一步不同（后端 `accounts_add_to_switch_book` 处理，前端只管放行）：
 * - 有 refresh：换一把新鲜 session 再写；
 * - `type=session` 仅会话号：同一把 JWT 写进两格（Cursor 续期后的盘上稳态）；
 * - `type=web` 仅会话号：先走一次官方 `loginDeepControl` 把 web 换成 session（无密码、无验证码、
 *   不掉原会话），号顺带升级成长期号——所以这里放行 web，切号时自动转换，不用碰 crsr。
 *
 * 只有 dead / 过期的号不放行。
 */
export function canAddToSwitchPool(account: Account, now = Date.now()): boolean {
  if (account.status === "dead") return false;
  return account.hasRefresh || hasLiveAccess(account, now);
}

/** 这个号切号时要先做一次 web→session 转换（活着的 web-only 号）。给界面提示「首次切号会多花几秒」。 */
export function switchNeedsWebConversion(account: Account, now = Date.now()): boolean {
  return (
    account.status !== "dead" &&
    !account.hasRefresh &&
    hasLiveAccess(account, now) &&
    account.accessTokenType === "web"
  );
}

/**
 * 能不能给这个号铸一把长期 `crsr_`：要一把此刻拿得出的会话，且还没有 key。
 *
 * 这是仅会话号唯一的保命动作，所以判据跟着 `hasLiveAccess` 走而不是 `hasRefresh`——
 * 恰恰是没有 refresh 的号最需要它。
 */
export function canMintApiKey(account: Account, now = Date.now()): boolean {
  if (account.status === "dead" || account.hasApiKey) return false;
  return account.hasRefresh || hasLiveAccess(account, now);
}

export function buildSwitchPool(
  profiles: SwitchProfile[],
  accounts: Account[],
  currentEmail?: string | null,
): SwitchPoolEntry[] {
  const accountByEmail = new Map(
    accounts.map((account) => [account.email.toLowerCase(), account]),
  );

  return profiles
    .map((profile): SwitchPoolEntry => {
      const key = profile.email.toLowerCase();
      return {
        key,
        email: profile.email,
        account: accountByEmail.get(key) ?? null,
        profile,
        isCurrent:
          profile.isCurrent ||
          currentEmail?.toLowerCase() === key,
      };
    })
    .sort(compareSwitchPoolEntries);
}

export function listAvailableSwitchAccounts(
  accounts: Account[],
  profiles: SwitchProfile[],
): Account[] {
  const enrolledEmails = new Set(
    profiles.map((profile) => profile.email.toLowerCase()),
  );

  return accounts
    .filter(
      (account) =>
        canAddToSwitchPool(account) &&
        !enrolledEmails.has(account.email.toLowerCase()),
    )
    .sort((left, right) => left.email.localeCompare(right.email));
}

/**
 * 切号时间倒序（池子只有这一种顺序，所以页面上不摆「排序」下拉）：
 * 当前登录置顶，可切的号按最近切换倒序，从没切过的按邮箱兜住，顺序不乱跳。
 */
function compareSwitchPoolEntries(
  left: SwitchPoolEntry,
  right: SwitchPoolEntry,
): number {
  if (left.isCurrent !== right.isCurrent) {
    return left.isCurrent ? -1 : 1;
  }

  if (left.profile.hasAuth !== right.profile.hasAuth) {
    return left.profile.hasAuth ? -1 : 1;
  }

  const leftSwitchedAt = left.profile.lastSwitchedAt
    ? Date.parse(left.profile.lastSwitchedAt)
    : 0;
  const rightSwitchedAt = right.profile.lastSwitchedAt
    ? Date.parse(right.profile.lastSwitchedAt)
    : 0;

  if (leftSwitchedAt !== rightSwitchedAt) {
    return rightSwitchedAt - leftSwitchedAt;
  }

  return left.email.localeCompare(right.email);
}

export interface UnifiedSwitchEntry {
  key: string;
  email: string;
  account: Account | null;
  profile: SwitchProfile | null;
  isCurrent: boolean;
  canSwitch: boolean;
}

/**
 * AetherHub 2.0 统一切号清单：
 * 消除「账号库」与「切号池」割裂的二次操作门槛。所有托管的 Cursor 账号与切号快照
 * 合并为一个开箱即用的换号列表。如果账号未曾写入 switch book，点击时自动完成入池并换号。
 */
export function buildUnifiedSwitchList(
  profiles: SwitchProfile[],
  accounts: Account[],
  currentEmail?: string | null,
): UnifiedSwitchEntry[] {
  const accountByEmail = new Map(
    accounts.map((a) => [a.email.toLowerCase(), a]),
  );
  const profileByEmail = new Map(
    profiles.map((p) => [p.email.toLowerCase(), p]),
  );

  const allEmails = new Set<string>();
  for (const p of profiles) allEmails.add(p.email.toLowerCase());
  for (const a of accounts) allEmails.add(a.email.toLowerCase());
  if (currentEmail) allEmails.add(currentEmail.toLowerCase());

  const entries: UnifiedSwitchEntry[] = [];

  for (const key of allEmails) {
    const prof = profileByEmail.get(key) ?? null;
    const acct = accountByEmail.get(key) ?? null;
    const email = prof?.email ?? acct?.email ?? key;
    const isCurrent =
      Boolean(prof?.isCurrent) ||
      (currentEmail ? currentEmail.toLowerCase() === key : false);

    const canSwitch = prof ? prof.hasAuth : acct ? canAddToSwitchPool(acct) : false;

    entries.push({
      key,
      email,
      account: acct,
      profile: prof,
      isCurrent,
      canSwitch,
    });
  }

  return entries.sort((left, right) => {
    if (left.isCurrent !== right.isCurrent) {
      return left.isCurrent ? -1 : 1;
    }
    if (left.canSwitch !== right.canSwitch) {
      return left.canSwitch ? -1 : 1;
    }
    const leftSwitchedAt = left.profile?.lastSwitchedAt
      ? Date.parse(left.profile.lastSwitchedAt)
      : 0;
    const rightSwitchedAt = right.profile?.lastSwitchedAt
      ? Date.parse(right.profile.lastSwitchedAt)
      : 0;
    if (leftSwitchedAt !== rightSwitchedAt) {
      return rightSwitchedAt - leftSwitchedAt;
    }
    return left.email.localeCompare(right.email);
  });
}

