/**
 * 假的 `@tauri-apps/api/core`：按命令名回 fixtures。
 *
 * 数据只求形状对、数量够看版式：几种状态的号、开着的网关、
 * 一份本地网关的模型目录。想看空态，在地址上加 `&empty=1`。
 */
import { TRY_EVENT, type LocalModel, type TryEvent, type TryFrame } from "../src/ipc/models";
import { emitMock } from "./mock-event";
import { fakeImageSrc, handlePlayground } from "./mock-playground";
import type {
  Account,
  AccountBilling,
  AccountUsage,
  ActivityEntry,
  AppStatus,
  AuthBackup,
  ChatGptAccount,
  ChatGptBilling,
  ChatGptUsage,
  ChannelMember,
  ChannelSnapshot,
  ClientRoute,
  ClientState,
  DeviceAccount,
  GatewayCandidate,
  GatewayLane,
  GatewayStatus,
  KeyProvider,
  LocalBackup,
  PlatformAccountView,
  RequestLogEntry,
  Overview,
  CrsrStatus,
  SubKeyInput,
  SubKeyPatch,
  SubKeyStatement,
  SubKeyView,
  SwitchProfile,
  SwitchProgress,
  UsageDay,
  UsageHour,
  UsageSummary,
} from "../src/ipc/types";

const q = new URLSearchParams(location.search);
const EMPTY = q.get("empty") === "1";
/** `&nocursor=1`：本机找不到 Cursor —— 看设置页顶上的横幅和「只读」降级长什么样。 */
const NO_CURSOR = q.get("nocursor") === "1";

const NOW = Date.now();
const H = 3_600_000;
const D = 24 * H;
const iso = (msAgo: number) => new Date(NOW - msAgo).toISOString();

// ── 账号 ────────────────────────────────────────────────────────────────────

/** 本地零点：mock 里「今天」的窗口从这儿起，和真实链路（前端递给 Rust 的那一刻）同一个口径。 */
const DAY_START = (() => {
  const d = new Date(NOW);
  d.setHours(0, 0, 0, 0);
  return d.getTime();
})();

const usage = (over: Partial<AccountUsage>): AccountUsage => ({
  fetchedAt: iso(20 * 60_000),
  plan: "pro",
  subscriptionStatus: "active",
  cycleStart: NOW - 12 * D,
  cycleEnd: NOW + 18 * D,
  totalPercentUsed: 42,
  autoPercentUsed: 12,
  apiPercentUsed: 61,
  // breakdown 三项都是消费分量；额度上限是 plan.limit。
  includedCents: 840,
  bonusCents: 0,
  spendCents: 840,
  planLimitCents: 2000,
  inputTokens: 4_180_000,
  outputTokens: 612_000,
  cacheReadTokens: 2_900_000,
  cacheWriteTokens: 380_000,
  byModel: [
    { model: "claude-sonnet-5", tier: 1, cents: 512, input: 2_100_000, output: 380_000, cacheRead: 1_800_000, cacheWrite: 240_000 },
    { model: "gpt-5.6-sol-max-fast", tier: 1, cents: 188, input: 900_000, output: 120_000, cacheRead: 600_000, cacheWrite: 90_000 },
    { model: "composer-2.5-fast", tier: 2, cents: 96, input: 980_000, output: 92_000, cacheRead: 420_000, cacheWrite: 40_000 },
    { model: "claude-opus-5", tier: 1, cents: 44, input: 200_000, output: 20_000, cacheRead: 80_000, cacheWrite: 10_000 },
  ],
  // 刷用量时多问的两个时间窗：今天、近 7 天。
  today: {
    start: DAY_START,
    end: NOW,
    cents: 118,
    inputTokens: 520_000,
    outputTokens: 71_000,
    cacheReadTokens: 310_000,
    cacheWriteTokens: 42_000,
    byModel: [
      { model: "claude-sonnet-5", tier: 1, cents: 96, input: 400_000, output: 60_000, cacheRead: 280_000, cacheWrite: 36_000 },
      { model: "composer-2.5-fast", tier: 2, cents: 22, input: 120_000, output: 11_000, cacheRead: 30_000, cacheWrite: 6_000 },
    ],
  },
  week: {
    start: DAY_START - 6 * D,
    end: NOW,
    cents: 466,
    inputTokens: 2_300_000,
    outputTokens: 340_000,
    cacheReadTokens: 1_500_000,
    cacheWriteTokens: 210_000,
    byModel: [
      { model: "claude-sonnet-5", tier: 1, cents: 288, input: 1_200_000, output: 210_000, cacheRead: 1_000_000, cacheWrite: 140_000 },
      { model: "gpt-5.6-sol-max-fast", tier: 1, cents: 110, input: 600_000, output: 80_000, cacheRead: 400_000, cacheWrite: 50_000 },
      { model: "composer-2.5-fast", tier: 2, cents: 68, input: 500_000, output: 50_000, cacheRead: 100_000, cacheWrite: 20_000 },
    ],
  },
  bot: { percentUsed: 30, resetAt: NOW + 3 * D, hasAvailable: true, access: "granted", planLabel: "Pro" },
  ...over,
});

const billing = (over: Partial<AccountBilling>): AccountBilling => ({
  fetchedAt: iso(40 * 60_000),
  currency: "usd",
  collectionMethod: "charge_automatically",
  subscriptionStatus: "active",
  interval: "month",
  currentPeriodStart: NOW - 12 * D,
  currentPeriodEnd: NOW + 18 * D,
  cancelAtPeriodEnd: false,
  items: [{ name: "Cursor Pro", interval: "month", unitAmount: 2000, quantity: 1, currency: "usd" }],
  listPrice: 2000,
  currentAmount: 2000,
  discountState: "none",
  invoices: [
    {
      number: "INV-1",
      created: NOW - 12 * D,
      status: "paid",
      description: "Cursor Pro",
      subtotal: 2000,
      total: 1000,
      amountDue: 0,
      amountPaid: 1000,
      currency: "usd",
      discounts: [{ name: "Referred by a friend", amountOff: 1000, duration: "once", currency: "usd" }],
      lines: [{ description: "1 × Cursor Pro (at $20.00 / month)", amount: 2000, quantity: 1 }],
    },
  ],
  ...over,
});

const account = (over: Partial<Account> & { email: string }): Account => ({
  id: over.email,
  source: "local",
  status: "active",
  tags: [],
  codeChannel: "auto",
  hasRefresh: true,
  hasAccess: false,
  hasPassword: true,
  hasEmailPassword: false,
  hasRecoveryEmail: false,
  hasApiKey: false,
  createdAt: iso(9 * D),
  updatedAt: iso(H),
  lastCheckedAt: iso(20 * 60_000),
  seq: 0,
  availability: "long_lived",
  ...over,
});

export const ACCOUNTS: Account[] = EMPTY
  ? []
  : [
      // 按需计费三种形态各来一个（不封顶 / 有上限 / 没开），末行才看得出真实光景。
      account({ email: "arvid.pfeffer@outlook.com", createdAt: iso(15 * 60_000), note: "主力", tags: ["主力"], hasApiKey: true, usage: usage({ onDemandEnabled: true, onDemandUsedCents: 2115, creditGrantTotalCents: 10000, creditGrantUsedCents: 0, creditGrantRemainingCents: 10000 }), billing: billing({}) }),
      account({ email: "mara.quill@outlook.com", createdAt: iso(3 * H), source: "purchased", usage: usage({ totalPercentUsed: 91, apiPercentUsed: 97, autoPercentUsed: 80, onDemandEnabled: true, onDemandUsedCents: 315, onDemandLimitCents: 5000, creditGrantTotalCents: 2500, creditGrantUsedCents: 400, creditGrantRemainingCents: 2100 }) }),
      account({
        email: "tobias.rennick@outlook.com",
        createdAt: iso(1 * D),
        source: "purchased",
        usage: usage({ plan: "ultra", totalPercentUsed: 8, apiPercentUsed: 3, autoPercentUsed: 5 }),
        billing: billing({
          items: [{ name: "Cursor Ultra", interval: "month", unitAmount: 20000, quantity: 1, currency: "usd" }],
          listPrice: 20000,
          currentAmount: 0,
          discountState: "active",
          discount: {
            state: "active",
            name: "SuperGrok Heavy",
            amountOff: 20000,
            currency: "usd",
            duration: "repeating",
            durationInMonths: 6,
            startsAt: NOW - 20 * D,
            endsAt: NOW + 160 * D,
          },
          invoices: [
            {
              number: "INV-U1",
              created: NOW - 20 * D,
              status: "paid",
              description: "Cursor Ultra",
              subtotal: 20000,
              total: 0,
              amountDue: 0,
              amountPaid: 0,
              currency: "usd",
              discounts: [{ name: "SuperGrok Heavy", amountOff: 20000, duration: "repeating", durationInMonths: 6, currency: "usd" }],
              lines: [{ description: "1 × Cursor Ultra (at $200.00 / month)", amount: 20000, quantity: 1 }],
            },
          ],
        }),
      }),
      account({ email: "junko.hale@outlook.com", createdAt: iso(2 * D), source: "local", status: "needs_login", hasRefresh: false, availability: "logged_out", usage: null }),
      // IDE 会话的号：此刻能用，到期就掉；卡上不算问题，分布条里单独一段。
      account({ email: "sunniva.brekke@outlook.com", createdAt: iso(4 * D), hasRefresh: false, hasAccess: true, accessTokenType: "session", accessExpiresAt: iso(-2 * D), availability: "ide_session", usage: usage({ totalPercentUsed: 34, apiPercentUsed: 40, autoPercentUsed: 30 }) }),
      // 归档的号：默认不出现，「已归档」视图里能取回。
      account({ email: "old.batch.01@outlook.com", createdAt: iso(15 * D), source: "purchased", status: "dead", availability: "dead", archivedAt: iso(3 * D), usage: usage({ totalPercentUsed: 100, apiPercentUsed: 100, autoPercentUsed: 100 }) }),
      account({ email: "old.batch.02@outlook.com", createdAt: iso(18 * D), source: "purchased", archivedAt: iso(3 * D), usage: usage({ totalPercentUsed: 12 }) }),
      // 这个号当天就回血：末行的倒计时会换成钟点。
      account({ email: "pilar.osei@outlook.com", createdAt: iso(7 * D), source: "local", usage: usage({ totalPercentUsed: 100, apiPercentUsed: 100, autoPercentUsed: 100, bot: { percentUsed: 100, resetAt: NOW + 5 * H, hasAvailable: false, access: "granted" } }) }),
      account({ email: "wen.abernathy@outlook.com", createdAt: iso(10 * D), usage: undefined, lastCheckedAt: null }),
    ];

const chatgptUsage = (over: Partial<ChatGptUsage> = {}): ChatGptUsage => ({
  primary: { usedPercent: 28, resetAtMs: NOW + 4 * H + 50 * 60_000, windowMinutes: 300 },
  secondary: { usedPercent: 55, resetAtMs: NOW + 6 * D + 21 * H, windowMinutes: 10080 },
  planType: "pro",
  checkedAt: iso(21 * 60_000),
  source: "wham/usage",
  allowed: true,
  limitReached: false,
  userId: "user-preview",
  additional: [
    {
      name: "GPT-5.3-Codex-Spark",
      feature: "codex_bengalfox",
      allowed: true,
      limitReached: false,
      primary: { usedPercent: 100, resetAtMs: NOW + 4 * H + 50 * 60_000, windowMinutes: 300 },
      secondary: { usedPercent: 96, resetAtMs: NOW + 6 * D + 17 * H, windowMinutes: 10080 },
    },
  ],
  credits: { hasCredits: false, unlimited: false, overageLimitReached: false, balance: "0", resetAvailable: 0 },
  ...over,
});

const chatgptAccount = (over: Partial<ChatGptAccount> & { email: string }): ChatGptAccount => ({
  id: over.email,
  accountRef: `acct_${over.email.replace(/[^a-z0-9]/g, "").slice(0, 16)}`,
  planType: "pro",
  userId: "user-preview",
  organizationId: "org-personal",
  organizationTitle: "Personal",
  status: "active",
  enabled: true,
  note: null,
  usage: chatgptUsage(),
  billing: {
    planType: "pro",
    subscriptionPlan: "chatgptproplan",
    hasActiveSubscription: true,
    expiresAt: new Date(NOW + 12 * D).toISOString(),
    willRenew: true,
    billingPeriod: "monthly",
    checkedAt: iso(21 * 60_000),
    source: "accounts/check",
  } satisfies ChatGptBilling,
  lastCheckedAt: iso(21 * 60_000),
  lastError: null,
  hasRefresh: true,
  accessExpiresAt: new Date(NOW + 8 * D).toISOString(),
  createdAt: iso(23 * D),
  updatedAt: iso(21 * 60_000),
  traffic: { requests: 1600, tokens: 12_000_000, errors: 4, days: 90 },
  ...over,
});

