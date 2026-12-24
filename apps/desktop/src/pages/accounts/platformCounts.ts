/**
 * 账号页平台页签上的数：每个平台有几个号。
 *
 * 八个平台各问一次各自的列表（都是读本机库，不出网），全应用共享同一份模块单例缓存、
 * 单一事件监听与合并防抖调度——即使同页同时订阅平台总数与供应商分类数，也只发一轮查询。
 */
import { useEffect, useState } from "react";
import { accounts, antigravity, chatgpt, claude, keyProviders, kiro, qoder, zcode } from "../../ipc/api";
import { emptyProviderCats } from "../../registry/channels";
import type { AccountPlatform, ProviderCategory } from "../../shell/nav";
import { builtinPoolCategoryOf } from "./keyModel";

export type PlatformCounts = Partial<Record<AccountPlatform, number>>;
export type ProviderCategoryCounts = Record<ProviderCategory, number>;

export interface AccountCountsSnapshot {
  counts: PlatformCounts;
  providerCats: ProviderCategoryCounts;
}

const EVENT = "aetherhub:accounts-changed";
const EVENT_DEBOUNCE_MS = 40;
const MOUNT_COALESCE_MS = 100;

let snapshot: AccountCountsSnapshot = {
  counts: {},
  providerCats: emptyProviderCats(),
};

const listeners = new Set<() => void>();
let inflight: Promise<AccountCountsSnapshot> | null = null;
let rescanQueued = false;
let debounceTimer: ReturnType<typeof setTimeout> | null = null;
let lastCompletedAt = 0;

/** 每个平台怎么数。Cursor 只数没归档的：归档的号收起来了，页签上的数说的是「眼前有几个」。 */
const COUNTERS: Array<[AccountPlatform, (cats: ProviderCategoryCounts) => Promise<number>]> = [
  ["cursor", async () => (await accounts.list()).filter((a) => !a.archivedAt).length],
  ["chatgpt", async () => (await chatgpt.list()).length],
  ["kiro", async () => (await kiro.list()).length],
  ["zcode", async () => (await zcode.list()).length],
  ["qoder", async () => (await qoder.list()).length],
  ["claude", async () => (await claude.list()).length],
  ["antigravity", async () => (await antigravity.list()).length],
  [
    "provider",
    async (cats) => {
      const list = await keyProviders.list();
      for (const p of list) {
        cats[builtinPoolCategoryOf(p.apiFormat)] += 1;
      }
      return list.length;
    },
  ],
];

async function countAll(): Promise<AccountCountsSnapshot> {
  const nextCats = emptyProviderCats();
  const results = await Promise.allSettled(COUNTERS.map(([, count]) => count(nextCats)));
  const nextCounts: PlatformCounts = { ...snapshot.counts };
  let providerOk = false;
  COUNTERS.forEach(([id], i) => {
    const r = results[i]!;
    if (r.status === "fulfilled") {
      nextCounts[id] = r.value;
      if (id === "provider") providerOk = true;
    }
  });
  return {
    counts: nextCounts,
    providerCats: providerOk ? nextCats : { ...snapshot.providerCats },
  };
}

function notifyAll() {
  for (const fn of listeners) fn();
}

function triggerCountAll(): Promise<AccountCountsSnapshot> {
  if (inflight) {
    rescanQueued = true;
    return inflight;
  }
  const run = countAll()
    .then((next) => {
      snapshot = next;
      lastCompletedAt = Date.now();
      notifyAll();
      return next;
    })
    .finally(() => {
      inflight = null;
      if (rescanQueued && listeners.size > 0) {
        rescanQueued = false;
        void triggerCountAll();
      } else {
        rescanQueued = false;
      }
    });
  inflight = run;
  return run;
}

function onAccountsChangedEvent() {
  if (debounceTimer !== null) clearTimeout(debounceTimer);
  debounceTimer = setTimeout(() => {
    debounceTimer = null;
    if (listeners.size > 0) void triggerCountAll();
  }, EVENT_DEBOUNCE_MS);
}

function subscribe(listener: () => void): () => void {
  const wasEmpty = listeners.size === 0;
  listeners.add(listener);
  if (wasEmpty) {
    window.addEventListener(EVENT, onAccountsChangedEvent);
  }
  if (!inflight && Date.now() - lastCompletedAt >= MOUNT_COALESCE_MS) {
    void triggerCountAll();
  }
  return () => {
    listeners.delete(listener);
    if (listeners.size === 0) {
      window.removeEventListener(EVENT, onAccountsChangedEvent);
      if (debounceTimer !== null) {
        clearTimeout(debounceTimer);
        debounceTimer = null;
      }
      rescanQueued = false;
    }
  };
}

/** 告诉页签：号变了（加了、删了、归档了），重新数一遍。 */
export function accountsChanged(): void {
  window.dispatchEvent(new Event(EVENT));
}

export function useAccountCounts(): AccountCountsSnapshot {
  const [state, setState] = useState<AccountCountsSnapshot>(snapshot);
  useEffect(() => {
    setState(snapshot);
    return subscribe(() => setState(snapshot));
  }, []);
  return state;
}

export function usePlatformCounts(): PlatformCounts {
  return useAccountCounts().counts;
}

export function useProviderCategoryCounts(): ProviderCategoryCounts {
  return useAccountCounts().providerCats;
}
