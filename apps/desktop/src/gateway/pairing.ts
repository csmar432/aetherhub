/**
 * Mesh 出借与配对码的前端整理。
 *
 * 配对码的规则与 Rust 一侧 `aetherhub_mesh::e2e::normalize_pairing_code` 完全一致：
 * 16 个字符，来自 25 个不易看错的字母数字；大小写、空格、连字符、`NX` 前缀都容忍。
 *
 * 字母表去掉了 0/O、1/I/L、S、B、A、D、E、U。改这里必须同步改 Rust 那边。
 */

export const PAIRING_ALPHABET = "23456789CFGHJKMNPQRTVWXYZ";
export const PAIRING_LEN = 16;

/** 输入 → 16 位规范化秘密；字符或长度不对返回 null。 */
export function normalizePairingCode(input: string): string | null {
  let s = input.replace(/[\s_-]/g, "").toUpperCase();
  if (s.length === PAIRING_LEN + 2 && s.startsWith("NX")) s = s.slice(2);
  if (s.length !== PAIRING_LEN) return null;
  for (const c of s) if (!PAIRING_ALPHABET.includes(c)) return null;
  return s;
}

/** 16 位秘密 → `NX-XXXX-XXXX-XXXX-XXXX`。 */
export function formatPairingCode(secret: string): string {
  const groups = secret.match(/.{1,4}/g) ?? [];
  return `NX-${groups.join("-")}`;
}

/** 输入框里实时整理：大写，只留字母数字和连字符。 */
export function cleanPairingInput(raw: string): string {
  return raw.toUpperCase().replace(/[^A-Z0-9-]/g, "");
}

/** 已填了几位有效字符（用于输入框右侧的计数，不含前缀与分隔符）。 */
export function pairingProgress(input: string): number {
  let raw = input.trim().toUpperCase();
  if (raw.startsWith("NX-")) raw = raw.slice(3);
  let s = raw.replace(/[\s_-]/g, "");
  if (s.length > PAIRING_LEN && s.startsWith("NX")) s = s.slice(2);
  return Math.min(s.length, PAIRING_LEN);
}

/** 出借时远端并发上限的常用档位。 */
export const LEND_CONCURRENCY: readonly number[] = [1, 2, 4, 8];

/**
 * 并发上限的选项：常用的四档，再加上这条通道眼下的值。旧版本或手改配置留下的 3、6 这种不在四档里的数
 * 也得作为一个选项摆出来、并且是选中的那个：不然打开「管理出借」看不出现在是几路，
 * 再生成一次配对码就被悄悄改成了别的档。
 */
export function concurrencyChoices(current?: number | null): number[] {
  const set = new Set(LEND_CONCURRENCY);
  if (current != null && Number.isInteger(current) && current > 0) set.add(current);
  return [...set].sort((a, b) => a - b);
}

/** 配对码还剩几秒（参数都是秒级时间戳）。过期了是 0，不会是负数。 */
export function secondsLeft(expiresAt: number, nowSecs: number): number {
  return Math.max(0, Math.floor(expiresAt - nowSecs));
}

/** 剩余秒数 → `09:58`。 */
export function countdownText(secs: number): string {
  const s = Math.max(0, Math.floor(secs));
  return `${String(Math.floor(s / 60)).padStart(2, "0")}:${String(s % 60).padStart(2, "0")}`;
}