export const CHATGPT_ACCOUNTS: ChatGptAccount[] = EMPTY
  ? []
  : [
      chatgptAccount({
        email: "arvid.pfeffer@outlook.com",
        userId: "fb87c718-66c5-4169-a66f-06fe7c3c2471",
        traffic: { requests: 1600, tokens: 12_000_000, errors: 2, days: 90 },
      }),
      chatgptAccount({
        email: "mara.quill@outlook.com",
        userId: "31570e240-4eedd-4e566-b8ee-e7314ffc",
        planType: "plus",
        billing: {
          planType: "plus",
          subscriptionPlan: "chatgptplusplan",
          hasActiveSubscription: true,
          expiresAt: new Date(NOW + 6 * D).toISOString(),
          willRenew: null,
          billingPeriod: "monthly",
          checkedAt: iso(21 * 60_000),
          source: "accounts/check",
        },
        usage: chatgptUsage({
          primary: { usedPercent: 63, resetAtMs: NOW + 6 * D + 15 * H, windowMinutes: 300 },
          secondary: { usedPercent: 96, resetAtMs: NOW + 6 * D + 17 * H, windowMinutes: 10080 },
          additional: [
            {
              name: "GPT-5.3-Codex-Spark",
              feature: "codex_bengalfox",
              allowed: true,
              limitReached: false,
              primary: { usedPercent: 100, resetAtMs: NOW + 4 * H + 50 * 60_000, windowMinutes: 300 },
              secondary: { usedPercent: 96, resetAtMs: NOW + 6 * D + 17 * H, windowMinutes: 10080 },
            },
          ],
        }),
        traffic: { requests: 1300, tokens: 11_800_000, errors: 1, days: 90 },
      }),
    ];

// ── 切号 ────────────────────────────────────────────────────────────────────

const OVERVIEW: Overview = {
  current: EMPTY
    ? null
    : {
        email: "arvid.pfeffer@outlook.com",
        membership: "pro",
        signupType: "Auth_0",
        subscriptionStatus: "active",
        hasAccessToken: true,
        hasRefreshToken: true,
        keyCount: 6,
      },
  machineIdShort: "3f9a…c1e2",
  machineIdOwner: EMPTY ? null : "arvid.pfeffer@outlook.com",
  hasOriginalMachine: true,
  cursorRunning: true,
  // `writable` 要给 true，否则整页降级只读 —— 预览里看到的就永远是那条琥珀横幅加一列灰按钮。
  check: NO_CURSOR
    ? {
        dbPresent: false,
        tablePresent: false,
        presentKeys: [],
        missingKeys: [],
        unknownAuthKeys: [],
        driftAuthKeys: [],
        cursorVersion: null,
        writable: false,
        blockedReason: "没找到 Cursor 的登录态库，切号功能不可用。",
      }
    : {
        dbPresent: true,
        tablePresent: true,
        presentKeys: ["cursorAuth/accessToken", "cursorAuth/refreshToken", "cursorAuth/cachedEmail"],
        missingKeys: [],
        unknownAuthKeys: [],
        driftAuthKeys: [],
        cursorVersion: "3.19.13",
        writable: true,
        blockedReason: null,
      },
};

const profile = (email: string, i: number, over: Partial<SwitchProfile> = {}): SwitchProfile => ({
  id: `p${i}`,
  email,
  membership: null,
  note: null,
  machineIds: {
    "telemetry.machineId": "3f9a".padEnd(64, "0"),
    "telemetry.macMachineId": "aa".padEnd(64, "1"),
    "telemetry.devDeviceId": "0f6a8a6e-0000-4000-8000-000000000000",
    "telemetry.sqmId": "{00000000-0000-0000-0000-000000000000}",
  },
  createdAt: iso((i + 3) * D),
  updatedAt: iso(H),
  lastSwitchedAt: null,
  hasAuth: true,
  isCurrent: false,
  ...over,
});

// 切号池是账号总库的显式子集。
const PROFILES: SwitchProfile[] = ACCOUNTS.slice(0, 3).map((a, i) =>
  profile(a.email, i, {
    membership: a.usage?.plan ?? null,
    note: a.note ?? null,
    lastSwitchedAt: i === 0 ? iso(2 * H) : null,
    isCurrent: i === 0,
  }),
);
if (!EMPTY) {
  // 历史切号档可能还在，但总账号库已经删了它。用来核对“未托管账号”抽屉的降级形态。
  PROFILES.push(
    profile("history.only@example.com", PROFILES.length, {
      membership: "pro",
      lastSwitchedAt: iso(12 * D),
    }),
  );
}
let profileSequence = PROFILES.length;

function storeProfile(email: string): SwitchProfile {
  const existing = PROFILES.find((entry) =>
    entry.email.localeCompare(email, undefined, { sensitivity: "accent" }) === 0
  );
  if (existing) {
    existing.hasAuth = true;
    existing.updatedAt = new Date().toISOString();
    return existing;
  }

  const sourceAccount = ACCOUNTS.find((entry) => entry.email === email);
  const stored = profile(email, profileSequence, {
    membership: sourceAccount?.usage?.plan ?? sourceAccount?.membership ?? null,
    note: sourceAccount?.note ?? null,
  });
  profileSequence += 1;
  PROFILES.push(stored);
  return stored;
}

const BACKUPS: AuthBackup[] = [
  { id: "b1", email: "arvid.pfeffer@outlook.com", createdAt: iso(2 * H), reason: "pre-switch" },
  { id: "b2", email: "mara.quill@outlook.com", createdAt: iso(3 * D), reason: "manual" },
];

// ── 本地备份（~/.roviix/backups）────────────────────────────────────────────

const LOCAL_BACKUP_DIR = "/Users/me/.roviix/backups";

function localBackup(msAgo: number, reason: LocalBackup["reason"], sizeBytes: number): LocalBackup {
  const stamp = iso(msAgo).replace(/[-:]/g, "").replace(/\.\d{3}Z$/, "Z");
  const fileName = reason === "manual" ? `nexus-${stamp}.db` : `nexus-${stamp}-${reason}.db`;
  return { fileName, path: `${LOCAL_BACKUP_DIR}/${fileName}`, reason, createdAt: iso(msAgo), sizeBytes };
}

const LOCAL_BACKUPS: LocalBackup[] = EMPTY
  ? []
  : [
      localBackup(3 * H, "pre-restore", 418 * 1024),
      localBackup(D, "manual", 412 * 1024),
      localBackup(9 * D, "manual", 377 * 1024),
    ];

// ── 网关 ────────────────────────────────────────────────────────────────────

/**
 * 网关能看到的号（有来源能给凭证的）。名单（`ROSTER`）决定哪些真进队；
 * 剩下的在快照里是 `available`。预览里加 / 移都会改这份名单，刷新页面就复原。
 */
const GATEWAY_SEEN: Array<Omit<GatewayCandidate, "state">> = EMPTY
  ? []
  : [
      { label: "arvid.pfeffer@outlook.com", source: "cursor_login", pinned: true, storedId: null, percentUsed: 42 },
      { label: "mara.quill@outlook.com", source: "stored", pinned: false, storedId: "mara.quill@outlook.com", percentUsed: 91 },
      { label: "tobias.rennick@outlook.com", source: "stored", pinned: false, storedId: "tobias.rennick@outlook.com", percentUsed: 8 },
      { label: "pilar.osei@outlook.com", source: "stored", pinned: false, storedId: "pilar.osei@outlook.com", percentUsed: 100 },
      { label: "wen.abernathy@outlook.com", source: "stored", pinned: false, storedId: "wen.abernathy@outlook.com", percentUsed: null },
    ];

const STATE_OF: Record<string, GatewayCandidate["state"]> = {
  "arvid.pfeffer@outlook.com": { kind: "current" },
  "mara.quill@outlook.com": { kind: "quota_line" },
  "pilar.osei@outlook.com": { kind: "exhausted", reason: "额度用尽", retryInSecs: 1500 },
};

// 三个进队、一个名单里有但网关看不到（junko 待登录），其余两个可添加。
const ROSTER = new Set<string>(
  EMPTY ? [] : ["arvid.pfeffer@outlook.com", "mara.quill@outlook.com", "pilar.osei@outlook.com", "junko.hale@outlook.com"],
);

function laneSnapshot(): GatewayLane {
  const candidates = GATEWAY_SEEN.filter((c) => ROSTER.has(c.label)).map((c) => ({ ...c, state: STATE_OF[c.label] ?? { kind: "ready" as const } }));
  const seen = new Set(GATEWAY_SEEN.map((c) => c.label));
  return {
    current: candidates.find((c) => c.state.kind === "current")?.label ?? null,
    candidates,
    missing: [...ROSTER].filter((e) => !seen.has(e)),
    available: GATEWAY_SEEN.filter((c) => !ROSTER.has(c.label)).map((c) => ({ label: c.label, source: c.source, pinned: c.pinned, percentUsed: c.percentUsed })),
  };
}

const GATEWAY: GatewayStatus = {
  running: EMPTY
    ? null
    : {
        addr: "127.0.0.1:8787",
        baseUrl: "http://127.0.0.1:8787",
        startedAt: iso(40 * 60_000),
      },
  settings: { port: 8787, bindHost: "127.0.0.1", autostart: false, forceModel: null, defaultChannel: "cursor" },
  restartNeeded: false,
  apiKeySet: true,
  lane: laneSnapshot(),
  // 用户建的通道在下面的 `channelSnapshots()` 里现算。
  channels: [],
  mediaJobs: [],
  routes: EMPTY
    ? {}
    : {
        claude: { model: "cursor/claude-sonnet-5", opus: "cursor/claude-opus-5", haiku: "provider/deepseek-v4-flash" },
        opencode: { model: "cursor/gpt-5.6-sol" },
      },
};

// ── 供应商（API Key）───────────────────────────────────────────────────────

const PROVIDERS: KeyProvider[] = EMPTY
  ? []
  : [
      {
        id: "p-deepseek",
        name: "DeepSeek",
        website: "https://api-docs.deepseek.com",
        baseUrl: "https://api.deepseek.com/anthropic",
        apiFormat: "anthropic",
        authField: "auth_token",
        models: ["deepseek-v4-pro", "deepseek-v4-flash"],
        enabled: true,
        keyTail: "3f9a",
        createdAt: iso(3 * D),
        updatedAt: iso(3 * D),
      },
      {
        id: "p-wasu",
        name: "Wasu",
        website: null,
        baseUrl: "https://token.wasu.cn/v1",
        apiFormat: "openai_chat",
        authField: "auth_token",
        models: ["deepseek-v4-flash", "kimi-k3", "qwen3.8-max", "glm-5.2"],
        enabled: true,
        keyTail: "a1b2",
        createdAt: iso(2 * D),
        updatedAt: iso(2 * D),
      },
    ];

const PROVIDER_STATE: Record<string, GatewayCandidate["state"]> = {
  DeepSeek: { kind: "current" },
  Wasu: { kind: "cooled", models: ["deepseek-v4-flash"], secsLeft: 42 },
};

function gatewayStatus(): GatewayStatus {
  return { ...GATEWAY, lane: laneSnapshot(), channels: channelSnapshots() };
}

/** 最近请求明细：一次按路由换了模型的 Claude Code、一次供应商接力、一次口令不对的 Codex。 */
const REQUESTS: RequestLogEntry[] = EMPTY
  ? []
  : [
      { id: 9, at: iso(40_000), client: "claude", dialect: "anthropic", stream: true, requested: "claude-sonnet-4-6", target: "cursor/claude-sonnet-5", channel: "cursor", account: "arvid.pfeffer@outlook.com", routed: "claude-sonnet-5", ok: true, status: 200, kind: null, error: null, inputTokens: 18_420, outputTokens: 912, cacheReadTokens: 16_004, ttftMs: 910, durationMs: 8_120, attempt: 1 },
      { id: 8, at: iso(95_000), client: "claude", dialect: "anthropic", stream: true, requested: "claude-haiku-4-5", target: "provider/deepseek-v4-flash", channel: "provider", account: "DeepSeek", routed: "deepseek-v4-flash", ok: true, status: 200, kind: null, error: null, inputTokens: 1_220, outputTokens: 36, cacheReadTokens: 0, ttftMs: 420, durationMs: 690, attempt: 2 },
      { id: 7, at: iso(96_000), client: "claude", dialect: "anthropic", stream: true, requested: "claude-haiku-4-5", target: "provider/deepseek-v4-flash", channel: "provider", account: "Wasu", routed: null, ok: false, status: 429, kind: "rate_limit", error: "供应商「Wasu」回了 429：Rate limit reached for deepseek-v4-flash", inputTokens: 0, outputTokens: 0, cacheReadTokens: 0, ttftMs: null, durationMs: 180, attempt: 1 },
      { id: 6, at: iso(6 * 60_000), client: "codex", dialect: "responses", stream: true, requested: "gpt-5.4", target: null, channel: null, account: null, routed: null, ok: false, status: 401, kind: "auth", error: "口令不对：客户端配置里的 key 和网关现在的口令不一致（换过口令的话要重新接入）", inputTokens: 0, outputTokens: 0, cacheReadTokens: 0, ttftMs: null, durationMs: 0, attempt: 1 },
      { id: 5, at: iso(14 * 60_000), client: "opencode", dialect: "openai", stream: true, requested: "gpt-5.6-sol", target: "cursor/gpt-5.6-sol", channel: "cursor", account: "arvid.pfeffer@outlook.com", routed: "gpt-5.6-sol", ok: true, status: 200, kind: null, error: null, inputTokens: 6_310, outputTokens: 1_422, cacheReadTokens: 0, ttftMs: 1_300, durationMs: 11_800, attempt: 1 },
      { id: 4, at: iso(31 * 60_000), client: null, dialect: "openai", stream: false, requested: "claude-opus-5", target: null, channel: "cursor", account: "mara.quill@outlook.com", routed: null, ok: false, status: 402, kind: "quota", error: "You've hit your usage limit for claude-opus-5.", inputTokens: 0, outputTokens: 0, cacheReadTokens: 0, ttftMs: null, durationMs: 340, attempt: 1 },
    ];

const base = (id: string, email: string, extra: Partial<DeviceAccount>): DeviceAccount => ({
  id,
  accountRef: email,
  email,
  planType: null,
  status: "active",
  enabled: true,
  note: null,
  lastCheckedAt: iso(5 * 60_000),
  lastError: null,
  hasRefresh: true,
  accessExpiresAt: new Date(NOW + 20 * H).toISOString(),
  label: email,
  createdAt: iso(20 * D),
  updatedAt: iso(5 * 60_000),
  ...extra,
});

const KIRO_ACCOUNTS: DeviceAccount[] = EMPTY
  ? []
  : [
      base("k1", "ada@kiro.dev", {
        planType: "Kiro Pro",
        authMethod: "social",
        kiroUsage: {
          subscriptionTitle: "Kiro Pro",
          email: "ada@kiro.dev",
          baseUsed: 420,
          baseLimit: 1000,
          used: 420,
          limit: 1000,
          percent: 42,
          resetAt: new Date(NOW + 9 * D).toISOString(),
          trialUsed: null,
          trialLimit: null,
          trialExpiresAt: null,
          bonusUsed: null,
          bonusLimit: null,
          overageEnabled: false,
          checkedAt: iso(8 * 60_000),
        },
      }),
    ];

const ZCODE_ACCOUNTS: DeviceAccount[] = EMPTY
  ? []
  : [
      base("z1", "lin@z.ai", {
        plan: "coding-plan",
        provider: "zai",
        family: "zai-individual-coding-plan",
        hasApiKey: true,
        keyHint: "sk-z9ab",
        hasRefresh: undefined,
      }),
    ];

const CLAUDE_ACCOUNTS: DeviceAccount[] = EMPTY
  ? []
  : [
      base("c1", "ada@anthropic.com", {
        planType: "Max",
        authKind: "oauth",
        usage: {
          creditUsagePercent: 64,
          periodType: "weekly",
          periodStart: null,
          periodEnd: new Date(NOW + 2 * D).toISOString(),
          products: [],
          subscriptionTier: "Max",
          prepaidBalanceCents: null,
          remainingRequests: null,
          remainingTokens: null,
          retryAfterMs: null,
          checkedAt: iso(12 * 60_000),
          source: "oauth_usage",
        },
      }),
    ];

const AGY_ACCOUNTS: DeviceAccount[] = EMPTY
  ? []
  : [
      base("agy-ultra", "deepmind-fellow@google.com", {
        tier: "Google AI Ultra",
        projectId: "frontier-compute",
        antigravityUsage: {
          projectId: "frontier-compute",
          tierName: "Google AI Ultra",
          percentUsed: 18,
          percentRemaining: 82,
          resetsAt: new Date(NOW + 2 * H).toISOString(),
          quotaGroups: [
            {
              displayName: "Gemini",
              buckets: [
                { window: "Weekly", remainingFraction: 0.85, percentRemaining: 85, resetTime: new Date(NOW + 5 * 24 * H).toISOString() },
                { window: "5h", remainingFraction: 0.82, percentRemaining: 82, resetTime: new Date(NOW + 2 * H).toISOString() },
              ],
            },
            {
              displayName: "Others",
              buckets: [
                { window: "Weekly", remainingFraction: 0.90, percentRemaining: 90, resetTime: new Date(NOW + 6 * 24 * H).toISOString() },
                { window: "5h", remainingFraction: 0.75, percentRemaining: 75, resetTime: new Date(NOW + 3 * H).toISOString() },
              ],
            },
          ],
          modelBuckets: [
            { modelId: "gemini-4-carbon", displayName: "Gemini 4 Carbon", remainingFraction: 0.82, percentRemaining: 82, percentUsed: 18, resetTime: new Date(NOW + 2 * H).toISOString() },
            { modelId: "gemini-4-argon", displayName: "Gemini 4 Argon", remainingFraction: 0.82, percentRemaining: 82, percentUsed: 18, resetTime: new Date(NOW + 2 * H).toISOString() },
            { modelId: "gemini-3.8-flash-high", displayName: "Gemini 3.8 Flash", remainingFraction: 0.82, percentRemaining: 82, percentUsed: 18, resetTime: new Date(NOW + 2 * H).toISOString() },
            { modelId: "claude-sonnet-4-6", displayName: "Claude 3.7 Sonnet", remainingFraction: 0.75, percentRemaining: 75, percentUsed: 25, resetTime: new Date(NOW + 3 * H).toISOString() },
          ],
          checkedAt: iso(2 * 60_000),
        },
      }),
      base("agy1", "ada@gmail.com", {
        tier: "Google AI Pro",
        projectId: "aicode-demo",
        antigravityUsage: {
          projectId: "aicode-demo",
          tierName: "Google AI Pro",
          percentUsed: 28,
          percentRemaining: 72,
          resetsAt: new Date(NOW + 3 * H).toISOString(),
          quotaGroups: [
            {
              displayName: "Gemini",
              buckets: [
                { window: "Weekly", remainingFraction: 0.65, percentRemaining: 65, resetTime: new Date(NOW + 3 * 24 * H).toISOString() },
                { window: "5h", remainingFraction: 0.85, percentRemaining: 85, resetTime: new Date(NOW + 3 * H).toISOString() },
              ],
            },
            {
              displayName: "Others",
              buckets: [
                { window: "5h", remainingFraction: 0.90, percentRemaining: 90, resetTime: new Date(NOW + 4 * H).toISOString() },
              ],
            },
          ],
          modelBuckets: [
            { modelId: "gemini-3.1-pro", displayName: "Gemini", remainingFraction: 0.72, percentRemaining: 72, percentUsed: 28, resetTime: new Date(NOW + 3 * H).toISOString() },
            { modelId: "claude-sonnet-4-6", displayName: "Claude", remainingFraction: 0.41, percentRemaining: 41, percentUsed: 59, resetTime: new Date(NOW + 2 * H).toISOString() },
          ],
          checkedAt: iso(6 * 60_000),
        },
      }),
    ];

const QODER_ACCOUNTS: DeviceAccount[] = EMPTY
  ? []
  : [
      {
        id: "q1",
        accountRef: "global:10086",
        email: "ada@example.com",
        displayName: "Ada",
        userId: "u-ada",
        planType: "Qoder",
        status: "active",
        enabled: true,
        note: "日常编码",
        lastCheckedAt: iso(2 * 60_000),
        lastError: null,
        accessExpiresAt: new Date(NOW + 20 * H).toISOString(),
        label: "ada@example.com · Qoder",
        hasToken: true,
        backend: "global",
        keyHint: "pt-8f…c2a1",
        qoderUsage: {
          plan: "Pro",
          userType: "personal",
          percent: 42,
          exceeded: false,
          unlimited: false,
          resetAt: new Date(NOW + 12 * D).toISOString(),
          unit: "Credits",
          buckets: [
            { id: "plan", label: "套餐额度", used: 1260, total: 3000, remaining: 1740, percent: 42, unit: "Credits" },
            { id: "addon", label: "加购额度", used: 10, total: 500, remaining: 490, percent: 2, unit: "Credits" },
          ],
          checkedAt: iso(2 * 60_000),
        },
        createdAt: iso(40 * D),
        updatedAt: iso(2 * 60_000),
      },
      {
        id: "q2",
        accountRef: "cn:20010",
        email: "lin@studio.cn",
        displayName: "林",
        userId: "u-lin",
        planType: "Qoder CN",
        status: "active",
        enabled: true,
        note: null,
        lastCheckedAt: iso(8 * 60_000),
        lastError: null,
        accessExpiresAt: new Date(NOW + 6 * H).toISOString(),
        label: "lin@studio.cn · Qoder CN",
        hasToken: true,
        backend: "cn",
        keyHint: "pt-cn…91ab",
        qoderUsage: {
          plan: "团队版",
          userType: "teams",
          percent: 16.4,
          exceeded: false,
          unlimited: false,
          resetAt: new Date(NOW + 2 * D).toISOString(),
          unit: "Credits",
          buckets: [
            { id: "org", label: "组织额度", used: 8200, total: 50000, remaining: 41800, percent: 16.4, unit: "Credits" },
          ],
          checkedAt: iso(8 * 60_000),
        },
        createdAt: iso(12 * D),
        updatedAt: iso(8 * 60_000),
      },
      {
        id: "q3",
        accountRef: "global:pat:dead01",
        email: "sam@old.dev",
        planType: "Qoder",
        status: "needs_login",
        enabled: false,
        note: null,
        lastCheckedAt: iso(3 * D),
        lastError: "Qoder 拒绝了这把登录态。",
        accessExpiresAt: null,
        label: "sam@old.dev · Qoder",
        hasToken: false,
        backend: "global",
        keyHint: "pt-00…ee11",
        qoderUsage: null,
        createdAt: iso(90 * D),
        updatedAt: iso(3 * D),
      },
    ];

// ── 用户建的通道（预览里能建 / 改 / 删，刷新页面就复原）─────────────────────

type MockChannel = { id: string; platform: string; label: string; members: ChannelMember[]; multiplierBps?: number };

const SUB_KEYS: SubKeyView[] = EMPTY
  ? []
  : [
      {
        id: "sk-ajie",
        label: "阿杰 · MacBook",
        keyHint: "nxk-7f3a…91c2",
        enabled: true,
        multiplierBps: 3000,
        perRequestMicros: null,
        allowedChannels: null,
        clientRoutes: null,
        quotaMicros: null,
        usedMicros: 12_410_000,
        periodAnchorMs: NOW - 6 * D,
        expiresAtMs: null,
        rpmLimit: 30,
        note: "主力写代码，纯跑付月结",
        createdAt: iso(14 * D),
        updatedAt: iso(12 * 60_000),
      },
      {
        id: "sk-xiaochen",
        label: "小陈 · 手机",
        keyHint: "nxk-2b8e…44d0",
        enabled: true,
        multiplierBps: 5000,
        perRequestMicros: null,
        allowedChannels: ["chatgpt", "claude-work"],
        clientRoutes: null,
        quotaMicros: 20_000_000,
        usedMicros: 8_650_000,
        periodAnchorMs: NOW - 4 * D,
        expiresAtMs: null,
        rpmLimit: null,
        note: "定额 $20 封顶",
        createdAt: iso(7 * D),
        updatedAt: iso(2 * H),
      },
    ];

function buildMockStatement(sk: SubKeyView, cnyRate = 7.25): SubKeyStatement {
  const rate = cnyRate > 0 ? cnyRate : 7.25;
  const billedMicros = sk.usedMicros;
  const mult = Math.max(0.01, sk.multiplierBps / 10000);
  const baseCostMicros = Math.round(billedMicros / mult);
  const payableUsd = Number((billedMicros / 1_000_000).toFixed(4));
  const payableCny = Number((payableUsd * rate).toFixed(2));
  const startStr = new Date(sk.periodAnchorMs).toISOString().slice(0, 16).replace("T", " ");
  const endStr = new Date(NOW).toISOString().slice(0, 16).replace("T", " ");
  const receiptText = [
    `【Nexus 跑付对账单 · ${sk.label}】`,
    `统计周期：${startStr} ~ ${endStr}`,
    `调用次数：142 次（成功 140 次）`,
    `Token 用量：输入 1.84M · 缓存命中 3.92M · 输出 412K`,
    `官方 API 等价：$${(baseCostMicros / 1_000_000).toFixed(2)}`,
    `计费倍率：${mult.toFixed(2)}×`,
    `应付金额：$${payableUsd.toFixed(2)}（约 ¥${payableCny.toFixed(2)}，汇率 ${rate.toFixed(2)}）`,
  ].join("\n");
  return {
    subKeyId: sk.id,
    label: sk.label,
    periodStartMs: sk.periodAnchorMs,
    periodEndMs: NOW,
    calls: 142,
    okCalls: 140,
    inputTokens: 1_840_000,
    cacheReadTokens: 3_920_000,
    cacheWriteTokens: 210_000,
    outputTokens: 412_000,
    baseCostMicros,
    billedMicros,
    multiplierBps: sk.multiplierBps,
    cnyRate: rate,
    payableUsd,
    payableCny,
    byModel: [
      {
        model: "claude-sonnet-4-6",
        calls: 96,
        okCalls: 95,
        inputTokens: 1_240_000,
        cacheReadTokens: 2_800_000,
        cacheWriteTokens: 160_000,
        outputTokens: 290_000,
        baseCostMicros: Math.round(baseCostMicros * 0.72),
        billedMicros: Math.round(billedMicros * 0.72),
      },
      {
        model: "gpt-5.4",
        calls: 46,
        okCalls: 45,
        inputTokens: 600_000,
        cacheReadTokens: 1_120_000,
        cacheWriteTokens: 50_000,
        outputTokens: 122_000,
        baseCostMicros: Math.round(baseCostMicros * 0.28),
        billedMicros: Math.round(billedMicros * 0.28),
      },
    ],
    receiptText,
  };
}

const MOCK_PLATFORMS: Record<string, { vendor: string; prefixes: string[]; chat: string[]; image?: string[]; video?: string[] }> = {
  chatgpt: { vendor: "openai", prefixes: ["chatgpt/", "codex/", "openai-oauth/"], chat: ["gpt-5.4", "gpt-5.6-sol", "gpt-5.5"], image: ["gpt-image-2"] },
  kiro: { vendor: "aws", prefixes: ["kiro/"], chat: ["kiro-claude-sonnet-4.5"] },
  zcode: { vendor: "zhipu", prefixes: ["zcode/", "glm/"], chat: ["glm-5.2", "glm-4.7"] },
  qoder: { vendor: "qoder", prefixes: ["qoder/"], chat: ["Qwen3.8-Max", "Auto"] },
  claude: { vendor: "anthropic", prefixes: ["claude/"], chat: ["claude-opus-4-6", "claude-sonnet-4-6", "claude-haiku-4-5"] },
  antigravity: { vendor: "google", prefixes: ["antigravity/", "agy/", "google/"], chat: ["gemini-3.1-pro", "claude-sonnet-4-6"], image: ["gemini-3.1-flash-image"] },
  provider: { vendor: "provider", prefixes: ["provider/"], chat: [] },
};

function platformAccounts(platform: string): Array<Omit<PlatformAccountView, "channels">> {
  const dev = (list: DeviceAccount[]) =>
    list.map((a) => ({ id: a.id, label: a.label || a.email || a.accountRef, enabled: a.enabled, usable: a.enabled && a.status === "active" }));
  switch (platform) {
    case "chatgpt":
      return CHATGPT_ACCOUNTS.map((a) => ({ id: a.id, label: a.email ?? a.accountRef, enabled: a.enabled, usable: a.enabled && a.status === "active" }));
    case "kiro":
      return dev(KIRO_ACCOUNTS);
    case "zcode":
      return dev(ZCODE_ACCOUNTS);
    case "qoder":
      return dev(QODER_ACCOUNTS);
    case "claude":
      return dev(CLAUDE_ACCOUNTS);
    case "antigravity":
      return dev(AGY_ACCOUNTS);
    case "provider":
      return PROVIDERS.map((p) => ({ id: p.id, label: p.name, enabled: p.enabled, usable: p.enabled }));
    default:
      return [];
  }
}

let CHANNEL_STORE: MockChannel[] | null = null;
const RETIRED = new Set<string>();
const CHANNEL_CURRENT: Record<string, string> = {};

function channelStore(): MockChannel[] {
  if (CHANNEL_STORE) return CHANNEL_STORE;
  const all = (platform: string) => platformAccounts(platform).map((a) => ({ id: a.id, label: a.label }));
  CHANNEL_STORE = EMPTY
    ? []
    : [
        { id: "chatgpt", platform: "chatgpt", label: "ChatGPT", members: all("chatgpt") },
        { id: "kiro", platform: "kiro", label: "Kiro", members: all("kiro") },
        // Qoder 那个掉了登录的号（q3）没放进来：在编辑框里看得到它、能勾上。
        { id: "qoder", platform: "qoder", label: "Qoder", members: all("qoder").slice(0, 2) },
        { id: "claude-work", platform: "claude", label: "工作", members: all("claude") },
        // 有号、也能出图：预览里要看得到 Google 那条出图链路。
        { id: "antigravity", platform: "antigravity", label: "Antigravity", members: all("antigravity") },
        { id: "provider", platform: "provider", label: "供应商", members: all("provider") },
      ];
  return CHANNEL_STORE;
}

function channelSnapshot(ch: MockChannel, first: boolean, taken: Set<string>): ChannelSnapshot {
  const info = MOCK_PLATFORMS[ch.platform] ?? { vendor: ch.platform, prefixes: [], chat: [] };
  const accounts = platformAccounts(ch.platform);
  const memberIds = new Set(ch.members.map((m) => m.id));
  const usable = accounts.filter((a) => memberIds.has(a.id) && a.usable);
  const current = CHANNEL_CURRENT[ch.id] ?? usable[0]?.label ?? null;
  const candidates: GatewayCandidate[] = usable.map((a) => ({
    label: a.label,
    source: ch.platform,
    pinned: false,
    storedId: a.id,
    percentUsed: null,
    state:
      a.label === current
        ? { kind: "current" as const }
        : ch.platform === "provider"
          ? PROVIDER_STATE[a.label] ?? { kind: "ready" as const }
          : { kind: "ready" as const },
  }));
  const chat =
    ch.platform === "provider"
      ? [...new Set(PROVIDERS.filter((p) => p.enabled && memberIds.has(p.id)).flatMap((p) => p.models))]
      : info.chat;
  const q = (m: string) => `${ch.id}/${m}`;
  const ready = candidates.length > 0;
  return {
    id: ch.id,
    platform: ch.platform,
    label: ch.label,
    vendor: info.vendor,
    multiplierBps: ch.multiplierBps ?? 10000,
    members: ch.members,
    ready,
    mediaReady: ready && Boolean((info.image?.length ?? 0) + (info.video?.length ?? 0)),
    lane: {
      current: ready ? current : null,
      candidates,
      missing: ch.members.filter((m) => !usable.some((a) => a.id === m.id)).map((m) => m.label.toLowerCase()),
      available: accounts
        .filter((a) => !memberIds.has(a.id) && a.usable)
        .map((a) => ({ label: a.label, source: ch.platform, pinned: false, percentUsed: null })),
    },
    chatModels: chat.map(q),
    imageModels: (info.image ?? []).map(q),
    videoModels: (info.video ?? []).map(q),
    prefixes: [`${ch.id}/`, ...(first ? info.prefixes.filter((p) => p !== `${ch.id}/` && !taken.has(p)) : [])],
  };
}

function channelSnapshots(): ChannelSnapshot[] {
  const store = channelStore();
  const taken = new Set(store.map((c) => `${c.id}/`));
  const seen = new Set<string>();
  return store.map((ch) => {
    const first = !seen.has(ch.platform);
    seen.add(ch.platform);
    return channelSnapshot(ch, first, taken);
  });
}

function membersOf(platform: string, ids: string[]): ChannelMember[] {
  const accounts = platformAccounts(platform);
  return ids.flatMap((id) => {
    const a = accounts.find((x) => x.id === id);
    return a ? [{ id: a.id, label: a.label }] : [];
  });
}

// ── 本地用量（网关请求账本）────────────────────────────────────────────────

/** 最近 N 天，工作日多、周末少，今天只走了半天。 */
function usageSummary(days: number): UsageSummary {
  const out: UsageDay[] = [];
  const today = new Date(NOW);
  today.setHours(0, 0, 0, 0);
  for (let i = days - 1; i >= 0; i--) {
    const d = new Date(today.getTime() - i * D);
    const weekend = d.getDay() === 0 || d.getDay() === 6;
    const wave = 0.65 + 0.35 * Math.sin(i * 0.9);
    let calls = EMPTY ? 0 : Math.round((weekend ? 22 : 96) * wave);
    if (i === 0) calls = Math.round(calls * 0.45);
    const errors = Math.round(calls * (i % 5 === 0 ? 0.06 : 0.012));
    out.push({
      day: `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, "0")}-${String(d.getDate()).padStart(2, "0")}`,
      calls,
      errors,
      inputTokens: calls * 3400,
      outputTokens: calls * 720,
    });
  }
  const sum = (rows: UsageDay[]) => rows.reduce((a, r) => ({ calls: a.calls + r.calls, errors: a.errors + r.errors, inputTokens: a.inputTokens + r.inputTokens, outputTokens: a.outputTokens + r.outputTokens }), { calls: 0, errors: 0, inputTokens: 0, outputTokens: 0 });
  const w = sum(out);
  const t = sum(out.slice(-1));
  // 今天的小时：上午一波、下午一波，当前小时之后全零。分配要和上面「今天」那一天的合计对得上。
  const nowHour = new Date(NOW).getHours();
  const shape = Array.from({ length: 24 }, (_, h) => (h > nowHour || h < 8 || EMPTY ? 0 : h < 12 ? 1 + (h - 8) * 0.5 : h < 14 ? 0.6 : 1.4 + Math.sin((h - 14) * 0.8)));
  const weight = shape.reduce((a, b) => a + b, 0) || 1;
  const hours: UsageHour[] = shape.map((s, h) => {
    const calls = Math.round((t.calls * s) / weight);
    return { hour: h, calls, errors: h === 10 ? Math.min(calls, Math.round(t.errors * 0.7)) : h === 15 ? Math.min(calls, t.errors - Math.round(t.errors * 0.7)) : 0, inputTokens: calls * 3400, outputTokens: calls * 720 };
  });
  const totals = (x: typeof w) => ({ ...x, cacheReadTokens: Math.round(x.inputTokens * 0.38), ttftP50Ms: x.calls ? 940 : null, durationP50Ms: x.calls ? 6800 : null });
  const share = (p: number) => Math.round(w.calls * p);
  return {
    days: out,
    hours,
    today: totals(t),
    window: totals(w),
    byModel: EMPTY
      ? []
      : [
          { name: "claude-sonnet-5", calls: share(0.52), errors: Math.round(w.errors * 0.4), tokens: Math.round((w.inputTokens + w.outputTokens) * 0.5) },
          { name: "gpt-5.6-sol-max-fast", calls: share(0.24), errors: Math.round(w.errors * 0.3), tokens: Math.round((w.inputTokens + w.outputTokens) * 0.27) },
          { name: "claude-opus-5", calls: share(0.13), errors: Math.round(w.errors * 0.25), tokens: Math.round((w.inputTokens + w.outputTokens) * 0.18) },
          { name: "auto", calls: share(0.08), errors: 0, tokens: Math.round((w.inputTokens + w.outputTokens) * 0.04) },
          { name: "gemini-3.7-flash", calls: share(0.03), errors: 0, tokens: Math.round((w.inputTokens + w.outputTokens) * 0.01) },
        ],
    byAccount: EMPTY
      ? []
      : [
          { name: "arvid.pfeffer@outlook.com", calls: share(0.61), errors: Math.round(w.errors * 0.5), tokens: Math.round((w.inputTokens + w.outputTokens) * 0.6) },
          { name: "mara.quill@outlook.com", calls: share(0.27), errors: Math.round(w.errors * 0.45), tokens: Math.round((w.inputTokens + w.outputTokens) * 0.3) },
          { name: "pilar.osei@outlook.com", calls: share(0.12), errors: 0, tokens: Math.round((w.inputTokens + w.outputTokens) * 0.1) },
        ],
    byChannel: EMPTY ? [] : [{ name: "cursor", calls: share(0.7), errors: w.errors, tokens: Math.round((w.inputTokens + w.outputTokens) * 0.7) }, { name: "chatgpt", calls: share(0.3), errors: 0, tokens: Math.round((w.inputTokens + w.outputTokens) * 0.3) }],
    recent: EMPTY
      ? []
      : [
          { id: 4, at: iso(3 * 60_000), account: "arvid.pfeffer@outlook.com", model: "claude-sonnet-5", routed: "claude-sonnet-5", ok: true, status: 200, kind: null, inputTokens: 4120, outputTokens: 860, ttftMs: 880, durationMs: 7400, channel: "cursor" },
          { id: 3, at: iso(9 * 60_000), account: "arvid.pfeffer@outlook.com", model: "gpt-5.6-sol-max-fast", routed: "gpt-5.6-sol-max-fast", ok: true, status: 200, kind: null, inputTokens: 2210, outputTokens: 310, ttftMs: 620, durationMs: 2900, channel: "cursor" },
          { id: 2, at: iso(31 * 60_000), account: "mara.quill@outlook.com", model: "claude-opus-5", routed: null, ok: false, status: 402, kind: "quota", inputTokens: 0, outputTokens: 0, ttftMs: null, durationMs: 340, channel: "cursor" },
          { id: 1, at: iso(44 * 60_000), account: "arvid.pfeffer@outlook.com", model: "auto", routed: "composer-2.5-fast", ok: true, status: 200, kind: null, inputTokens: 980, outputTokens: 220, ttftMs: 410, durationMs: 1800, channel: "cursor" },
        ],
    since: EMPTY ? null : iso(41 * D),
  };
}

// ── 一键接入 / 权限预检 ──────────────────────────────────────────────────────

/**
 * 预览里的「客户端配置」状态：Claude Code 按客户端路由接好了（终端里还残留一把 ANTHROPIC_API_KEY），
 * Codex 指着官方，OpenCode 是旧版接入（全局 /v1），Grok CLI 没配。接入 / 撤销会改它。
 */
const none = (tool: ClientState["tool"], path: string): ClientState => ({ tool, path, exists: false, baseUrl: null, model: null, revertible: false, appliedAt: null, pointsTo: "none", scoped: false, keyOk: null, portOk: null, env: [] });
const CLIENTS: Record<string, ClientState> = EMPTY
  ? {
      claude: none("claude", "/Users/me/.claude/settings.json"),
      codex: none("codex", "/Users/me/.codex/config.toml"),
      opencode: none("opencode", "/Users/me/.config/opencode/opencode.json"),
      grok: none("grok", "/Users/me/.grok/config.toml"),
      pi: none("pi", "/Users/me/.pi/agent/models.json"),
      dsh: none("dsh", "/Users/me/.dsh/profiles/web/cordis.patch.yml"),
    }
  : {
      claude: {
        tool: "claude",
        path: "/Users/me/.claude/settings.json",
        exists: true,
        baseUrl: "http://127.0.0.1:8787/client/claude",
        model: "cursor/claude-sonnet-5",
        revertible: true,
        appliedAt: iso(2 * H),
        pointsTo: "local",
        scoped: true,
        keyOk: true,
        portOk: true,
        env: [{ name: "ANTHROPIC_API_KEY", value: "sk-ant…", source: "~/.zshrc:14", effect: "和配置里的口令同时在时，Claude Code 可能拿它认证，或者弹窗问用哪一把。" }],
      },
      codex: { tool: "codex", path: "/Users/me/.codex/config.toml", exists: true, baseUrl: "https://api.openai.com/v1", model: "gpt-5-codex", revertible: false, appliedAt: null, pointsTo: "other", scoped: false, keyOk: null, portOk: null, env: [] },
      opencode: { tool: "opencode", path: "/Users/me/.config/opencode/opencode.json", exists: true, baseUrl: "http://127.0.0.1:8787/v1", model: "gpt-5.6-sol", revertible: true, appliedAt: iso(5 * D), pointsTo: "local", scoped: false, keyOk: true, portOk: true, env: [] },
      grok: none("grok", "/Users/me/.grok/config.toml"),
      pi: none("pi", "/Users/me/.pi/agent/models.json"),
      dsh: none("dsh", "/Users/me/.dsh/profiles/web/cordis.patch.yml"),
    };

/** 权限：macOS 上两项系统弹窗类还没申请过；两项探针类已通过。`&denied=1` 看被拒的样子。 */
const DENIED = q.get("denied") === "1";
let PREFLIGHT_DONE = q.get("preflight") !== "0";
const PERMS = {
  platform: "macos" as const,
  items: [
    { id: "cursor_data", title: "写入 Cursor 登录态", usedBy: "切号", status: "ok" as const, detail: "/Users/me/Library/Application Support/Cursor/User/globalStorage/state.vscdb", canRequest: true, settingsUrl: null, required: true },
    { id: "client_configs", title: "写入客户端配置", usedBy: "一键接入（Claude Code / Codex）", status: "ok" as const, detail: "/Users/me/.claude · /Users/me/.codex", canRequest: true, settingsUrl: null, required: false },
    { id: "cursor_app", title: "修改 Cursor 安装", usedBy: "CRSR 补丁", status: (DENIED ? "denied" : "unknown") as "denied" | "unknown" | "ok", detail: DENIED ? "在系统设置 → 隐私与安全性 → App 管理 里允许 AetherHub。" : "还没申请过。", canRequest: true, settingsUrl: "x-apple.systempreferences:com.apple.preference.security?Privacy_AppBundles", required: false },
    { id: "cursor_automation", title: "退出与重启 Cursor", usedBy: "冷切换、CRSR 补丁", status: "unknown" as "denied" | "unknown" | "ok", detail: "还没申请过。", canRequest: true, settingsUrl: "x-apple.systempreferences:com.apple.preference.security?Privacy_Automation", required: false },
  ],
};

// ── CRSR ───────────────────────────────────────────────────────────────────

const CRSR: CrsrStatus = {
  cursorVersion: "3.19.13",
  supportedVersion: "3.19.13",
  versionSupported: true,
  installed: false,
  complete: false,
  hits: 0,
  expectedHits: 2,
  anchors: 2,
  patchedFiles: [],
  sandConflict: null,
  backups: 0,
  credential: EMPTY
    ? null
    : {
        accountEmail: "arvid.pfeffer@outlook.com",
        accountId: "arvid.pfeffer@outlook.com",
        expiresAtMs: NOW + H,
        expired: false,
        canRenew: true,
      },
};


// ── 模型目录 ────────────────────────────────────────────────────────────────

/**
 * `fixedSize: null` 要**带上**：现在的网关这一列一律序列化（null 也发），前端靠「键在不在」
 * 区分「新目录说不固定」和「老网关没这个字段」。假数据漏了它，预览里每个出图模型都会
 * 显示成「固定 1024×1024」——那是在照一个不存在的网关做设计。
 */
const local = (id: string, series: string, variant: string, vendor: string, vendorLabel: string, aliases: string[] = [], note: string | null = null): LocalModel => ({
  id,
  vendor,
  vendorLabel,
  series,
  variant,
  aliases,
  note,
  fixedSize: null,
});

const LOCAL_MODELS: LocalModel[] = [
  local("cursor/auto", "cursor/auto", "standard", "cursor", "Cursor", ["claude-haiku-4", "haiku", "gpt-4o-mini", "gpt-4.1-mini", "gpt-3.5", "gpt-5-mini", "o1-mini"]),
  local("cursor/claude-sonnet-5", "cursor/claude-sonnet-5", "standard", "anthropic", "Anthropic", ["claude-3-5-haiku", "claude-3-haiku", "claude-3-5-sonnet", "claude-3-7-sonnet", "claude-4-sonnet", "claude-sonnet-4"]),
  local("cursor/claude-opus-5", "cursor/claude-opus-5", "standard", "anthropic", "Anthropic", ["claude-3-opus", "claude-4-opus", "claude-opus-4"]),
  local("cursor/claude-opus-5-thinking-max-fast", "cursor/claude-opus-5", "thinking-max-fast", "anthropic", "Anthropic"),
  local("cursor/gpt-5.6-sol", "cursor/gpt-5.6-sol", "standard", "openai", "OpenAI", ["gpt-4o", "gpt-4.1", "gpt-4-turbo", "gpt-4", "gpt-5"]),
  local("cursor/gpt-5.6-sol-max-fast", "cursor/gpt-5.6-sol", "max-fast", "openai", "OpenAI"),
  local("cursor/gpt-5.6-terra", "cursor/gpt-5.6-terra", "standard", "openai", "OpenAI", ["gpt-5-codex", "o1"]),
  local("cursor/grok-4.6", "cursor/grok-4.6", "standard", "xai", "xAI", ["grok-3", "grok-2"]),
  local("cursor/grok-4.5", "cursor/grok-4.5", "standard", "xai", "xAI"),
  local("cursor/gemini-3.7-flash", "cursor/gemini-3.7-flash", "standard", "google", "Google", ["gemini-2.5-flash", "gemini-2.5-pro", "gemini-1.5", "gemini-"]),
  { ...local("cursor/cursor-image", "cursor/cursor-image", "standard", "cursor", "Cursor", ["nano-banana-2"], "固定 1024×1024。走 Bot 周额度，和对话的月额度分开算；要有带 Grok Bot 权限的号，付费号大多有、免费号没有。"), modality: "image", fixedSize: "1024x1024" },
  local("chatgpt/gpt-5.4", "chatgpt/gpt-5.4", "standard", "openai", "OpenAI"),
  local("chatgpt/gpt-5.5", "chatgpt/gpt-5.5", "standard", "openai", "OpenAI"),
  local("chatgpt/gpt-5.6-sol", "chatgpt/gpt-5.6-sol", "standard", "openai", "OpenAI"),
  local("provider/deepseek-v4-pro", "provider/deepseek-v4-pro", "standard", "provider", "供应商"),
  local("provider/deepseek-v4-flash", "provider/deepseek-v4-flash", "standard", "provider", "供应商"),
  local("provider/kimi-k3", "provider/kimi-k3", "standard", "provider", "供应商"),
  local("provider/qwen3.8-max", "provider/qwen3.8-max", "standard", "provider", "供应商"),
  { ...local("chatgpt/gpt-image-2", "chatgpt/gpt-image-2", "standard", "openai", "OpenAI"), modality: "image" },
  { ...local("antigravity/gemini-3.1-flash-image", "antigravity/gemini-3.1-flash-image", "standard", "google", "Google", [], "按所选规格的画幅出图，确切像素由上游定。"), modality: "image" },
  { ...local("gemini-web/gemini-image", "gemini-web/gemini-image", "standard", "google", "Google", [], "尺寸由 Gemini 自己定；只做文生图，不能改图。"), modality: "image", fixedSize: "auto" },
];

// ── 活动 / 状态 ────────────────────────────────────────────────────────────

const APP: AppStatus = {
  version: "0.1.0",
  cursor: OVERVIEW.check,
  cursorUserDir: "/Users/me/Library/Application Support/Cursor",
  cursorAppDir: NO_CURSOR ? null : "/Applications/Cursor.app",
  cursorAppDirSetting: "",
  cursorVersion: NO_CURSOR ? null : "3.19.13",
  switchMachineIds: false,
  backupKeep: 10,
};

const ACTIVITY: ActivityEntry[] = [
  { id: 3, at: iso(40 * 60_000), level: "info", scope: "gateway", message: "网关已开：http://127.0.0.1:8787" },
  { id: 2, at: iso(2 * H), level: "info", scope: "switcher", email: "arvid.pfeffer@outlook.com", message: "切到这个号" },
  { id: 1, at: iso(3 * D), level: "warn", scope: "accounts", email: "junko.hale@outlook.com", message: "刷新用量失败：需要重新登录" },
];

const delay = <T,>(v: T, ms = 120): Promise<T> => new Promise((r) => setTimeout(() => r(v), ms));

/** 模拟一次流式回字：先思考几段，再逐词出正文，最后 done 带 usage。 */
async function fakeTry(id: string, model: string, prompt: string): Promise<void> {
  // `Omit` 会把可辨识联合拍平，所以这里按 TryEvent 收、再拼 id。
  const emit = (f: TryEvent) => emitMock(TRY_EVENT, { id, ...f } satisfies TryFrame);
  const routed = model === "auto" || model.endsWith("/auto") ? "composer-2.5-fast" : model;
  await delay(null, 350);
  emit({ kind: "routed", model: routed });
  for (const t of ["用户想让我", "介绍自己，", "并说出模型名。"]) {
    await delay(null, 160);
    emit({ kind: "thinking", text: t });
  }
  const answer = `我是经 Nexus 本地网关路由到的 ${routed}。你刚问的是：「${prompt.slice(0, 40)}」。我可以写代码、读文档、解释错误，也能在 Claude Code 或 Codex 里当你的后端。`;
  for (const piece of answer.match(/.{1,6}/g) ?? []) {
    await delay(null, 45);
    emit({ kind: "delta", text: piece });
  }
  await delay(null, 100);
  emit({ kind: "done", finish: "stop", usage: { promptTokens: 38, completionTokens: 72 } });
}

/**
 * 模拟一次切号：按真实顺序推进度事件。
 *
 * 事件名写死而不从 `ipc/api` 引 —— 那个模块 import 的正是本文件（被 vite alias 换掉的
 * `@tauri-apps/api/core`），引过来就成环了。
 */
async function fakeSwitch(email: string): Promise<void> {
  const emit = (p: SwitchProgress) => emitMock("switcher://progress", p);
  emit({ step: "started", email });
  await delay(null, 420);
  emit({ step: "backedUp", backupId: "b9", email: OVERVIEW.current?.email ?? null });
  await delay(null, 380);
  emit({ step: "hotLoginSent" });
  await delay(null, 520);
  emit({ step: "hotLoginConfirmed" });
  await delay(null, 160);
  emit({ step: "hotProfileWritten", written: 4, removed: 2 });
  await delay(null, 220);
  for (const profileEntry of PROFILES) {
    profileEntry.isCurrent = profileEntry.email === email;
    if (profileEntry.isCurrent) {
      profileEntry.lastSwitchedAt = new Date().toISOString();
    }
  }
  const sourceAccount = ACCOUNTS.find((entry) => entry.email === email);
  OVERVIEW.current = {
    email,
    membership: sourceAccount?.usage?.plan ?? sourceAccount?.membership ?? null,
    hasAccessToken: true,
    hasRefreshToken: true,
    keyCount: 6,
  };
  emit({ step: "done", email });
}

/**
 * `@tauri-apps/plugin-updater` 从 core 引这两个类；预览里没有更新器，给两个空壳让模块图能成型。
 * `plugin:updater|check` 落到下面的 default 分支回 undefined，更新提示就当「没有更新」。
 */
export class Resource {
  constructor(public readonly rid: number = 0) {}
  async close(): Promise<void> {}
}

export class Channel<T = unknown> {
  onmessage: (message: T) => void = () => {};
  toJSON(): string {
    return "__CHANNEL__:0";
  }
}

/** 真 Tauri 里把路径 / id 变成 WebView 能加载的地址；预览里只有游乐场的图会走它。 */
export function convertFileSrc(filePath: string, protocol = "asset"): string {
  return protocol === "aetherhub-image" ? fakeImageSrc(filePath) : `${protocol}://localhost/${encodeURIComponent(filePath)}`;
}

export async function invoke<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  const v = (x: unknown) => delay(x as T);
  const pg = handlePlayground(cmd, args);
  if (pg) return pg as Promise<T>;
  switch (cmd) {
    case "app_status":
      return v(APP);
    case "app_activity":
      return v(ACTIVITY);
    case "app_update_settings": {
      // 真命令回的是改完之后的整份状态，设置页拿它直接换掉手上的那份。
      const patch = (args ?? {}) as Partial<AppStatus> & { cursorUserDir?: string; cursorAppDir?: string };
      Object.assign(APP, Object.fromEntries(Object.entries(patch).filter(([, val]) => val !== undefined)));
      if ("cursorUserDir" in patch) {
        const raw = (patch.cursorUserDir ?? "").trim().replace(/\/User\/?$/, "");
        APP.cursorUserDir = raw || "/Users/me/Library/Application Support/Cursor";
        APP.cursor = {
          ...APP.cursor,
          dbPresent: true,
          writable: true,
          blockedReason: null,
        };
      }
      if ("cursorAppDir" in patch) {
        // 真命令存的是原文，生效与否要看那个目录里有没有 Cursor。预览里没有文件系统，
        // 就拿路径里带没带 cursor 当那一步判定 —— 够用来看两种状态各长什么样。
        const raw = (patch.cursorAppDir ?? "").trim();
        APP.cursorAppDirSetting = raw;
        APP.cursorAppDir = raw ? (/cursor/i.test(raw) ? raw : null) : NO_CURSOR ? null : "/Applications/Cursor.app";
        APP.cursorVersion = APP.cursorAppDir ? "3.19.13" : null;
      }
      return v({ ...APP });
    }
    case "app_pick_dir":
      return v("/Users/me/Library/Application Support/Cursor" as T);
    case "switcher_restore_machine":
      return delay("3f9a…c1e2" as T, 500);

    case "switcher_overview":
      return v(OVERVIEW);
    case "switcher_list":
      return v(PROFILES);
    case "switcher_backups":
      return v(BACKUPS);
    case "switcher_capture_current":
      return delay(storeProfile(OVERVIEW.current?.email ?? "someone@example.com") as T, 500);
    case "switcher_remove": {
      const index = PROFILES.findIndex((entry) => entry.id === args?.id);
      if (index >= 0) PROFILES.splice(index, 1);
      return v(undefined);
    }
    case "switcher_remove_backup":
      return v(undefined);
    case "switcher_switch_to":
    case "switcher_restore_backup": {
      const p = PROFILES.find((x) => x.id === args?.id);
      const email = p?.email ?? BACKUPS.find((b) => b.id === args?.id)?.email ?? "someone@example.com";
      await fakeSwitch(email);
      return { email, backupId: "b9", machineSwitched: false, cursorRelaunched: false, hot: true } as T;
    }

    case "accounts_list":
      return v(ACCOUNTS);
    case "accounts_set_archived": {
      const ids = new Set((args?.ids as string[]) ?? []);
      const at = args?.archived ? new Date().toISOString() : null;
      const hit = ACCOUNTS.filter((a) => ids.has(a.id));
      for (const a of hit) a.archivedAt = at;
      return delay(hit as T, 300);
    }
    case "accounts_refresh_usage": {
      const a = ACCOUNTS.find((x) => x.id === args?.id);
      if (!a?.usage) throw { code: "invalid_input", message: "这个号没有 refresh_token，查不了用量。", hint: "先授权。" };
      a.usage = { ...a.usage, fetchedAt: new Date().toISOString() };
      a.lastCheckedAt = a.usage.fetchedAt;
      return delay(a.usage as T, 700);
    }
    case "accounts_refresh_billing": {
      const a = ACCOUNTS.find((x) => x.id === args?.id);
      if (!a) throw { code: "account_not_found", message: "没有这个账号。" };
      a.billing = billing({
        ...(a.billing ?? {}),
        fetchedAt: new Date().toISOString(),
      });
      return delay(a.billing as T, 800);
    }
    case "accounts_set_on_demand": {
      const a = ACCOUNTS.find((x) => x.id === args?.id);
      if (!a?.usage) throw { code: "invalid_input", message: "这个号查不了用量，改不了按需。", hint: "先刷一次用量。" };
      const enabled = Boolean(args?.enabled);
      const limitCents = typeof args?.limitCents === "number" ? args.limitCents : null;
      const fetchedAt = new Date().toISOString();
      a.usage = {
        ...a.usage,
        onDemandEnabled: enabled,
        onDemandLimitCents: enabled ? limitCents : a.usage.onDemandLimitCents,
        fetchedAt,
      };
      a.lastCheckedAt = fetchedAt;
      return delay(a.usage as T, 500);
    }
    case "chatgpt_list":
      return v(CHATGPT_ACCOUNTS);
    case "chatgpt_models":
      return v([
        { slug: "gpt-5.4", reasoningLevels: ["low", "high"], preferWebsockets: true },
        { slug: "gpt-5.3-codex-spark", reasoningLevels: ["low", "medium"], preferWebsockets: true },
      ]);
    case "chatgpt_refresh_usage": {
      const a = CHATGPT_ACCOUNTS.find((x) => x.id === args?.id);
      if (!a?.usage) throw { code: "account_not_found", message: "没有这个 ChatGPT 账号。" };
      a.usage = { ...a.usage, checkedAt: new Date().toISOString() };
      a.lastCheckedAt = a.usage.checkedAt;
      if (a.billing) a.billing = { ...a.billing, checkedAt: a.usage.checkedAt };
      return delay(a.usage as T, 500);
    }
    case "chatgpt_refresh_billing": {
      const a = CHATGPT_ACCOUNTS.find((x) => x.id === args?.id);
      if (!a) throw { code: "account_not_found", message: "没有这个 ChatGPT 账号。" };
      a.billing = {
        planType: a.planType,
        subscriptionPlan: a.planType === "plus" ? "chatgptplusplan" : "chatgptproplan",
        hasActiveSubscription: true,
        expiresAt: a.billing?.expiresAt ?? new Date(NOW + 12 * D).toISOString(),
        willRenew: a.billing?.willRenew ?? true,
        billingPeriod: a.billing?.billingPeriod ?? "monthly",
        checkedAt: new Date().toISOString(),
        source: "accounts/check",
      };
      return delay(a.billing as T, 700);
    }
    case "chatgpt_set_enabled": {
      const a = CHATGPT_ACCOUNTS.find((x) => x.id === args?.id);
      if (!a) throw { code: "account_not_found", message: "没有这个 ChatGPT 账号。" };
      a.enabled = Boolean(args?.enabled);
      return v(a);
    }
    case "chatgpt_set_note": {
      const a = CHATGPT_ACCOUNTS.find((x) => x.id === args?.id);
      if (!a) throw { code: "account_not_found", message: "没有这个 ChatGPT 账号。" };
      a.note = typeof args?.note === "string" && args.note.trim() ? args.note : null;
      return v(a);
    }
    case "chatgpt_codex_status":
      return v({
        codexHome: "/Users/me/.codex",
        activeAccountRef: CHATGPT_ACCOUNTS[0]?.accountRef ?? null,
        activeEmail: CHATGPT_ACCOUNTS[0]?.email ?? null,
        currentInstallationId: "2d56f5b5-1397-4119-92c4-5d8fbd8ec925",
        hasOriginalBackup: true,
        backupCount: 2,
        codexDesktopRunning: false,
      });
    case "chatgpt_codex_device_ids":
      return v({
        installationId: "2d56f5b5-1397-4119-92c4-5d8fbd8ec925",
        executorInstallationId: "ca6b45bd-7bb7-42a3-854e-e912bb634ad0",
        executorProfileId: "0f885ba1-bc49-4fe1-9f18-4366ff1fde8e",
        createdAt: new Date(NOW - 2 * D).toISOString(),
      });
    case "chatgpt_codex_switch": {
      const a = CHATGPT_ACCOUNTS.find((x) => x.id === args?.id) ?? CHATGPT_ACCOUNTS[0];
      return delay(
        {
          accountId: a?.id ?? "cgp-1",
          email: a?.email ?? null,
          accountRef: a?.accountRef ?? "acct-mock",
          refreshedToken: true,
          deviceIds: {
            installationId: "2d56f5b5-1397-4119-92c4-5d8fbd8ec925",
            executorInstallationId: "ca6b45bd-7bb7-42a3-854e-e912bb634ad0",
            executorProfileId: "0f885ba1-bc49-4fe1-9f18-4366ff1fde8e",
            createdAt: new Date().toISOString(),
          },
          deviceRotated: Boolean((args?.options as { rotateDeviceId?: boolean } | undefined)?.rotateDeviceId),
          backupPath: "/Users/me/.roviix/backups/clients/codex-switch/mock",
          modelsCacheCleared: true,
          codexDesktopRunning: false,
          desktopRestarted: false,
          warning: null,
        } as T,
        300,
      );
    }
    case "chatgpt_codex_restore":
      return v({
        codexHome: "/Users/me/.codex",
        activeAccountRef: CHATGPT_ACCOUNTS[0]?.accountRef ?? null,
        activeEmail: CHATGPT_ACCOUNTS[0]?.email ?? null,
        currentInstallationId: "orig-cli-id",
        hasOriginalBackup: true,
        backupCount: 2,
        codexDesktopRunning: false,
      });

    case "accounts_refresh_all":
      return v(ACCOUNTS.length);
    case "accounts_export_dump":
      return v({
        path: "/Users/me/.roviix/exports/aetherhub-accounts-20260903T080000Z.json",
        count: ACCOUNTS.length,
      });
    case "accounts_copy_selected": {
      const ids = new Set((args?.ids as string[]) ?? []);
      const format = String(args?.format ?? "email");
      const info = (args?.info as Record<string, string> | undefined) ?? {};
      const hit = ACCOUNTS.filter((a) => ids.has(a.id));
      if (format === "json") {
        const entries = hit.map((a) => ({ email: a.email, ...(info[a.id]?.trim() ? { info: info[a.id] } : {}) }));
        return delay(JSON.stringify({ format: "aetherhub-accounts/1", accounts: entries }, null, 2) as T, 200);
      }
      const tail =
        format === "email_password"
          ? "----password123"
          : format === "email_refresh"
            ? "----rt_fake_token_here"
            : format === "email_session"
              ? "----user_01MOCKUSER::eyJhbGciOiJIUzI1NiJ9.session_token_here.sig"
              : "";
      // 与 Rust 侧同一规则：说明另起一行；带了说明账号之间空一行。
      const annotated = hit.some((a) => info[a.id]?.trim());
      const blocks = hit.map((a) => `${a.email}${tail}${info[a.id]?.trim() ? `\n${info[a.id]}` : ""}`);
      return delay(blocks.join(annotated ? "\n\n" : "\n") as T, 200);
    }
    case "accounts_add_to_switch_book":
      return delay(storeProfile(String(args?.id ?? "")) as T, 900);

    case "backup_list":
      return v([...LOCAL_BACKUPS]);
    case "backup_create": {
      const made = localBackup(0, "manual", 414 * 1024);
      LOCAL_BACKUPS.unshift(made);
      return delay(made as T, 400);
    }
    case "backup_restore": {
      const safety = localBackup(0, "pre-restore", 414 * 1024);
      LOCAL_BACKUPS.unshift(safety);
      return delay({ restored: String(args?.fileName ?? ""), safety } as T, 700);
    }
    case "backup_remove": {
      const index = LOCAL_BACKUPS.findIndex((b) => b.fileName === args?.fileName);
      if (index >= 0) LOCAL_BACKUPS.splice(index, 1);
      return v(undefined);
    }
    case "backup_reveal":
      return v(undefined);

    case "gateway_status":
    case "gateway_set_current":
    case "gateway_reset_lane":
      return v(gatewayStatus());
    case "gateway_channel_set_current": {
      if (typeof args?.channel === "string" && typeof args.label === "string") CHANNEL_CURRENT[args.channel] = args.label;
      return v(gatewayStatus());
    }
    case "gateway_platform_set_current": {
      const label = String(args?.label ?? "");
      for (const ch of channelStore().filter((c) => c.platform === args?.platform)) {
        if (ch.members.some((m) => m.label.toLowerCase() === label.toLowerCase())) CHANNEL_CURRENT[ch.id] = label;
      }
      return v(gatewayStatus());
    }
    case "gateway_channel_reset_lane":
    case "gateway_platform_reset_lane": {
      const platform = args?.platform ?? channelStore().find((c) => c.id === args?.channel)?.platform;
      if (platform === "provider") for (const k of Object.keys(PROVIDER_STATE)) if (PROVIDER_STATE[k]?.kind !== "current") delete PROVIDER_STATE[k];
      return v(gatewayStatus());
    }
    case "gateway_channel_accounts": {
      const platform = String(args?.platform ?? "");
      const store = channelStore();
      return delay(
        platformAccounts(platform).map((a) => ({
          ...a,
          channels: store.filter((c) => c.platform === platform && c.members.some((m) => m.id === a.id)).map((c) => c.id),
        })) as T,
        180,
      );
    }
    case "gateway_channel_create": {
      const input = (args?.input ?? {}) as { platform: string; id?: string | null; label?: string | null; members?: string[]; multiplierBps?: number };
      const store = channelStore();
      const id = String(input.id ?? input.platform).trim().toLowerCase();
      if (!/^[a-z0-9-]+$/.test(id)) throw { code: "invalid_input", message: "通道前缀只能用小写字母、数字和连字符（-）。" };
      if (store.some((c) => c.id === id)) throw { code: "invalid_input", message: `已经有一条叫「${id}」的通道了。` };
      store.push({
        id,
        platform: input.platform,
        label: input.label?.trim() || id,
        members: membersOf(input.platform, input.members ?? []),
        multiplierBps: input.multiplierBps ?? 10000,
      });
      RETIRED.delete(id);
      if (store.length === 1 && GATEWAY.settings.defaultChannel === "cursor") GATEWAY.settings.defaultChannel = id;
      return delay(gatewayStatus() as T, 360);
    }
    case "gateway_channel_update": {
      const ch = channelStore().find((c) => c.id === args?.id);
      if (!ch) throw { code: "invalid_input", message: `没有这条通道：${String(args?.id)}` };
      const patch = (args?.patch ?? {}) as { label?: string | null; members?: string[] | null; multiplierBps?: number | null };
      if (patch.label?.trim()) ch.label = patch.label.trim();
      if (patch.members) ch.members = membersOf(ch.platform, patch.members);
      if (typeof patch.multiplierBps === "number") ch.multiplierBps = patch.multiplierBps;
      return delay(gatewayStatus() as T, 300);
    }
    case "gateway_channel_delete": {
      const store = channelStore();
      const i = store.findIndex((c) => c.id === args?.id);
      if (i < 0) throw { code: "invalid_input", message: `没有这条通道：${String(args?.id)}` };
      RETIRED.add(store[i]!.id);
      store.splice(i, 1);
      return delay(gatewayStatus() as T, 300);
    }
    case "gateway_account_channels": {
      const platform = String(args?.platform ?? "");
      const accountId = String(args?.accountId ?? "");
      const wanted = new Set((args?.channels as string[]) ?? []);
      const member = membersOf(platform, [accountId])[0];
      if (!member) throw { code: "invalid_input", message: `这个平台没有这个号：${accountId}` };
      for (const ch of channelStore().filter((c) => c.platform === platform)) {
        const has = ch.members.some((m) => m.id === accountId);
        if (wanted.has(ch.id) && !has) ch.members.push(member);
        if (!wanted.has(ch.id) && has) ch.members = ch.members.filter((m) => m.id !== accountId);
      }
      return delay(gatewayStatus() as T, 240);
    }
    case "gateway_start":
      GATEWAY.running = { addr: "127.0.0.1:8787", baseUrl: "http://127.0.0.1:8787", startedAt: new Date().toISOString() };
      return delay(gatewayStatus() as T, 400);
    case "gateway_stop":
      GATEWAY.running = null;
      return delay(gatewayStatus() as T, 300);
    case "gateway_recent_usage":
      return v(usageSummary(1).recent.slice(0, Number(args?.limit)));
    case "gateway_usage":
      return delay(usageSummary(Number(args?.days ?? 7)) as T, 260);
    case "gateway_enroll":
      for (const l of (args?.labels as string[]) ?? []) ROSTER.add(l.toLowerCase());
      return delay(gatewayStatus() as T, 400);
    case "gateway_unenroll":
      ROSTER.delete(String(args?.label ?? "").toLowerCase());
      return delay(gatewayStatus() as T, 300);
    case "gateway_requests":
      return v(REQUESTS.slice(0, Number(args?.limit ?? 100)));
    case "gateway_clear_requests":
      REQUESTS.splice(0);
      return v(undefined);
    case "gateway_update_settings": {
      const patch = (args?.patch ?? {}) as Partial<GatewayStatus["settings"]>;
      if (typeof patch.proxyUrl === "string") {
        patch.proxyUrl = patch.proxyUrl.trim() || null;
      }
      if (typeof patch.publicUrl === "string") {
        patch.publicUrl = patch.publicUrl.trim() || null;
      }
      Object.assign(GATEWAY.settings, Object.fromEntries(Object.entries(patch).filter(([, val]) => val !== undefined)));
      return v({ ...GATEWAY.settings });
    }
    case "gateway_sub_keys_list":
      return v(SUB_KEYS.map((s) => ({ ...s })));
    case "gateway_sub_key_create": {
      const input = (args?.input ?? {}) as SubKeyInput;
      const hex = Math.random().toString(16).slice(2, 10) + Math.random().toString(16).slice(2, 10);
      const rawKey = `nxk-${hex.padEnd(32, "a").slice(0, 32)}`;
      const nowIso = new Date().toISOString();
      const created: SubKeyView = {
        id: `sk-${Math.random().toString(36).slice(2, 8)}`,
        label: input.label?.trim() || "未命名子密钥",
        keyHint: `${rawKey.slice(0, 8)}…${rawKey.slice(-4)}`,
        enabled: input.enabled ?? true,
        multiplierBps: input.multiplierBps ?? 10000,
        perRequestMicros: input.perRequestMicros ?? null,
        allowedChannels: input.allowedChannels?.length ? input.allowedChannels : null,
        clientRoutes: input.clientRoutes ?? null,
        quotaMicros: input.quotaMicros && input.quotaMicros > 0 ? input.quotaMicros : null,
        usedMicros: 0,
        periodAnchorMs: Date.now(),
        expiresAtMs: input.expiresAtMs ?? null,
        rpmLimit: input.rpmLimit && input.rpmLimit > 0 ? input.rpmLimit : null,
        note: input.note?.trim() || null,
        createdAt: nowIso,
        updatedAt: nowIso,
      };
      SUB_KEYS.unshift(created);
      return delay({ key: rawKey, subKey: created, view: created } as T, 220);
    }
    case "gateway_sub_key_update": {
      const sk = SUB_KEYS.find((s) => s.id === args?.id);
      if (!sk) throw { code: "invalid_input", message: "找不到该子密钥。" };
      const patch = (args?.patch ?? {}) as SubKeyPatch;
      if (patch.label != null && patch.label.trim()) sk.label = patch.label.trim();
      if (patch.enabled != null) sk.enabled = patch.enabled;
      if (patch.multiplierBps != null) sk.multiplierBps = patch.multiplierBps;
      if (patch.perRequestMicros !== undefined) {
        sk.perRequestMicros = patch.perRequestMicros != null && patch.perRequestMicros >= 0 ? patch.perRequestMicros : null;
      }
      if (patch.allowedChannels !== undefined) {
        sk.allowedChannels = patch.allowedChannels && patch.allowedChannels.length > 0 ? patch.allowedChannels : null;
      }
      if (patch.quotaMicros !== undefined) {
        sk.quotaMicros = patch.quotaMicros != null && patch.quotaMicros > 0 ? patch.quotaMicros : null;
      }
      if (patch.rpmLimit !== undefined) {
        sk.rpmLimit = patch.rpmLimit != null && patch.rpmLimit > 0 ? patch.rpmLimit : null;
      }
      if (patch.note !== undefined) {
        sk.note = patch.note?.trim() || null;
      }
      sk.updatedAt = new Date().toISOString();
      return delay({ ...sk } as T, 180);
    }
    case "gateway_sub_key_delete": {
      const idx = SUB_KEYS.findIndex((s) => s.id === args?.id);
      if (idx >= 0) SUB_KEYS.splice(idx, 1);
      return delay(undefined as T, 180);
    }
    case "gateway_sub_key_reveal": {
      const sk = SUB_KEYS.find((s) => s.id === args?.id);
      return v(`nxk-${(sk?.id ?? "preview").replace(/[^a-z0-9]/gi, "").padEnd(32, "f").slice(0, 32)}`);
    }
    case "gateway_sub_key_settle_reset": {
      const sk = SUB_KEYS.find((s) => s.id === args?.id);
      if (!sk) throw { code: "invalid_input", message: "找不到该子密钥。" };
      sk.usedMicros = 0;
      sk.periodAnchorMs = Date.now();
      sk.updatedAt = new Date().toISOString();
      return delay({ ...sk } as T, 220);
    }
    case "gateway_sub_key_statement": {
      const sk = SUB_KEYS.find((s) => s.id === args?.id) ?? SUB_KEYS[0];
      if (!sk) throw { code: "invalid_input", message: "找不到该子密钥。" };
      return delay(buildMockStatement(sk, Number(args?.cnyRate ?? 7.25)) as T, 180);
    }
    case "sub_key_self_statement": {
      const sk = SUB_KEYS[0] ?? {
        id: "sk-self",
        label: "我的子密钥",
        keyHint: "nxk-7f3a…91c2",
        enabled: true,
        multiplierBps: 3000,
        usedMicros: 12_410_000,
        periodAnchorMs: NOW - 6 * D,
        createdAt: iso(14 * D),
        updatedAt: iso(12 * 60_000),
      };
      return delay(buildMockStatement(sk, Number(args?.cnyRate ?? 7.25)) as T, 180);
    }
    case "gateway_mint_cursor_jwt": {
      const sub = args?.subKeyId ? `nx_sub:${String(args.subKeyId)}` : "nx_master";
      return v(`eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.${btoa(JSON.stringify({ iss: "nexus", sub }))}.mock_sig_nexus`);
    }
    case "gateway_test_proxy": {
      const proxyUrl = String(args?.proxyUrl ?? "").trim();
      if (!proxyUrl) throw { code: "invalid_input", message: "先填一个代理地址再测试" };
      return delay({ ok: true, proxyUrl, latencyMs: 38, message: "代理连通（HTTP 204 · 38 ms）" } as T, 280);
    }
    case "gateway_reveal_key":
    case "gateway_rotate_key":
      return v("nx-local-7f3a9c2e1b");
    case "gateway_models":
      return v(LOCAL_MODELS);
    case "gateway_try": {
      if (!GATEWAY.running) throw { code: "invalid_input", message: "网关没开。", hint: "先在「本地网关」里开启。" };
      const a = args as { requestId: string; model: string; prompt: string };
      await fakeTry(a.requestId, a.model, a.prompt);
      return undefined as T;
    }

    case "connect_inspect":
      return v(CLIENTS[String(args?.tool)]);
    case "connect_inspect_all":
      return delay(Object.values(CLIENTS) as T, 200);
    case "connect_apply": {
      const a = args as { tool: string; route: ClientRoute };
      const c = CLIENTS[a.tool];
      if (!c) throw { code: "invalid_input", message: `「${a.tool}」没有可以直接写的配置文件。` };
      if (!a.route?.model) throw { code: "invalid_input", message: "先选一个模型。" };
      const created = !c.exists;
      const backup = created || c.revertible ? null : `/Users/me/.roviix/backups/clients/${a.tool}/${c.path.split("/").pop()}.20260903T090000Z`;
      const gatewayStarted = !GATEWAY.running;
      if (gatewayStarted) GATEWAY.running = { addr: "127.0.0.1:8787", baseUrl: "http://127.0.0.1:8787", startedAt: new Date().toISOString() };
      const autostartEnabled = !GATEWAY.settings.autostart;
      GATEWAY.settings.autostart = true;
      GATEWAY.routes[a.tool] = a.route;
      const baseUrl = `http://127.0.0.1:8787/client/${a.tool}`;
      Object.assign(c, { exists: true, baseUrl: a.tool === "claude" ? baseUrl : `${baseUrl}/v1`, model: a.route.model, revertible: true, appliedAt: new Date().toISOString(), pointsTo: "local", scoped: true, keyOk: true, portOk: true });
      const files = [{ path: c.path, created, backup }];
      if (a.tool === "codex") files.push({ path: "/Users/me/.codex/auth.json", created: true, backup: null });
      return delay({ files, gatewayStarted, autostartEnabled, onboarded: a.tool === "claude" && created, baseUrl } as T, 600);
    }
    case "connect_revert": {
      const c = CLIENTS[String(args?.tool)];
      if (!c) throw { code: "invalid_input", message: "没有这个工具。" };
      const restored = c.revertible && c.pointsTo !== "none" ? [c.path] : [];
      Object.assign(c, { exists: false, baseUrl: null, model: null, revertible: false, appliedAt: null, pointsTo: "none", scoped: false, keyOk: null, portOk: null });
      return delay({ restored, removed: restored.length ? [] : [c.path], stripped: [] } as T, 400);
    }
    case "connect_test": {
      const tool = String(args?.tool);
      const route = GATEWAY.routes[tool];
      const requested = tool === "claude" ? "claude-sonnet-4-6" : (route?.model.split("/").slice(1).join("/") ?? "");
      return delay(
        {
          ok: true,
          text: "我是经本地网关转过来的模型，这条链路是通的。",
          requested,
          target: route?.model ?? null,
          channel: route?.model.split("/")[0] ?? null,
          account: route?.model.startsWith("provider/") ? "DeepSeek" : "arvid.pfeffer@outlook.com",
          durationMs: 1840,
          error: null,
        } as T,
        1200,
      );
    }

    case "key_providers_list":
      return delay(PROVIDERS.map((p) => ({ ...p })) as T, 160);
    case "key_providers_save": {
      const input = (args?.input ?? {}) as Partial<KeyProvider> & { apiKey?: string | null };
      const now = new Date().toISOString();
      const existing = PROVIDERS.find((p) => p.id === input.id);
      if (existing) {
        Object.assign(existing, { ...input, id: existing.id, updatedAt: now, keyTail: input.apiKey ? input.apiKey.slice(-4) : existing.keyTail });
        return delay({ ...existing } as T, 300);
      }
      const created: KeyProvider = {
        id: `p-${Math.random().toString(36).slice(2, 8)}`,
        name: input.name ?? "新供应商",
        website: input.website ?? null,
        baseUrl: input.baseUrl ?? "",
        apiFormat: input.apiFormat ?? "openai_chat",
        authField: input.authField ?? "auth_token",
        models: input.models ?? [],
        enabled: true,
        keyTail: input.apiKey ? input.apiKey.slice(-4) : "",
        createdAt: now,
        updatedAt: now,
      };
      PROVIDERS.push(created);
      return delay(created as T, 300);
    }
    case "key_providers_set_enabled": {
      const p = PROVIDERS.find((x) => x.id === args?.id);
      if (p) p.enabled = Boolean(args?.enabled);
      return delay({ ...p } as T, 200);
    }
    case "key_providers_delete": {
      const i = PROVIDERS.findIndex((x) => x.id === args?.id);
      if (i >= 0) PROVIDERS.splice(i, 1);
      return delay(undefined as T, 200);
    }
    case "key_providers_reveal":
      return v("sk-preview-0000-3f9a");
    case "key_providers_models":
      return delay(["deepseek-v4-pro", "deepseek-v4-flash", "deepseek-v4-reasoner", "kimi-k3", "kimi-k3-turbo", "qwen3.8-max", "qwen3.8-coder", "glm-5.2", "glm-5.2-air"] as T, 700);
    case "key_providers_ping": {
      const q = (args?.query ?? {}) as { providerId: string; model?: string | null };
      const p = PROVIDERS.find((x) => x.id === q.providerId);
      if (p?.name === "Wasu") throw { code: "upstream", message: "上游 403：积分余额不足，请充值或联系管理员处理", hint: null };
      return delay({ text: "pong", model: q.model || p?.models[0] || "", durationMs: 820 } as T, 900);
    }

    case "qoder_list":
      return delay(QODER_ACCOUNTS.map((a) => ({ ...a })) as T, 160);
    case "qoder_set_enabled": {
      const a = QODER_ACCOUNTS.find((x) => x.id === args?.id);
      if (a) a.enabled = Boolean(args?.enabled);
      return delay({ ...a } as T, 180);
    }
    case "qoder_set_note": {
      const a = QODER_ACCOUNTS.find((x) => x.id === args?.id);
      if (a) a.note = (args?.note as string | null) ?? null;
      return delay({ ...a } as T, 180);
    }
    case "qoder_remove": {
      const i = QODER_ACCOUNTS.findIndex((x) => x.id === args?.id);
      if (i >= 0) QODER_ACCOUNTS.splice(i, 1);
      return delay(undefined as T, 180);
    }
    case "qoder_refresh_usage": {
      const a = QODER_ACCOUNTS.find((x) => x.id === args?.id);
      if (a?.qoderUsage) {
        a.qoderUsage = { ...a.qoderUsage, checkedAt: new Date().toISOString() };
        a.lastCheckedAt = a.qoderUsage.checkedAt;
      }
      return delay({ ...a } as T, 500);
    }
    case "claude_list":
      return delay(CLAUDE_ACCOUNTS.map((a) => ({ ...a })) as T, 120);
    case "claude_probe_local":
      return delay({ present: false, path: "~/.claude/.credentials.json", also: "钥匙串 Claude Code-credentials" } as T, 80);
    case "claude_login_start":
      return delay({ loginId: "preview", authorizeUrl: "https://claude.ai/oauth/authorize", callbackListening: true } as T, 200);
    case "claude_login_cancel":
      return v(undefined);
    case "claude_import_text":
    case "claude_import_local":
      return delay({ accounts: [], skipped: [] } as T, 200);
    case "kiro_list":
      return delay(KIRO_ACCOUNTS.map((a) => ({ ...a })) as T, 120);
    case "zcode_list":
      return delay(ZCODE_ACCOUNTS.map((a) => ({ ...a })) as T, 120);
    case "antigravity_list":
      return delay(AGY_ACCOUNTS.map((a) => ({ ...a })) as T, 120);

    case "perms_check":
      return v({ ...PERMS, preflightDone: PREFLIGHT_DONE });
    case "perms_request": {
      const id = args?.id as string | null | undefined;
      for (const it of PERMS.items) {
        if (id && it.id !== id) continue;
        if (it.status === "unknown") {
          it.status = DENIED && it.id === "cursor_app" ? "denied" : "ok";
          if (it.status === "ok") it.detail = "刚申请过，已允许。";
        }
      }
      return delay({ ...PERMS, preflightDone: PREFLIGHT_DONE } as T, 900);
    }
    case "perms_mark_preflight":
      PREFLIGHT_DONE = true;
      return v(undefined);
    case "perms_open_settings":
      return v(undefined);

    case "crsr_status":
      return v(CRSR);
    case "crsr_backups":
    case "crsr_get_custom_models":
      return v([]);
    case "crsr_sync_custom_model":
      return v(true);
    case "cursor_direct_status":
      return v({
        cursorRunning: true,
        activeBackendUrl: "http://localhost:8787",
        attachedToGateway: true,
        http2DisabledInSettings: false,
        remoteExtensionInstalled: true,
      });
    case "cursor_direct_launch":
      if (!GATEWAY.running) {
        GATEWAY.running = { addr: "127.0.0.1:8787", baseUrl: "http://127.0.0.1:8787", startedAt: new Date().toISOString() };
      }
      return delay(
        {
          cursorRunning: true,
          activeBackendUrl: `http://localhost:${GATEWAY.settings.port}`,
          attachedToGateway: true,
          http2DisabledInSettings: false,
          remoteExtensionInstalled: true,
          shimPath: "~/.nexus/bin/cursor",
        } as T,
        350,
      );
    case "cursor_direct_launch_remote": {
      const backendUrl = String(args?.backendUrl ?? "").trim() || "https://nexus.example.com";
      return delay(
        {
          cursorRunning: true,
          activeBackendUrl: backendUrl,
          attachedToGateway: true,
          http2DisabledInSettings: false,
          remoteExtensionInstalled: true,
          shimPath: "~/.nexus/bin/cursor",
        } as T,
        350,
      );
    }
    case "cursor_direct_detach":
      return delay(
        {
          cursorRunning: true,
          activeBackendUrl: null,
          attachedToGateway: false,
          http2DisabledInSettings: false,
          remoteExtensionInstalled: false,
        } as T,
        300,
      );

    // ── Mesh 共享网络 ──────────────────────────────────────────────────────────
    case "mesh_get_status":
      return v({
        role: "provider",
        node_id: "node_res_shanghai_8848",
        device_name: "MacBook-Pro-16",
        connected: true,
        broker_url: "https://nexus.roviix.com",
        pairing_code: "NX-CFGH-JKMN-PQRT-VWXY",
        pairing_code_expires_in: 580,
        peers: [
          {
            node_id: "node_studio_4090",
            device_name: "家中台式机 (Mac Studio)",
            status: "connected",
            latency_ms: 18,
            is_self: true,
            shared_channels: ["claude"],
            remote_models: ["claude-sonnet-5", "claude-opus-5"],
            pubkey: "",
            fingerprint: "",
            paired_at: Date.now() - 86400000,
            last_seen_at: Date.now() - 10000,
          },
          {
            node_id: "node_colleague_zhang",
            device_name: "同行好友 (张工的Ubuntu工作站)",
            status: "connected",
            latency_ms: 32,
            is_self: false,
            shared_channels: ["chatgpt"],
            remote_models: ["gpt-6.1-sol", "gpt-5.6-sol", "gpt-5.6-terra"],
            pubkey: "c1".repeat(32),
            fingerprint: "A1B2-C3D4-E5F6-0718-293A",
            paired_at: Date.now() - 3600000,
            last_seen_at: Date.now() - 25000,
          },
        ],
        host_channels: [
          {
            channel_id: "ollama",
            label: "本地 GPU 模型 (Ollama / vLLM)",
            tier: "tier1_local",
            enabled: true,
            max_concurrency: 2,
            allowed_models: ["*"],
          },
          {
            channel_id: "provider",
            label: "商业 API Key (BYOK 供应商)",
            tier: "tier2_byok",
            enabled: true,
            max_concurrency: 3,
            allowed_models: ["*"],
          },
          {
            channel_id: "claude",
            label: "Claude Code CLI (住宅 IP 出口订阅)",
            tier: "tier3_residential",
            enabled: true,
            max_concurrency: 1,
            allowed_models: ["claude-sonnet-5", "claude-opus-5"],
          },
          {
            channel_id: "chatgpt",
            label: "ChatGPT Codex (住宅 IP 出口订阅)",
            tier: "tier3_residential",
            enabled: false,
            max_concurrency: 1,
            allowed_models: ["gpt-6.1-sol", "gpt-5.6-sol"],
          },
        ],
        metrics: {
          total_requests_served: 42,
          active_connections: 1,
          rejected_connections: 0,
        },
        fingerprint: "7F3A-91C2-B84E-0D55-1A6C",
        authorized_peers: [
          {
            pubkey: "d2".repeat(32),
            fingerprint: "5B1E-9A07-C3D8-42F6-E0B1",
            device_name: "同行好友的 MacBook",
            channels: ["claude"],
            paired_at: Math.floor(Date.now() / 1000) - 7200,
            last_seen_at: Math.floor(Date.now() / 1000) - 90,
          },
        ],
        tunnel_encrypted: true,
        tunnel_error: null,
      });

    case "mesh_set_sharing": {
      const enabled = Boolean(args?.enabled);
      return v({
        role: enabled ? "provider" : "disabled",
        node_id: "node_res_shanghai_8848",
        device_name: "MacBook-Pro-16",
        connected: enabled,
        broker_url: "https://mesh.nexus.roviix.com",
        pairing_code: "NX-CFGH-JKMN-PQRT-VWXY",
        pairing_code_expires_in: 580,
        peers: [],
        host_channels: [],
        metrics: {
          total_requests_served: 42,
          active_connections: enabled ? 1 : 0,
          rejected_connections: 0,
        },
        fingerprint: "7F3A-91C2-B84E-0D55-1A6C",
        authorized_peers: [],
        tunnel_encrypted: true,
        tunnel_error: null,
      });
    }

    case "mesh_generate_pairing_code": {
      const maxUses = typeof args?.maxUses === "number" && args.maxUses > 0 ? args.maxUses : 1;
      const ttlSecs = typeof args?.ttlSecs === "number" && args.ttlSecs > 0 ? args.ttlSecs : 600;
      const nowSec = Math.floor(Date.now() / 1000);
      return v({
        code: "NX-CFGH-JKMN-PQRT-VWXY",
        created_at: nowSec,
        expires_at: nowSec + ttlSecs,
        max_uses: maxUses,
        uses_remaining: maxUses,
        ttl_secs: ttlSecs,
      });
    }

    case "mesh_pair_device": {
      const code = ((args?.code as string) || "CFGH").replace(/[^A-Za-z0-9]/g, "");
      const name = (args?.peerName as string) || `Peer-${code.slice(0, 4)}`;
      return v({
        node_id: `node_peer_${code.toLowerCase()}`,
        device_name: name,
        status: "connected",
        latency_ms: 0,
        is_self: false,
        shared_channels: ["chatgpt"],
        remote_models: ["gpt-6.1-sol", "gpt-5.6-sol", "gpt-5.6-terra"],
        pubkey: "e3".repeat(32),
        fingerprint: "C0DE-1A2B-3C4D-5E6F-7081",
        paired_at: Date.now(),
        last_seen_at: Date.now(),
      });
    }

    case "mesh_unpair_device":
      return v(true);
    case "mesh_revoke_authorized_peer":
      return v(true);

    case "mesh_update_peer_channels":
    case "mesh_update_authorized_peer_channels":
      return v(true);
    case "mesh_sync_peer": {
      const peerNodeId = String(args?.peerNodeId ?? "node_peer_demo");
      return delay(
        {
          node_id: peerNodeId,
          device_name: "家中台式机",
          status: "connected",
          latency_ms: 21,
          is_self: false,
          shared_channels: ["cursor", "claude", "chatgpt"],
          remote_models: ["claude-sonnet-5", "gpt-6.1-sol"],
          pubkey: "e3".repeat(32),
          fingerprint: "C0DE-1A2B-3C4D-5E6F-7081",
          paired_at: Math.floor(Date.now() / 1000) - 3600,
          last_seen_at: Math.floor(Date.now() / 1000),
        } as T,
        240,
      );
    }

    case "mesh_update_host_channel":
      return v(true);

    case "mesh_update_device_name":
      return v({
        role: "provider",
        node_id: "node_res_shanghai_8848",
        device_name: (args?.name as string) || "MacBook-Pro",
        connected: true,
        broker_url: "https://mesh.nexus.roviix.com",
        pairing_code: "NX-CFGH-JKMN-PQRT-VWXY",
        pairing_code_expires_in: 580,
        peers: [],
        host_channels: [],
        metrics: { total_requests_served: 42, active_connections: 1, rejected_connections: 0 },
        fingerprint: "7F3A-91C2-B84E-0D55-1A6C",
        authorized_peers: [],
        tunnel_encrypted: true,
        tunnel_error: null,
      });

    case "mesh_update_config":
      return v({
        role: "provider",
        node_id: "node_res_shanghai_8848",
        device_name: "MacBook-Pro-16",
        connected: true,
        broker_url: "https://mesh.nexus.roviix.com",
        pairing_code: null,
        pairing_code_expires_in: null,
        peers: [],
        host_channels: [],
        metrics: {
          total_requests_served: 42,
          active_connections: 1,
          rejected_connections: 0,
        },
        fingerprint: "7F3A-91C2-B84E-0D55-1A6C",
        authorized_peers: [],
        tunnel_encrypted: true,
        tunnel_error: null,
      });


    default:
      console.warn("[preview] 没有 fixture 的命令", cmd, args);
      return v(undefined);
  }
}
