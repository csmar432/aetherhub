/**
 * Rust 侧类型的 TypeScript 镜像。
 *
 * 手写而不是自动生成：这些类型是**契约**，手写逼着我们在改 Rust 结构时同步想一遍
 * 前端要怎么显示。字段名与 `#[serde(rename_all = "camelCase")]` 的产物一一对应。
 */

// ── 错误 ────────────────────────────────────────────────────────────────────

/** 与 `aetherhub_core::ErrorCode` 一一对应。前端按它分支。 */
export type ErrorCode =
  | "invalid_input"
  | "cursor_not_found"
  | "cursor_schema_drift"
  | "cursor_running"
  | "cursor_control"
  | "unsupported_platform"
  | "profile_not_found"
  | "profile_incomplete"
  | "backup_not_found"
  | "account_not_found"
  | "account_exists"
  | "secret_missing"
  | "database"
  | "io"
  | "network"
  | "upstream"
  | "unauthorized"
  | "forbidden"
  | "oauth_timeout"
  | "cancelled"
  | "busy"
  | "not_logged_in"
  | "internal";

export interface AppError {
  code: ErrorCode;
  /** 直接显示给用户。 */
  message: string;
  /** 下一步该做什么。有就一并显示。 */
  hint?: string;
}

// ── Cursor 自检 ─────────────────────────────────────────────────────────────

export interface SchemaCheck {
  dbPresent: boolean;
  tablePresent: boolean;
  presentKeys: string[];
  missingKeys: string[];
  /** 库里有、Cursor 3.21 已知键表之外的 `cursorAuth/*` 键。多出来不等于改名。 */
  unknownAuthKeys: string[];
  /**
   * 其中像是把 token 改了名的键（名字里带 token，或值是 JWT）。
   * 没有必需 token 时，`writable` 只看它。界面照读 `writable`，不要自己再用这张表判一遍。
   */
  driftAuthKeys: string[];
  cursorVersion?: string | null;
  /**
   * 能不能写 Cursor 的登录态。**Rust 算好的，界面照读。**
   *
   * 别在这边重新拼一遍判据 —— 拼过两遍，两遍不一样：一台刚装好还没登录的 Cursor
   * 在设置页顶着「格式与预期不符」的横幅，切号页却是好的。判据只有 `SchemaCheck::writable` 一处。
   */
  writable: boolean;
  /** 不能写时给用户的那句话；能写时是 null。 */
  blockedReason?: string | null;
}

export interface LatestReleaseInfo {
  version: string;
  url: string;
  notes?: string | null;
}

export interface AppStatus {
  version: string;
  /** 运行形态：桌面客户端（默认）或无头服务端（`aetherhubd`）。 */
  runtimeMode?: "desktop" | "server";
  /** 服务端数据目录（仅 `server` 模式返回，供设置页展示）。 */
  dataDir?: string | null;
  cursor: SchemaCheck;
  cursorUserDir: string;
  /** **生效的**安装目录。探不到、或者填的那个里面没有 Cursor，都是 null。 */
  cursorAppDir?: string | null;
  /** 用户填的安装目录原文。填了却没生效 = 那个目录里没有 Cursor。 */
  cursorAppDirSetting: string;
  cursorVersion?: string | null;
  switchMachineIds: boolean;
  backupKeep: number;
}

export interface ActivityEntry {
  id: number;
  at: string;
  level: "info" | "warn" | "error";
  scope: string;
  email?: string | null;
  message: string;
}

// ── 切号 ────────────────────────────────────────────────────────────────────

export interface MachineProfile {
  "telemetry.machineId": string;
  "telemetry.macMachineId": string;
  "telemetry.devDeviceId": string;
  "telemetry.sqmId": string;
  machineidFile?: string;
}

export interface AuthSummary {
  email?: string | null;
  membership?: string | null;
  signupType?: string | null;
  subscriptionStatus?: string | null;
  hasAccessToken: boolean;
  hasRefreshToken: boolean;
  keyCount: number;
}

export interface SwitchProfile {
  id: string;
  email: string;
  membership?: string | null;
  signupType?: string | null;
  note?: string | null;
  machineIds: MachineProfile;
  createdAt: string;
  updatedAt: string;
  lastSwitchedAt?: string | null;
  /** 这一档的登录态还在不在。没有 = 切不进去。 */
  hasAuth: boolean;
  isCurrent: boolean;
}

export interface Overview {
  current?: AuthSummary | null;
  machineIdShort: string;
  machineIdOwner?: string | null;
  hasOriginalMachine: boolean;
  /** Cursor 此刻在不在跑。热切需要它在跑；界面据此决定确认文案。 */
  cursorRunning: boolean;
  check: SchemaCheck;
}

export type BackupReason = "pre-switch" | "pre-restore" | "manual";

export interface AuthBackup {
  id: string;
  email?: string | null;
  createdAt: string;
  reason: BackupReason;
}

/** 切号进度。与 `aetherhub_switcher::SwitchProgress` 的 tagged union 对齐。 */
export type SwitchProgress =
  | { step: "started"; email: string }
  | { step: "backedUp"; backupId: string; email?: string | null }
  | { step: "backupSkipped" }
  | { step: "hotLoginSent" }
  | { step: "hotLoginConfirmed" }
  /** 热切收尾：补写邮箱 / 档位 / 显示名缓存，否则 Cursor 菜单里还是上一个号的名字。 */
  | { step: "hotProfileWritten"; written: number; removed: number }
  | { step: "cursorQuit"; wasRunning: boolean; forced: boolean }
  | { step: "authWritten"; keys: number }
  | { step: "machineSwitched"; machineIdShort: string }
  | { step: "cursorLaunched" }
  | { step: "done"; email: string }
  | { step: "failed"; failedAt: string; message: string; backupId?: string | null };

export interface SwitchOutcome {
  email: string;
  backupId?: string | null;
  machineSwitched: boolean;
  cursorRelaunched: boolean;
  /** 是否走了热切（不退出 Cursor）。 */
  hot: boolean;
}

export interface IsolatedProfileLaunch {
  profileDir: string;
  machineShort: string;
  extensionsShared: boolean;
}

export interface AccountHealthProbe {
  ok: boolean;
  email: string;
  membership?: string | null;
  subscriptionStatus?: string | null;
  autoPercentUsed?: number | null;
  apiPercentUsed?: number | null;
  warning?: string | null;
}

// ── 我的账号 ─────────────────────────────────────────────────────────────────

export type AccountSource = "local" | "purchased";
export type AccountStatus = "active" | "needs_login" | "dead";

export interface BotQuota {
  percentUsed?: number;
  periodStart?: number;
  /** 下次重置，epoch ms。Bot 是**周**额，与月账期不是一回事。 */
  resetAt?: number;
  hasAvailable?: boolean;
  access?: "granted" | "blocked";
  blockReason?: string;
  planLabel?: string;
}

export interface ModelUsage {
  model: string;
  tier?: number;
  cents: number;
  input: number;
  output: number;
  cacheRead: number;
  cacheWrite: number;
}

/**
 * 一段时间窗（今天 / 近 7 天）内的花费。`cents` 是按模型明细汇总的，与本账期那个
 * 结算过的 `spendCents` 不是同一口径，差几美分正常。
 */
export interface UsageWindow {
  /** 窗口起止，epoch ms。 */
  start: number;
  end: number;
  cents: number;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheWriteTokens: number;
  baseCostMicros?: number;
  billedMicros?: number;
  byModel: ModelUsage[];
}

/** 一笔 Cursor 赠送的积分（credit grant）。这是「积分」；账期里的 bonus 是厂商补贴的免费加量，不是它。 */
export interface CreditGrant {
  displayName?: string | null;
  totalCents: number;
  remainingCents: number;
  /** epoch ms */
  expiresAt?: number | null;
}

/** 单次调用的用量明细项（来自官方 GetFilteredUsageEvents）。 */
export interface UsageEventItem {
  timestamp: number;
  model: string;
  kind?: string;
  requests: number;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheWriteTokens: number;
  totalCents: number;
  chargedCents: number;
  isHeadless?: boolean;
}

/** 某段时间范围内的调用明细分页报告。 */
export interface UsageEventsReport {
  totalCount: number;
  page: number;
  pageSize: number;
  events: UsageEventItem[];
}

export interface AccountUsage {
  fetchedAt: string;
  email?: string;
  accountCreatedAt?: string;
  plan?: string;
  subscriptionStatus?: string;
  isYearlyPlan?: boolean;
  isTeamMember?: boolean;
  pendingCancellationDate?: string;
  /** 月账期起止，epoch ms。 */
  cycleStart?: number;
  cycleEnd?: number;
  bot?: BotQuota;
  totalPercentUsed?: number;
  autoPercentUsed?: number;
  apiPercentUsed?: number;
  includedCents?: number;
  bonusCents?: number;
  /** Cursor 赠送的 credit grant，单位美分。1 积分 = $1。没有赠送时缺席。 */
  creditGrantTotalCents?: number;
  creditGrantUsedCents?: number;
  creditGrantRemainingCents?: number;
  /** 每一笔赠送的明细：叫什么、还剩多少、什么时候过期。没有赠送时缺席。 */
  creditGrants?: CreditGrant[];
  spendCents?: number;
  planLimitCents?: number;
  onDemandEnabled?: boolean;
  onDemandUsedCents?: number;
  onDemandLimitCents?: number | null;
  inputTokens?: number;
  outputTokens?: number;
  cacheReadTokens?: number;
  cacheWriteTokens?: number;
  byModel?: ModelUsage[];
  /** 今天（本地零点起）/ 近 7 天。老快照、或那两问没回来时缺席，界面退回只看本账期。 */
  today?: UsageWindow;
  week?: UsageWindow;
  /** `apiKey`：这次快照来自 crsr_ 兑票后的逐条事件，没有额度百分比。 */
  via?: string;
}

/**
 * Stripe 门户读到的订阅账单。金额是 Stripe 最小货币单位（美元是美分，日元是日元）。
 * 门户 URL / ephemeral key **不在这个结构里**。
 */
export type DiscountState = "unknown" | "none" | "active" | "expired";

export interface BillingDiscount {
  state?: DiscountState;
  name?: string;
  percentOff?: number;
  amountOff?: number;
  currency?: string;
  /** `once` / `repeating` / `forever` */
  duration?: string;
  durationInMonths?: number;
  /** 绑到订阅上的起止，epoch ms。 */
  startsAt?: number;
  endsAt?: number;
}

export interface BillingItem {
  name?: string;
  interval?: string;
  unitAmount?: number;
  quantity?: number;
  currency?: string;
}

export interface BillingInvoiceLine {
  description?: string;
  amount?: number;
  quantity?: number;
}

export interface BillingInvoice {
  number?: string;
  created?: number;
  status?: string;
  description?: string;
  subtotal?: number;
  total?: number;
  amountDue?: number;
  amountPaid?: number;
  amountRemaining?: number;
  currency?: string;
  periodStart?: number;
  periodEnd?: number;
  discounts?: BillingDiscount[];
  lines?: BillingInvoiceLine[];
}

export interface AccountBilling {
  fetchedAt: string;
  currency?: string;
  collectionMethod?: string;
  subscriptionStatus?: string;
  interval?: string;
  currentPeriodStart?: number;
  currentPeriodEnd?: number;
  cancelAtPeriodEnd?: boolean;
  canceledAt?: number;
  items?: BillingItem[];
  listPrice?: number;
  currentAmount?: number;
  discountState: DiscountState;
  discount?: BillingDiscount | null;
  invoices?: BillingInvoice[];
}

export interface Account {
  id: string;
  email: string;
  source: AccountSource;
  status: AccountStatus;
  note?: string | null;
  tags: string[];
  membership?: string | null;
  signupType?: string | null;
  workosUserId?: string | null;
  usage?: AccountUsage | null;
  billing?: AccountBilling | null;
  lastCheckedAt?: string | null;
  lastError?: string | null;
  codeChannel: string;
  codeChannelResolved?: string | null;
  lastCodeAt?: string | null;
  hasRefresh: boolean;
  /** 存着一把 access JWT。没 refresh 的号全靠它（「仅会话」），到期退回待登录。 */
  hasAccess: boolean;
  /** 那把 access 的到期时刻（ISO）。判「仅会话的号还活着没」用它，不用解密。 */
  accessExpiresAt?: string | null;
  /**
   * 那把 access JWT 的 `type`：`session`（桌面会话，可直接切进 Cursor）/ `web`（网站会话，
   * 切号前会先自动转成 session）/ 其它。`null` = 还没解析出来或没有 access。
   */
  accessTokenType?: string | null;
  hasPassword: boolean;
  hasEmailPassword: boolean;
  hasRecoveryEmail: boolean;
  /** 长期 `crsr_…` User API Key。不能切号，session 过期后仍能查基础用量。 */
  hasApiKey: boolean;
  /** 另存着一把当初导入的网站会话 JWT。转成桌面 session 之后 Access 是 session，这一份还在。 */
  hasWeb?: boolean;
  createdAt: string;
  updatedAt: string;
  /** 入库序号（rowid）。同一秒导入的一批号靠它保持导入顺序。 */
  seq: number;
  /** 归档时刻；缺席 = 没归档。归档的号默认不列、不刷、不进网关候选，凭证原样留着。 */
  archivedAt?: string | null;
  /**
   * 「此刻能不能用」的唯一答案，Rust 侧算好带过来（`Account::availability`）。
   * 卡片、分布条、筛子、抽屉都只认它——别在前端再用 status / hasRefresh 拼一套。
   */
  availability: Availability;
}

/**
 * long_lived：有 refresh，可自动续期 · ide_session：桌面/IDE 会话（可直接进 Cursor IDE）·
 * web_session：网页会话（仅网页/待转长期号）· api_key：只有 crsr_ ·
 * logged_out：掉登录（上游拒了 / 过期 / 只有密码）· dead：refresh 被拒又没密码，救不回来。
 */
export type Availability = "long_lived" | "ide_session" | "web_session" | "api_key" | "logged_out" | "dead";

export type SecretKind =
  | "refresh"
  | "access"
  | "web"
  | "cursorPassword"
  | "emailPassword"
  | "recoveryEmail"
  | "apiKey";

/** 刚铸出来的一把 `crsr_`。不含完整钥匙——要看完整的去凭证页点「显示」。 */
export interface MintedApiKey {
  name: string;
  /** `crsr_…1a2b`，只够确认确实铸出来了。 */
  masked: string;
  expiresAt?: string | null;
}

/** 批量导入的预览：每一条会不会被收下、为什么。 */
export interface ImportRow {
  email: string;
  accepted: boolean;
  reason: string;
  hasRefresh: boolean;
  hasPassword: boolean;
  hasEmailPassword: boolean;
  hasAccess?: boolean;
  hasApiKey?: boolean;
}

export interface ImportPreview {
  rows: ImportRow[];
  /** 完全认不出的行，原样带回来让人自己看。 */
  skipped: string[];
  acceptedCount: number;
  rejectedCount: number;
}

export interface ImportOutcome {
  imported: number;
  skipped: number;
  failures: string[];
  /** 收下的号的 id，按清单顺序。勾了「顺手配置」时，后台只配这一批。 */
  ids: string[];
}

/* ── 自动配置 ────────────────────────────────────────────────────────────── */

/** 与 Rust `aetherhub_accounts::ProvisionStep` 对齐。数组顺序就是执行顺序。 */
export type ProvisionStep =
  | "mintApiKey"
  | "convertSession"
  | "onDemand"
  | "dataRetention"
  | "refreshUsage";

/** 与 Rust `aetherhub_accounts::ProvisionPlan` 对齐。 */
export interface ProvisionPlan {
  mintApiKey: boolean;
  convertSession: boolean;
  onDemand: boolean;
  /** 按需的每月上限（美分）。缺席 / null = 不封顶。 */
  onDemandLimitCents?: number | null;
  dataRetention: boolean;
  refreshUsage: boolean;
}

/** `skipped` 是前置条件不满足（已经配好了），**不是**错误——两者要能分开看。 */
export type ProvisionStepState = "done" | "skipped" | "failed";

export interface ProvisionStepReport {
  step: ProvisionStep;
  state: ProvisionStepState;
  /** 跳过的原因，或上游的错误。成功时缺席。 */
  message?: string | null;
}

/** 与 Rust `aetherhub_accounts::ProvisionReport` 对齐。 */
export interface ProvisionReport {
  id: string;
  email: string;
  steps: ProvisionStepReport[];
}

/** 导出账号清单的结果。只有路径和条数 —— 文件内容（明文凭证）没经过 IPC。 */
export interface ExportOutcome {
  path: string;
  count: number;
}

/** `~/.aetherhub/backups` 里的一份整库快照。只是文件的元信息，内容不经过 IPC。 */
export interface LocalBackup {
  fileName: string;
  path: string;
  /** `manual`、`pre-restore`（还原前自动留的那份），或 `encrypted-vault`（加密保险箱）。 */
  reason: "manual" | "pre-restore" | "encrypted-vault";
  createdAt: string;
  sizeBytes: number;
}

/** 一次还原：还原了哪份，以及还原前的状态被另存成了哪份。 */
export interface RestoreOutcome {
  restored: string;
  safety: LocalBackup;
}

export type OauthState =
  | { state: "waiting"; uuid: string; elapsedSecs: number }
  | { state: "succeeded"; uuid: string; email?: string | null }
  | { state: "failed"; uuid: string; message: string }
  | { state: "cancelled"; uuid: string };

export interface OauthStarted {
  uuid: string;
  loginUrl: string;
  openedPrivate?: boolean;
}

/** Cursor 侧一条活跃会话（IDE / 网页 / …）。 */
export interface ActiveSession {
  sessionId: string;
  sessionType: string | number;
  createdAt?: string;
  expiresAt?: string;
  isCurrent: boolean;
}

/** 一键踢会话的结果。 */
export interface KickOutcome {
  listed: number;
  revoked: number;
  kept: number;
  failed: number;
  keptCurrent: boolean;
  refreshAlive: boolean;
}

// ── CRSR 补丁（原生 Agent 面板走 crsr_ API Key）──────────────────────────────

export type CrsrStep =
  | "preflight"
  | "backup"
  | "quit_cursor"
  | "write"
  | "verify"
  | "launch"
  | "done";

export interface CrsrProgress {
  step: CrsrStep;
  detail: string;
}

export type CrsrOperation = "install" | "uninstall" | "restore";

export interface CrsrBackup {
  id: string;
  createdAt: string;
  operation: CrsrOperation;
  cursorVersion: string;
  files: number;
  /** prepared | committed | rolled_back */
  state: string;
  error: string | null;
}

/** 给界面看的、不含秘密的凭证摘要。 */
export interface CrsrCredentialInfo {
  accountEmail: string | null;
  accountId: string | null;
  expiresAtMs: number | null;
  expired: boolean;
  canRenew: boolean;
  gatewayUrl?: string | null;
}

export interface CrsrStatus {
  cursorVersion: string | null;
  supportedVersion: string;
  versionSupported: boolean;
  installed: boolean;
  complete: boolean;
  hits: number;
  expectedHits: number;
  anchors: number;
  patchedFiles: string[];
  sandConflict: string | null;
  backups: number;
  credential: CrsrCredentialInfo | null;
}

export interface CrsrOutcome {
  operation: CrsrOperation;
  wrote: boolean;
  filesWritten: number;
  backupId: string | null;
  cursorRelaunched: boolean;
  status: CrsrStatus;
}

export interface DirectTakeoverStatus {
  cursorRunning: boolean;
  activeBackendUrl: string | null;
  attachedToGateway: boolean;
  http2DisabledInSettings: boolean;
  remoteExtensionInstalled: boolean;
  shimPath?: string | null;
}

// ── 本地网关 ─────────────────────────────────────────────────────────────────

export interface GatewaySettings {
  port: number;
  /** 监听 IP（默认 `127.0.0.1` 仅本机；服务端可设 `0.0.0.0` 或内网 IP）。 */
  bindHost?: string;
  autostart: boolean;
  /** 强制上游模型；null/缺省 = 不强制。 */
  forceModel: string | null;
  /** 裸名 / 空模型走哪条通道。出厂 cursor。 */
  defaultChannel: string;
  /** 可选出站本地代理（http:// / socks5:// / socks5h://）；null/缺省 = 直连。 */
  proxyUrl?: string | null;
  /** 可选对外公网 / 局域网基地址（如 https://ai.example.com 或 http://192.168.1.10:8787）。 */
  publicUrl?: string | null;
}

export interface GatewaySettingsPatch {
  port?: number;
  bindHost?: string;
  autostart?: boolean;
  forceModel?: string | null;
  defaultChannel?: string;
  proxyUrl?: string | null;
  publicUrl?: string | null;
}

export interface ProxyTestOutcome {
  ok: boolean;
  proxyUrl: string;
  latencyMs: number;
  message: string;
}

export interface GatewayRunning {
  addr: string;
  baseUrl: string;
  startedAt: string;
}

export type GatewayCandidateState =
  | { kind: "ready" }
  | { kind: "current" }
  | { kind: "exhausted"; reason: string; retryInSecs: number }
  | { kind: "quota_line" }
  | { kind: "cooled"; models: string[]; secsLeft: number };

export interface GatewayCandidate {
  label: string;
  /** cursor_login | stored */
  source: string;
  /** 用的是真机码（Cursor 正登着的号）。 */
  pinned: boolean;
  storedId: string | null;
  percentUsed: number | null;
  state: GatewayCandidateState;
}

/** 名单外、但此刻有来源能给出凭证的号：「添加」弹窗列的就是它们。 */
export interface GatewayAvailable {
  label: string;
  /** cursor_login | stored */
  source: string;
  pinned: boolean;
  percentUsed: number | null;
}

export interface GatewayLane {
  current: string | null;
  /** 名单里、此刻有来源给出凭证的号，按接力顺序。 */
  candidates: GatewayCandidate[];
  /** 名单里、但此刻没有任何来源给出凭证的号（小写邮箱）。 */
  missing: string[];
  available: GatewayAvailable[];
}

/**
 * 用户建的一条通道的 id，也就是 `{id}/{模型}` 里那一段（`claude`、`claude-work`）。
 * 通道是用户建的，所以 id 随用户起；号和后端从哪来看 `ChannelSnapshot.platform`。
 */
export type GatewayChannelId = string;

/**
 * 能建通道的平台。与 Rust `platform::PLATFORMS` 对齐；也是账号页签的平台 id。
 * `provider` 是用户自己的 API Key 供应商——它的「号」是一家家供应商。
 */
export type ChannelPlatform =
  | "chatgpt"
  | "kiro"
  | "zcode"
  | "qoder"
  | "claude"
  | "antigravity"
  | "grokbot"
  | "copilot"
  | "provider"
  | "amazon-quick"
  | "trae"
  | "loomy"
  | "quwork"
  | "raccoon"
  | "codearts"
  | "kimicode"
  | "catpaw"
  | "workbuddy"
  | "doubao"
  | "qwen-code"
  | "iflow"
  | "bailian-coding"
  | "opencode-zen";

/** 用户挑进一条通道的号。`id` 是平台账号表里的主键（供应商是供应商 id），`label` 是加进来时的显示名。 */
export interface ChannelMember {
  id: string;
  label: string;
}

/** 一条用户建的通道的快照。与 Rust `service::ChannelSnapshot` 对齐。 */
export interface ChannelSnapshot {
  id: GatewayChannelId;
  /** 号和后端来自哪个平台。 */
  platform: ChannelPlatform | (string & {});
  label: string;
  /** `/v1/models` 的 owned_by：openai / xai / aws。 */
  vendor: string;
  /** 通道计费倍率基点（10000 = 1.00×）。 */
  multiplierBps?: number;
  /** 挑进来的号，按加进来的顺序。它们此刻的状态在 `lane` 里。 */
  members: ChannelMember[];
  /** 有没有号能接聊天。 */
  ready: boolean;
  /** 有没有号能接媒体（生图 / 生视频）。没有媒体能力的通道恒为 false。 */
  mediaReady: boolean;
  lane: GatewayLane;
  chatModels: string[];
  imageModels: string[];
  videoModels: string[];
  /**
   * 显式路由前缀。第一个是这条通道自己的（`claude-work/`）；这个平台排在最前的那条通道还带着
   * 平台自己的前缀和别名（`claude/`、`codex/`、`xai/` …）。
   */
  prefixes: string[];
}

export type GatewayChannelView = ChannelSnapshot;

/** 新建一条通道。与 Rust `service::ChannelInput` 对齐。 */
export interface ChannelInput {
  platform: string;
  /** 前缀；空着由网关按平台名起一个没人用的。 */
  id?: string | null;
  label?: string | null;
  /** 挑进来的号（账号 id）。 */
  members: string[];
  /** 通道计费倍率基点（10000 = 1.00×）。 */
  multiplierBps?: number;
}

/** 改一条通道。前缀建好后不能改。与 Rust `service::ChannelPatch` 对齐。 */
export interface ChannelPatch {
  label?: string | null;
  /** 整份换掉成员；缺省 = 不动。 */
  members?: string[] | null;
  /** 通道计费倍率基点（10000 = 1.00×）。 */
  multiplierBps?: number | null;
}

// ── 分发子密钥（Sub-Keys）与先跑后付（Run-Pay）对账 ──────────────────────────

export interface SubKeyView {
  id: string;
  label: string;
  keyHint: string;
  enabled: boolean;
  multiplierBps: number;
  perRequestMicros?: number | null;
  allowedChannels?: string[] | null;
  allowedModels?: string[] | null;
  clientRoutes?: Record<string, ClientRoute> | null;
  quotaMicros?: number | null;
  usedMicros: number;
  dailyQuotaMicros?: number | null;
  dailyUsedMicros?: number;
  dailyDayUtc?: number;
  periodAnchorMs: number;
  expiresAtMs?: number | null;
  rpmLimit?: number | null;
  note?: string | null;
  createdAt: string;
  updatedAt: string;
}

export interface SubKeyInput {
  label: string;
  enabled?: boolean | null;
  multiplierBps?: number | null;
  perRequestMicros?: number | null;
  allowedChannels?: string[] | null;
  allowedModels?: string[] | null;
  clientRoutes?: Record<string, ClientRoute> | null;
  quotaMicros?: number | null;
  dailyQuotaMicros?: number | null;
  expiresAtMs?: number | null;
  rpmLimit?: number | null;
  note?: string | null;
}

export interface SubKeyPatch {
  label?: string | null;
  enabled?: boolean | null;
  multiplierBps?: number | null;
  perRequestMicros?: number | null;
  allowedChannels?: string[] | null;
  allowedModels?: string[] | null;
  clientRoutes?: Record<string, ClientRoute> | null;
  quotaMicros?: number | null;
  dailyQuotaMicros?: number | null;
  expiresAtMs?: number | null;
  rpmLimit?: number | null;
  note?: string | null;
}

export interface SubKeyCreated {
  key: string;
  subKey: SubKeyView;
  view?: SubKeyView;
}

export interface SubKeyModelBreakdown {
  model: string;
  calls: number;
  okCalls: number;
  inputTokens: number;
  cacheReadTokens: number;
  cacheWriteTokens: number;
  outputTokens: number;
  baseCostMicros: number;
  billedMicros: number;
}

export interface SubKeyStatement {
  subKeyId: string;
  label: string;
  periodStartMs: number;
  periodEndMs: number;
  calls: number;
  okCalls: number;
  inputTokens: number;
  cacheReadTokens: number;
  cacheWriteTokens: number;
  outputTokens: number;
  baseCostMicros: number;
  billedMicros: number;
  multiplierBps: number;
  cnyRate: number;
  payableUsd: number;
  payableCny: number;
  byModel: SubKeyModelBreakdown[];
  receiptText: string;
}

/** 建通道、往通道里挑号时列的一个号。与 Rust `service::PlatformAccountView` 对齐。 */
export interface PlatformAccountView {
  id: string;
  label: string;
  /** 账号自己的开关：关掉 = 暂停，它在哪条通道里都不接请求。 */
  enabled: boolean;
  /** 此刻能不能出流量：开着、有凭证、没被判失效。 */
  usable: boolean;
  /** 已经在哪几条通道里。 */
  channels: string[];
}

/** 一个异步媒体任务（生视频）。与 Rust `media::MediaJob` 对齐。 */
export interface MediaJob {
  requestId: string;
  channel: string;
  account: string;
  model: string;
  /** generate | edit | extend */
  op: string;
  /** pending | done | failed | expired */
  status: string;
  videoUrl: string | null;
  durationSecs: number | null;
  resolution: string | null;
  createdMs: number;
  updatedMs: number;
}

export interface GatewayStatus {
  running: GatewayRunning | null;
  settings: GatewaySettings;
  restartNeeded: boolean;
  apiKeySet: boolean;
  /** Cursor 的 InferenceService/Stream 平台级停用原因；号池与账号状态仍原样保留。 */
  cursorInferenceUnavailableReason?: string | null;
  lane: GatewayLane;
  /** 用户建的通道（订阅平台的、供应商的），按用户排的顺序。号本身在各自的账号页签管。 */
  channels: ChannelSnapshot[];
  /** 最近的异步媒体任务（生视频），新的在前。 */
  mediaJobs: MediaJob[];
  /** 按客户端的路由：键是 claude / codex / opencode / grok / pi / dsh / cursor。 */
  routes: Record<string, ClientRoute>;
}

/**
 * 一个客户端的路由。与 Rust `routes::ClientRoute` 对齐。
 *
 * 客户端配置里写的是网关上它自己的口（`/client/claude`）。从那里进来的请求照这份路由选模型，
 * 改了下一发就生效——不用重写配置、不用重启客户端。
 */
export interface ClientRoute {
  /** 主模型，`{通道}/{模型}`。Claude Code 的 Sonnet 档与没单独配的档走它。 */
  model: string;
  /** Claude Code 另外三档；空 = 跟主模型（Fable 先跟 Opus）。 */
  opus?: string | null;
  haiku?: string | null;
  fable?: string | null;
  /** Claude Code 按 1M 上下文算预算。 */
  context1m?: boolean;
  /** 接入时写进客户端配置的模型名（只读，网关自己记的）。 */
  aliases?: string[];
}

/** 最近请求的一行明细。与 Rust `reqlog::LogEntry` 对齐。 */
export interface RequestLogEntry {
  id: number;
  at: string;
  /** 从哪个客户端的口进来（claude / codex …）。直接打 `/v1` 的是 null。 */
  client: string | null;
  dialect: string;
  stream: boolean;
  /** 客户端报的模型名。 */
  requested: string;
  /** 按路由换算后实际要的模型；和 requested 一样时为 null。 */
  target: string | null;
  channel: string | null;
  account: string | null;
  routed: string | null;
  ok: boolean;
  status: number;
  kind: string | null;
  error: string | null;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  ttftMs: number | null;
  durationMs: number;
  /** 同一次请求里第几次尝试（换号 / 换一家重来时 > 1）。 */
  attempt: number;
}

// ── ChatGPT 订阅号（本地网关的第二种号源）──────────────────────────────────────

/** 一个滚动窗口。primary 通常是 5 小时、secondary 是 7 天，以 `windowMinutes` 为准。 */
export interface ChatGptUsageWindow {
  usedPercent: number | null;
  /** 窗口重置时刻（Unix 毫秒）。 */
  resetAtMs: number | null;
  windowMinutes: number | null;
}

/** `/wham/usage` 里按模型单独计的一桶（Spark 等）。与 Rust `RateLimitBucket` 对齐。 */
export interface ChatGptRateLimitBucket {
  name: string | null;
  feature: string | null;
  allowed: boolean | null;
  limitReached: boolean | null;
  primary: ChatGptUsageWindow | null;
  secondary: ChatGptUsageWindow | null;
}

/** Codex 点数。没点数的号 `hasCredits=false`，别把 balance "0" 画成「有 0 点」。 */
export interface ChatGptCredits {
  hasCredits: boolean | null;
  unlimited: boolean | null;
  overageLimitReached: boolean | null;
  balance: string | null;
  resetAvailable: number | null;
}

/** 与 Rust `aetherhub_chatgpt::CodexUsage` 对齐。 */
export interface ChatGptUsage {
  primary: ChatGptUsageWindow | null;
  secondary: ChatGptUsageWindow | null;
  planType: string | null;
  checkedAt: string;
  /** response-headers | wham/usage */
  source: string;
  additional?: ChatGptRateLimitBucket[];
  credits?: ChatGptCredits | null;
  allowed?: boolean | null;
  limitReached?: boolean | null;
  userId?: string | null;
}

/** 本地网关走这个号的合计。不是 ChatGPT 网页上的终身用量。 */
export interface ChatGptTraffic {
  requests: number;
  tokens: number;
  errors: number;
  days: number;
}

/**
 * ChatGPT 订阅快照。与 Rust `aetherhub_chatgpt::ChatGptBilling` 对齐。
 * 没有标价 / 券 / 发票——Codex OAuth 打不开网页 Stripe 门户。
 * `null` 是「没读到」，不是「没有订阅 / 不会续费」。
 */
export interface ChatGptBilling {
  planType: string | null;
  subscriptionPlan: string | null;
  hasActiveSubscription: boolean | null;
  expiresAt: string | null;
  willRenew: boolean | null;
  billingPeriod: string | null;
  checkedAt: string;
  /** accounts/check | wham/accounts/check | subscriptions */
  source: string;
}

export type ChatGptStatus = "active" | "needs_login" | "dead";

export interface CodexDeviceIds {
  installationId: string;
  executorInstallationId: string;
  executorProfileId: string;
  createdAt: string;
}

export interface CodexSwitchStatus {
  codexHome: string;
  activeAccountRef: string | null;
  activeEmail: string | null;
  currentInstallationId: string | null;
  hasOriginalBackup: boolean;
  backupCount: number;
  codexDesktopRunning: boolean;
}

export interface CodexSwitchOptions {
  forceRefresh?: boolean;
  rotateDeviceId?: boolean;
  clearModelsCache?: boolean;
  autoRestartDesktop?: boolean;
}

export interface CodexSwitchOutcome {
  accountId: string;
  email: string | null;
  accountRef: string;
  refreshedToken: boolean;
  deviceIds: CodexDeviceIds;
  deviceRotated: boolean;
  backupPath: string | null;
  modelsCacheCleared: boolean;
  codexDesktopRunning: boolean;
  desktopRestarted: boolean;
  warning: string | null;
}

/** 与 Rust `aetherhub_chatgpt::ChatGptAccount` 对齐。**没有任何凭证字段。** */
export interface ChatGptAccount {
  id: string;
  /** chatgpt_account_id：上游侧的账号身份。 */
  accountRef: string;
  email: string | null;
  planType: string | null;
  userId: string | null;
  organizationId: string | null;
  organizationTitle: string | null;
  status: ChatGptStatus;
  /** 进不进网关接力队。 */
  enabled: boolean;
  note: string | null;
  usage: ChatGptUsage | null;
  billing: ChatGptBilling | null;
  lastCheckedAt: string | null;
  lastError: string | null;
  hasRefresh: boolean;
  accessExpiresAt: string | null;
  createdAt: string;
  updatedAt: string;
  traffic?: ChatGptTraffic | null;
}

/** 上游目录里的一条（已按套餐与客户端版本筛过）。与 Rust `aetherhub_chatgpt::ManifestModel` 对齐。 */
export interface ChatGptManifestModel {
  slug: string;
  reasoningLevels: string[];
  preferWebsockets: boolean;
}

export interface ChatGptLoginHandle {
  sessionId: string;
  authorizeUrl: string;
  redirectUri: string;
  /** 本机 1455 在听：点完同意会自动完成。false = 要把回调地址贴回来。 */
  callbackListening: boolean;
}

export type ChatGptLoginState =
  | { state: "waiting"; sessionId: string; elapsedSecs: number }
  | { state: "succeeded"; sessionId: string; account: ChatGptAccount; created: boolean }
  | { state: "failed"; sessionId: string; message: string; hint: string | null }
  | { state: "cancelled"; sessionId: string };

/** 与 Rust `aetherhub_chatgpt::ImportOutcome` 对齐。凭证不回传。 */
export interface ChatGptImportOutcome {
  created: number;
  updated: number;
  failed: number;
  errors: string[];
}

export type DeviceStatus = "active" | "needs_login" | "dead";

/** Kiro 的套餐和额度快照。与 Rust `aetherhub_kiro::KiroUsage` 对齐。 */
export interface KiroUsage {
  subscriptionTitle: string | null;
  email: string | null;
  /** `userInfo.userId`：社交登录 / Builder ID 的账号身份。 */
  userId?: string | null;
  baseUsed: number;
  baseLimit: number;
  used: number;
  limit: number;
  percent: number;
  resetAt: string | null;
  trialUsed: number | null;
  trialLimit: number | null;
  trialExpiresAt: string | null;
  bonusUsed: number | null;
  bonusLimit: number | null;
  overageEnabled: boolean | null;
  checkedAt: string;
}

export interface KiroSwitchOutcome {
  success: boolean;
  accountId: string;
  label: string;
  kiroRunning: boolean;
  message: string;
}

export interface KiroActiveInfo {
  accountId: string | null;
  email: string | null;
  label: string | null;
  profileArn: string | null;
  authMethod: string | null;
  provider: string | null;
}

/** Qoder 的一档额度。`id` 是 plan / addon / org。 */
export interface QoderQuotaBucket {
  id: string;
  label: string;
  used: number | null;
  total: number | null;
  remaining: number | null;
  /** 已用百分比，0–100。算不出来是 null。 */
  percent: number | null;
  unit: string | null;
}

/** Qoder 的套餐和额度快照。与 Rust `aetherhub_qoder::QoderUsage` 对齐。 */
export interface QoderUsage {
  plan: string;
  userType: string | null;
  percent: number | null;
  exceeded: boolean;
  /** 团队 / 企业席位，没有个人计数。 */
  unlimited: boolean;
  resetAt: string | null;
  unit: string | null;
  buckets: QoderQuotaBucket[];
  checkedAt: string;
}

export interface KiroSwitchOutcome {
  success: boolean;
  accountId: string;
  label: string;
  kiroRunning: boolean;
  message: string;
}

export interface KiroActiveInfo {
  accountId: string | null;
  email: string | null;
  label: string | null;
  profileArn: string | null;
  authMethod: string | null;
  provider: string | null;
}

/** Grok 的额度快照。与 Rust `aetherhub_grok::GrokQuota` 对齐。 */
export interface GrokQuota {
  /** 当前周期已用百分比（0–100）。 */
  creditUsagePercent: number | null;
  /** weekly / monthly。 */
  periodType: string | null;
  periodStart: string | null;
  periodEnd: string | null;
  products: Array<{ product: string; usagePercent: number | null }>;
  subscriptionTier: string | null;
  prepaidBalanceCents: number | null;
  remainingRequests: number | null;
  remainingTokens: number | null;
  retryAfterMs: number | null;
  checkedAt: string;
  /** billing / headers。 */
  source: string;
}

/**
 * 订阅平台（Grok Build / Kiro）的一个账号。两边共用一个形状：Kiro 多 `authMethod`，
 * Grok 多账号类型 / 档位 / 额度 / 媒体资格——没有的字段就是 undefined。
 */
export interface DeviceAccount {
  id: string;
  accountRef: string;
  email: string | null;
  planType: string | null;
  status: DeviceStatus;
  enabled: boolean;
  note: string | null;
  /** Kiro：builder-id / social。 */
  authMethod?: string | null;
  /** Grok：oauth（订阅号）/ api_key。 */
  authKind?: "oauth" | "api_key";
  /** Grok：订阅档位（SuperGrok / Free …）。 */
  subscriptionTier?: string | null;
  lastCheckedAt: string | null;
  lastError: string | null;
  /**
   * OAuth 号：有 refresh token；API Key 号：有 key。都是「还能自己拿到凭证」。
   *
   * ZCode 没有这一位——它的凭证是永久 API key / 无 exp 的 JWT，压根没有续期这回事。
   * 判「还能不能出流量」用 `deviceCanServe()`，别直接读这个字段。
   */
  hasRefresh?: boolean;
  accessExpiresAt: string | null;
  /** 后端给的显示名，同时是网关接力队里的键。给了就用它，别在前端重新拼。 */
  label?: string;
  /** ZCode：coding-plan（永久 key）/ start-plan（JWT）。 */
  plan?: "coding-plan" | "start-plan";
  /** ZCode：zai / bigmodel。 */
  provider?: "zai" | "bigmodel";
  /** ZCode：官方客户端里的套餐族名，如 zai-individual-coding-plan。 */
  family?: string | null;
  /** ZCode：API key 的前 8 位，给人认哪张是哪张。 */
  keyHint?: string | null;
  /** ZCode：有编码套餐的 API key。 */
  hasApiKey?: boolean;
  /** ZCode：有体验套餐的 JWT。 */
  hasJwt?: boolean;
  /** Grok：额度快照。 */
  usage?: GrokQuota | null;
  /** Kiro：套餐和额度快照。没拉过是 null。 */
  kiroUsage?: KiroUsage | null;
  /** Grok：自动探测出的媒体资格；null = 还没探过。 */
  mediaProbe?: boolean | null;
  /** Grok：手动覆盖。 */
  mediaOverride?: boolean | null;
  /** Grok：生效的媒体资格（覆盖 > 探测）。null = 未知，让它去撞一次。 */
  mediaEligible?: boolean | null;
  /** Qoder：有 Personal Access Token。短票过期会用它再换，界面不需要看见票本身。 */
  hasToken?: boolean;
  /** Qoder：global（国际版）/ cn（国内版）。 */
  backend?: "global" | "cn";
  /** Qoder：上游给的显示名。 */
  displayName?: string | null;
  /** Qoder：上游 user id。 */
  userId?: string | null;
  /** Qoder：套餐和额度快照。没拉过是 null。 */
  qoderUsage?: QoderUsage | null;
  /** Google Antigravity：绑定的 GCP 项目 ID。 */
  projectId?: string | null;
  /** Google Antigravity / 通用：套餐档位（如 TIER_PRO、Free、Preview 等）。 */
  tier?: string | null;
  /** Google Antigravity：额度与健康快照。 */
  antigravityUsage?: AntigravityUsage | null;
  createdAt: string;
  updatedAt: string;
}

export interface ModelQuotaBucket {
  modelId: string;
  displayName: string;
  remainingFraction: number;
  percentRemaining: number;
  percentUsed: number;
  resetTime?: string | null;
}

export interface AntigravityQuotaWindow {
  window: string;
  remainingFraction: number;
  percentRemaining: number;
  resetTime?: string | null;
}

export interface AntigravityQuotaGroup {
  displayName: string;
  buckets: AntigravityQuotaWindow[];
}

/** Google Antigravity 额度与状态快照。 */
export interface AntigravityUsage {
  projectId?: string | null;
  tier?: string | null;
  tierName?: string | null;
  tierDescription?: string | null;
  percentUsed?: number | null;
  percentRemaining?: number | null;
  remainingRequests?: number | null;
  resetsAt?: string | null;
  modelBuckets?: ModelQuotaBucket[];
  /** 5 小时窗和周窗。有这组数据时不再用模型目录里的 remainingFraction 充数。 */
  quotaGroups?: AntigravityQuotaGroup[];
  lastStatus?: string | null;
  checkedAt?: string | null;
}

/** 本机反重力客户端当前激活账号信息 */
export interface AntigravityActiveInfo {
  accountId: string | null;
  email: string | null;
  clientName: string;
}

/** 切换反重力客户端账号的结果 */
export interface AntigravitySwitchOutcome {
  accountId: string;
  label: string;
  hotSwitched: boolean;
  message: string;
}

export interface DeviceLoginHandle {
  sessionId: string;
  authorizeUrl: string;
  userCode: string;
  expiresInSecs: number;
}

export interface SocialLoginStart {
  sessionId: string;
  authorizeUrl: string;
  provider: string;
}

export type DeviceLoginState =
  | { state: "waiting"; sessionId: string; userCode: string; elapsedSecs: number }
  | { state: "succeeded"; sessionId: string; account: DeviceAccount; created: boolean }
  | { state: "failed"; sessionId: string; message: string; hint: string | null }
  | { state: "cancelled"; sessionId: string };

// ── 一键接入（改客户端配置文件）──────────────────────────────────────────────
// 与 `aetherhub_connect` + `commands::connect` 对齐。

/** 配置文件现在指向哪里。 */
export type PointsTo = "local" | "other" | "none";

/** 会让客户端不照配置走的一个环境变量。 */
export interface EnvConflict {
  name: string;
  /** 像钥匙的只留开头几位。 */
  value: string;
  /** `环境变量` 或 `~/.zshrc:12`。 */
  source: string;
  effect: string;
}

export interface ClientState {
  tool: "claude" | "codex" | "opencode" | "grok" | "pi" | "dsh" | "gemini" | "qwencode" | "droid" | "aider" | "goose";
  /** 主配置文件（Claude 的 settings.json / Codex 的 config.toml / Pi 的 models.json / dsh 的 cordis.patch.yml）。 */
  path: string;
  exists: boolean;
  baseUrl: string | null;
  /** Claude Code 是 Sonnet 档的显示名（接网关时就是它此刻真实走的模型）。 */
  model: string | null;
  /** 有我们留下的接入清单 —— 也就是「可以撤销」。 */
  revertible: boolean;
  appliedAt: string | null;
  pointsTo: PointsTo;
  /** 指到的是这个客户端自己的口（按客户端路由）。老版本接入的是全局 `/v1`。 */
  scoped: boolean;
  /** 配置里的口令和网关现在的一致。没接到本机时为 null。 */
  keyOk: boolean | null;
  /** 配置里的端口和网关现在的一致。没接到本机时为 null。 */
  portOk: boolean | null;
  env: EnvConflict[];
}

export interface ConnectResult {
  files: AppliedFile[];
  /** 网关原来关着，这一步把它开了。 */
  gatewayStarted: boolean;
  /** 这一步把「随应用启动」打开了。 */
  autostartEnabled: boolean;
  /** 顺手补了 Claude Code 的首次引导标记。 */
  onboarded: boolean;
  baseUrl: string;
}

export interface ConnectTest {
  ok: boolean;
  text: string;
  requested: string;
  target: string | null;
  channel: string | null;
  account: string | null;
  durationMs: number;
  error: string | null;
}

export interface AppliedFile {
  path: string;
  /** 之前没有这个文件，是我们建的。 */
  created: boolean;
  /** 改之前拷的那份。 */
  backup: string | null;
}

export interface ConnectApplied {
  files: AppliedFile[];
}

export type ApiFormat =
  | "anthropic"
  | "openai_chat"
  | "openai_responses"
  | "workbuddy"
  | "codearts"
  | "doubao"
  | "copilot"
  | "loomy"
  | "quwork"
  | "raccoon"
  | "kimicode"
  | "trae"
  | "catpaw"
  | "amazon_quick"
  | "qwen_code"
  | "iflow"
  | "bailian_coding"
  | "opencode_zen";
export type AuthField = "auth_token" | "api_key";

/** 一家 API Key 供应商——网关 `provider/` 通道里的一个「号」。与 Rust `key_providers::KeyProvider` 对齐。 */
export interface KeyProvider {
  id: string;
  name: string;
  website: string | null;
  baseUrl: string;
  apiFormat: ApiFormat;
  authField: AuthField;
  /** 这家能跑的上游模型 id，按用户排的顺序。 */
  models: string[];
  /** 停用的不进网关，配置和钥匙都留着。 */
  enabled: boolean;
  keyTail: string;
  createdAt: string;
  updatedAt: string;
}

export interface KeyProviderInput {
  id?: string | null;
  name: string;
  website?: string | null;
  baseUrl: string;
  apiFormat: ApiFormat;
  authField: AuthField;
  models: string[];
  enabled?: boolean | null;
  apiKey?: string | null;
}

export interface ProviderPing {
  text: string;
  model: string;
  durationMs: number;
}

/** 单个供应商 / 内置号池同步上游模型目录的结果。 */
export interface SyncProviderModelsOutcome {
  provider: KeyProvider;
  total: number;
  added: number;
  source: string;
}

/** 网关全量刷新活跃号池与供应商模型目录的结果。 */
export interface CatalogRefreshOutcome {
  refreshedPools: number;
  refreshedProviders: number;
  totalModels: number;
  errors: string[];
}

export interface ConnectReverted {
  restored: string[];
  removed: string[];
  /** 没有清单也没有备份，只剔掉了我们的键。 */
  stripped: string[];
}

// ── 权限预检 ────────────────────────────────────────────────────────────────
// 与 `commands::perms` 对齐。

export type PermStatus = "ok" | "denied" | "unknown" | "not_applicable";

export interface PermItem {
  id: string;
  title: string;
  usedBy: string;
  status: PermStatus;
  detail: string | null;
  canRequest: boolean;
  /** 系统设置里对应的那一页；只有 macOS 的两种系统弹窗类权限有。 */
  settingsUrl: string | null;
  required: boolean;
}

export interface PermReport {
  platform: "macos" | "windows" | "linux";
  preflightDone: boolean;
  items: PermItem[];
}

// ── 本地用量（网关请求账本）────────────────────────────────────────────────
// 与 `aetherhub_gateway::ledger` 逐字段对齐。只有数字与名字，没有对话内容。

export interface UsageDay {
  /** `2026-09-03`，按用户本地时区分桶。 */
  day: string;
  calls: number;
  errors: number;
  inputTokens: number;
  outputTokens: number;
}

/** 今天的某一个小时，`hour` 是本地时区的 0–23。 */
export interface UsageHour {
  hour: number;
  calls: number;
  errors: number;
  inputTokens: number;
  outputTokens: number;
}

export interface UsageTotals {
  calls: number;
  errors: number;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheWriteTokens?: number;
  baseCostMicros?: number;
  billedMicros?: number;
  /** 成功请求的首字中位数；一条成功的都没有时为 null。 */
  ttftP50Ms: number | null;
  durationP50Ms: number | null;
}

/** 按模型 / 按账号的一行。 */
export interface UsageNamed {
  name: string;
  calls: number;
  errors: number;
  tokens: number;
  cacheWriteTokens?: number;
  baseCostMicros?: number;
  billedMicros?: number;
}

export type ModelTokens = UsageNamed;

export interface UsageRecent {
  id: number;
  at: string;
  account: string;
  model: string;
  routed: string | null;
  ok: boolean;
  status: number;
  kind: string | null;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens?: number;
  cacheWriteTokens?: number;
  ttftMs: number | null;
  durationMs: number;
  channel: string;
  dialect?: string;
  subKeyId?: string | null;
  subKeyLabel?: string | null;
  client?: string | null;
  baseCostMicros?: number;
  billedMicros?: number;
}

export interface UsageSummary {
  /** 从旧到新，恰好 N 天；没请求的天也在，数字为零。 */
  days: UsageDay[];
  /** 今天的 24 个小时，0 点在前；还没到的小时也在，数字为零。 */
  hours: UsageHour[];
  today: UsageTotals;
  window: UsageTotals;
  byModel: UsageNamed[];
  byAccount: UsageNamed[];
  /** 按通道（cursor / chatgpt / grok / kiro）。 */
  byChannel: UsageNamed[];
  recent: UsageRecent[];
  /** 账本里最早一条的时刻；一条都没有是 null。 */
  since: string | null;
}

/** 一次 ZCode 导入的结果。与 Rust `service::ImportReport` 对齐。 */
export interface ZcodeImportReport {
  accounts: DeviceAccount[];
  created: number;
  updated: number;
  /** 跳过的条目（解不开、形状不对）。 */
  skipped: string[];
}

/** 本机官方 ZCode 客户端的状态。 */
export interface ZcodeClientProbe {
  present: boolean;
  path: string;
}

// ==========================================
// AetherHub Mesh (去中心化订阅共享网络)
// ==========================================

export type MeshRole = "disabled" | "provider" | "consumer" | "peer";

export interface PairingCodeInfo {
  code: string;
  created_at: number;
  expires_at: number;
  max_uses?: number;
  uses_remaining?: number;
  ttl_secs?: number;
}

export interface MeshPeer {
  node_id: string;
  device_name: string;
  status: "connected" | "connecting" | "offline" | string;
  latency_ms: number;
  is_self: boolean;
  shared_channels: string[];
  remote_models: string[];
  /** 配对时钉住的对端公钥（十六进制）。请求只会加密给这把钥匙，协调服务器换不掉它。本机自配时为空。 */
  pubkey: string;
  /** 对端公钥指纹，如 `A1B2-C3D4-E5F6-0718-293A`，给人核对。 */
  fingerprint: string;
  paired_at: number;
  last_seen_at: number;
}

/** 出借方授权过的使用方设备。 */
export interface AuthorizedPeerInfo {
  /** 使用方公钥（十六进制），撤销授权时用它定位。 */
  pubkey: string;
  fingerprint: string;
  device_name: string;
  /** 配对当时授权给它的通道。 */
  channels: string[];
  paired_at: number;
  last_seen_at: number;
}

export interface HostChannel {
  channel_id: string;
  label: string;
  tier: "tier1_local" | "tier2_byok" | "tier3_residential" | string;
  enabled: boolean;
  /** 这条通道同时最多服务几路外部请求，超出的直接被拒。 */
  max_concurrency: number;
  allowed_models: string[];
}

export interface MeshConfig {
  role: MeshRole;
  node_id: string;
  device_name?: string;
  broker_url: string;
  auth_token?: string | null;
  share_platforms: string[];
  max_concurrency: number;
  allowed_domains: string[];
  shared_account_ids?: string[];
  invite_code?: string | null;
  peers?: MeshPeer[];
  host_channels?: HostChannel[];
  /** 独立隧道端口；空 = 经协调服务器的 HTTPS 入口建立隧道（默认）。 */
  tunnel_port?: number | null;
}

export interface EgressMetrics {
  total_requests_served: number;
  active_connections: number;
  rejected_connections: number;
}

export interface MeshStatus {
  role: MeshRole;
  node_id: string;
  device_name: string;
  /** 出借隧道此刻是否真的连上了协调服务器并握手成功。 */
  connected: boolean;
  broker_url: string;
  pairing_code: string | null;
  pairing_code_expires_in: number | null;
  peers: MeshPeer[];
  host_channels: HostChannel[];
  metrics: EgressMetrics;
  /** 本机公钥指纹。 */
  fingerprint: string;
  /** 出借方已授权的使用方设备。 */
  authorized_peers: AuthorizedPeerInfo[];
  /** 出借隧道是不是走 TLS。 */
  tunnel_encrypted: boolean;
  /** 隧道最近一次连不上 / 被拒绝的原因，连上之后为 null。 */
  tunnel_error: string | null;
}

/* ── 统一 JSON 凭证包（导入 / 导出） ───────────────────────────────────────── */

export type BundleFormat = "nexus" | "sub2api" | "cliproxy" | "codex_auth";

export interface BundleExportOptions {
  format?: BundleFormat;
  platforms?: string[];
  ids?: string[];
}

export interface BundleExportResult {
  format: BundleFormat;
  total: number;
  byPlatform: Record<string, number>;
  hasSingleUseRefresh: boolean;
  json: string;
}

export interface PlatformImportStats {
  accepted: number;
  failed: number;
  errors?: string[];
}

export type AuditItemStatus = "ready" | "repaired" | "blocked" | "protected";

export interface AuditedEntryPreview {
  platform: string;
  label: string;
  status: AuditItemStatus;
  jwtExpiresInSecs?: number | null;
  hasRefresh: boolean;
  notes: string[];
}

export interface BundleInspectResult {
  totalRaw: number;
  readyCount: number;
  repairedCount: number;
  blockedCount: number;
  protectedCount: number;
  duplicatesMerged: number;
  byPlatform: Record<string, number>;
  repairs: string[];
  warnings: string[];
  items: AuditedEntryPreview[];
}

export interface BundleImportResult {
  accepted: number;
  failed: number;
  repaired?: number;
  blocked?: number;
  protected?: number;
  duplicatesMerged?: number;
  byPlatform: Record<string, PlatformImportStats>;
  ensuredChannels: string[];
  defaultChannel: string;
  errors?: string[];
  repairs?: string[];
  warnings?: string[];
}

/* ── 全渠道后台保活守护 ──────────────────────────────────────────────────── */

export type KeepalivePreset = "conservative" | "balanced" | "active" | "custom";

export interface QuietHoursConfig {
  enabled: boolean;
  startHour: number;
  endHour: number;
}

export interface ChannelCircuitView {
  state: "closed" | "open" | "half_open" | string;
  consecutiveFailures: number;
  threshold: number;
  cooldownSecs: number;
  openUntil?: string | null;
  lastError?: string | null;
}

export interface ChannelKeepalivePolicyView {
  platform: string;
  label: string;
  group: "subscriptions" | "pools" | string;
  strategy: "jwt_refresh" | "pat_exchange" | "session_heartbeat" | "health_probe" | string;
  enabled: boolean;
  preset: KeepalivePreset;
  refreshMarginSecs?: number | null;
  minMarginSecs?: number | null;
  maxMarginSecs?: number | null;
  heartbeatCadenceSecs?: number | null;
  minCadenceSecs?: number | null;
  maxCadenceSecs?: number | null;
  supportsLocalResync: boolean;
  autoResyncLocal: boolean;
  quietHoursMode: "global" | "off" | "custom" | string;
  quietStartHour?: number | null;
  quietEndHour?: number | null;
  failureThreshold: number;
  cooldownSecs: number;
  enabledAccounts: number;
  totalAccounts: number;
  recommendedHint: string;
  circuitBreaker: ChannelCircuitView;
  lastRunAt?: string | null;
  totalRefreshed: number;
  totalHeartbeats: number;
  totalResynced: number;
  totalErrors: number;
  dailyEnabled?: boolean;
  dailyActions?: DailyActionView[];
  todayDailyDone?: number;
  todayDailyTotal?: number;
  dailyCircuitOpen?: boolean;
}

export type DailyTaskKind = "check_in" | "activity" | "quota_sync" | string;

export interface DailyActionView {
  id: string;
  kind: DailyTaskKind;
  label: string;
  hint: string;
  enabled: boolean;
  todayDone: number;
  todayTotal: number;
  lastSummary?: string | null;
}

export interface DailyActionLedgerEntry {
  platform: string;
  accountId: string;
  accountLabel: string;
  actionId: string;
  actionLabel: string;
  lastDate: string;
  lastAt: string;
  status: "done" | "already_done" | "skipped" | "auth_expired" | "error" | string;
  summary: string;
  rewardDelta?: string | null;
  balanceText?: string | null;
}

export interface DailyTaskSweepReport {
  checked: number;
  done: number;
  alreadyDone: number;
  skipped: number;
  failed: number;
  entries: DailyActionLedgerEntry[];
}

export interface ChannelKeepalivePatch {
  platform: string;
  enabled?: boolean;
  preset?: KeepalivePreset;
  refreshMarginSecs?: number;
  heartbeatCadenceSecs?: number;
  autoResyncLocal?: boolean;
  quietHoursMode?: "global" | "off" | "custom";
  quietStartHour?: number;
  quietEndHour?: number;
  failureThreshold?: number;
  cooldownSecs?: number;
  resetToDefault?: boolean;
  dailyEnabled?: boolean;
  disabledDailyActions?: string[];
}

export interface KeepaliveEvent {
  at: string;
  platform: string;
  label: string;
  action: "refreshed" | "heartbeat" | "resynced" | "error" | "circuit" | string;
  detail: string;
}

export interface KeepaliveStatus {
  enabled: boolean;
  autoResyncLocal: boolean;
  intervalSecs: number;
  preset: KeepalivePreset;
  quietHours: QuietHoursConfig;
  daemonStarted: boolean;
  sweeping: boolean;
  lastSweepAt?: string | null;
  totalRefreshed: number;
  totalHeartbeats: number;
  totalResynced: number;
  totalErrors: number;
  openCircuitCount: number;
  channels: ChannelKeepalivePolicyView[];
  recentEvents: KeepaliveEvent[];
  dailyTasksEnabled?: boolean;
  dailyStartHour?: number;
  dailyEndHour?: number;
  todayCheckinsDone?: number;
  todayCheckinsTotal?: number;
  dailyLedger?: DailyActionLedgerEntry[];
}

export interface KeepaliveSweepReport {
  checked: number;
  refreshed: number;
  heartbeats: number;
  resynced: number;
  errors: number;
  skipped: number;
}

/* ── 账号级代理节点池与分配 ────────────────────────────────────────────────── */

export type ProxyNodeSource = "manual" | "clash_verge";
export type NodeQualityGrade = "S" | "A" | "B" | "C" | "F";
export type IpPurityClass = "residential" | "isp" | "datacenter" | "risk_flagged" | "unknown";
export type BindingAllocationMode = "manual" | "exclusive" | "shared_overflow";
export type AccountValueTier = "high_value" | "standard" | "low_quota_overflow" | "inactive";

export interface ServiceReachability {
  openai?: boolean | null;
  claude?: boolean | null;
  google?: boolean | null;
  cursor?: boolean | null;
  cn?: boolean | null;
}

export interface ProxyNodeQuality {
  grade: NodeQualityGrade;
  score: number;
  latencyMs?: number | null;
  exitIp?: string | null;
  country?: string | null;
  colo?: string | null;
  asn?: string | null;
  org?: string | null;
  purity: IpPurityClass;
  services: ServiceReachability;
  geoRisk: string;
  checkedAt: string;
  summary: string;
}

export interface ProxyNode {
  id: string;
  name: string;
  url: string;
  region?: string | null;
  enabled: boolean;
  note?: string | null;
  createdAt: string;
  source?: ProxyNodeSource | null;
  clashProxyName?: string | null;
  clashListenerPort?: number | null;
  quality?: ProxyNodeQuality | null;
}

export interface ProxyNodeInput {
  id?: string | null;
  name: string;
  url: string;
  region?: string | null;
  enabled?: boolean;
  note?: string | null;
  source?: ProxyNodeSource | null;
  clashProxyName?: string | null;
  clashListenerPort?: number | null;
  quality?: ProxyNodeQuality | null;
}

export interface AccountProxyBinding {
  platform: string;
  accountId: string;
  nodeId: string;
  allocationMode?: BindingAllocationMode;
  priorityScore?: number | null;
}

export type AutoAssignMode = "unbound_only" | "rebalance_all" | "smart_exclusive";

export interface SmartAssignOptions {
  platform?: string;
  mode?: AutoAssignMode;
  preserveManual?: boolean;
  maxAccountsPerOverflowNode?: number;
  allowLowQuotaOverflow?: boolean;
  skipGradeFNodes?: boolean;
}

export interface AutoAssignOutcome {
  platform: string;
  assigned: number;
  totalAccounts: number;
  enabledNodes: number;
  bindings: AccountProxyBinding[];
  exclusiveAssigned?: number;
  sharedOverflowAssigned?: number;
  unassignedDueToCap?: number;
  warnings?: string[];
}

export interface ClashListenerInfo {
  name: string;
  listenerType: string;
  listen: string;
  port: number;
  proxy: string;
  region?: string | null;
  proxyUrl: string;
}

export interface ClashProxyInfo {
  name: string;
  proxyType: string;
  region?: string | null;
  delayMs?: number | null;
  listenerPort?: number | null;
}

export interface ClashVergeDetection {
  found: boolean;
  configDir?: string | null;
  activeProfileName?: string | null;
  activeProfileMergePath?: string | null;
  mixedPort?: number | null;
  controllerUrl?: string | null;
  controllerReachable: boolean;
  existingListeners: ClashListenerInfo[];
  proxies: ClashProxyInfo[];
  notes: string[];
}

export interface ClashImportOptions {
  customDir?: string | null;
  selectedNames?: string[] | null;
  onlyWithListeners?: boolean;
}

export interface ClashImportOutcome {
  created: number;
  updated: number;
  skipped: number;
  totalImported: number;
  nodes: ProxyNode[];
  warnings: string[];
}

export interface ClashApplyListenersOptions {
  customDir?: string | null;
  basePort?: number;
  strategy?: "merge" | "script" | string;
  listenerType?: "socks" | "mixed" | "http" | string;
  proxyNames?: string[] | null;
  dryRun?: boolean;
}

export interface ClashApplyListenersOutcome {
  applied: boolean;
  strategy: string;
  targetPath?: string | null;
  backupPath?: string | null;
  listenersCount: number;
  listeners: ClashListenerInfo[];
  reloaded: boolean;
  yamlPreview: string;
  message: string;
}

export interface ClashRollbackOutcome {
  restored: boolean;
  targetPath?: string | null;
  backupPath?: string | null;
  reloaded: boolean;
  message: string;
}

export interface NodeEvaluationResult {
  nodeId: string;
  nodeName: string;
  quality: ProxyNodeQuality;
}

export interface AccountPriorityProfile {
  platform: string;
  accountId: string;
  label: string;
  active: boolean;
  enrolled: boolean;
  cooled: boolean;
  tierLabel?: string | null;
  remainingQuotaPct?: number | null;
  valueTier: AccountValueTier;
  score: number;
  requiresOverseasClean: boolean;
  strictPurityWeight: number;
  reason: string;
}

/** 一键批量生成并锁定独立固定机器码的结果（与 Rust `AutoPinOutcome` 对齐）。 */
export interface AutoPinOutcome {
  pinned: number;
  alreadyPinned: number;
  total: number;
}

/** 单个账号导入/添加后立即应用代理绑定与独立机器码锁定的结果（与 Rust `AccountIsolationOutcome` 对齐）。 */
export interface AccountIsolationOutcome {
  boundProxyNodeId?: string | null;
  pinnedMachineId?: string | null;
}

export interface RoutingPolicy {
  unifiedBareRouting: boolean;
  crossChannelFailover: boolean;
  sessionAffinity: boolean;
  strictProxyIsolation?: boolean;
  channelOrder: string[];
  modelPriorities: Record<string, string[]>;
  accountMachinePins: Record<string, string>;
  modelAliases?: Record<string, string>;
}

export interface ExitIpProbe {
  ok: boolean;
  proxyUrl?: string | null;
  ip?: string | null;
  country?: string | null;
  colo?: string | null;
  latencyMs: number;
  riskLevel: string;
  riskHint: string;
}

export interface ModelChannelOption {
  channelId: string;
  label: string;
  platform: string;
  vendor: string;
  ready: boolean;
}

export interface ModelRoutingRow {
  model: string;
  channels: ModelChannelOption[];
  hasOverride: boolean;
  multiSource: boolean;
}

export interface PoolBatchImportResult {
  imported: number;
  skipped: number;
  errors: string[];
}

/** 本机豆包桌面客户端探测结果（与 Rust `DoubaoLocalProbe` 对齐）。 */
export interface DoubaoLocalProbe {
  present: boolean;
  appVersion?: string | null;
  cookiesPath?: string | null;
  cookieCount: number;
  message: string;
}

/** 内置豆包扫码登录发起结果（与 Rust `DoubaoQrStart` 对齐）。 */
export interface DoubaoQrStart {
  sessionId: string;
  qrImageDataUrl: string;
  qrUrl: string;
  expireTime: number;
}

/** 内置豆包扫码登录轮询结果（与 Rust `DoubaoQrPoll` 对齐）。 */
export interface DoubaoQrPoll {
  status: "new" | "scanned" | "confirmed" | "expired" | "error" | string;
  message: string;
  provider?: KeyProvider | null;
}

/** 豆包手机号发送短信验证码结果（与 Rust `DoubaoSmsSendResult` 对齐）。 */
export interface DoubaoSmsSendResult {
  sessionId: string;
  message: string;
  captchaRequired: boolean;
}

/** 豆包手机验证码登录结果（与 Rust `DoubaoSmsLoginResult` 对齐）。 */
export interface DoubaoSmsLoginResult {
  provider: KeyProvider;
  message: string;
}

/** 全平台统一聚合号池中的单个账号条目。 */
export interface UnifiedPoolAccount {
  id: string;
  label: string;
  enabled: boolean;
  usable: boolean;
  enrolled: boolean;
  tier?: string | null;
  quotaPct?: number | null;
  boundProxyNodeId?: string | null;
  pinnedMachineId?: string | null;
  grokbotEligible?: boolean;
  cooled?: boolean;
  coolingSecs?: number | null;
}

/** 全平台统一聚合号池中的单个平台分组。 */
export interface UnifiedPlatformPool {
  platform: string;
  label: string;
  channelId: string;
  ready: boolean;
  enrolledCount: number;
  totalCount: number;
  accounts: UnifiedPoolAccount[];
}

/** 本机客户端凭证雷达扫描单条结果。 */
export interface LocalClientRadarItem {
  platform: string;
  name: string;
  detected: boolean;
  canOneClick: boolean;
  importedCount: number;
  summary: string;
  path?: string | null;
}

/** 一键导入本机客户端凭证的结果。 */
export interface LocalClientImportOutcome {
  platform: string;
  imported: number;
  names: string[];
  message: string;
}

/* ── 内置隔离 WebView 登录与 Kimi Code / Qwen Code 原生设备授权 ──────────────── */

export type WebviewLoginPlatform =
  | "cursor"
  | "chatgpt"
  | "kiro"
  | "zcode"
  | "qoder"
  | "claude"
  | "antigravity"
  | "amazon-quick"
  | "trae"
  | "loomy"
  | "quwork"
  | "raccoon"
  | "codearts"
  | "kimicode"
  | "catpaw"
  | "workbuddy"
  | "doubao"
  | "qwen-code"
  | "iflow"
  | "bailian-coding"
  | "opencode-zen";

export interface WebviewLoginStartRequest {
  platform: WebviewLoginPlatform | (string & {});
  accountName?: string | null;
  realm?: string | null;
  clientSurface?: string | null;
  proxyNodeId?: string | null;
  autoPinMachineId?: boolean;
  authorizeUrl?: string | null;
  oauthSessionId?: string | null;
}

export interface PoolLoginSaved {
  providerId: string;
  name: string;
}

export interface LoomySmsSendResult {
  msgid: string;
  proxyNodeId?: string | null;
}

export interface LoomySmsVerifyResult {
  providerId: string;
  name: string;
}

export interface LoomyWechatBindSendResult {
  msgid: string;
  proxyNodeId?: string | null;
}

export interface LoomyWechatBindVerifyResult {
  providerId: string;
  name: string;
}

export interface LoomyWechatQrStart {
  uuid: string;
  qrUrl: string;
  proxyNodeId?: string | null;
}

export interface LoomyWechatQrPoll {
  status:
    | "waiting"
    | "scanned"
    | "confirmed"
    | "completed"
    | "need_phone"
    | "cancelled"
    | "expired"
    | "error"
    | string;
  message: string;
  errcode?: number | null;
  rcode?: string | null;
  nickname?: string | null;
  providerId?: string | null;
  name?: string | null;
  saved?: PoolLoginSaved | null;
}

export interface RaccoonQrStart {
  code: string;
  qrUrl: string;
  proxyNodeId?: string | null;
}

export interface RaccoonQrPoll {
  status:
    | "pending"
    | "logging"
    | "success"
    | "waiting"
    | "scanned"
    | "confirmed"
    | "completed"
    | "canceled"
    | "cancelled"
    | "expired"
    | "error"
    | string;
  message: string;
  expiredAt?: string | null;
  providerId?: string | null;
  name?: string | null;
  saved?: PoolLoginSaved | null;
}

export interface WebviewLoginStatusView {
  sessionId: string;
  platform: string;
  mode:
    | "cookie_capture"
    | "oauth_redirect"
    | "assisted_console"
    | "workbuddy_oauth_poll"
    | "loopback_oauth"
    | string;
  status: "open" | "capturing" | "completed" | "cancelled" | "failed" | string;
  message: string;
  accountId?: string | null;
  accountName?: string | null;
  callbackUrl?: string | null;
  oauthSessionId?: string | null;
  proxyNodeId?: string | null;
  windowLabel: string;
}

export interface KimiCodeDeviceStart {
  sessionId: string;
  userCode: string;
  verificationUri: string;
  verificationUriComplete: string;
  expiresIn: number;
  interval: number;
}

export interface KimiCodeDevicePoll {
  status: "pending" | "completed" | "expired" | "error" | string;
  message: string;
  interval?: number | null;
  providerId?: string | null;
  name?: string | null;
  provider?: KeyProvider | null;
}

export interface QwenCodeDeviceStart {
  sessionId: string;
  userCode: string;
  verificationUri: string;
  verificationUriComplete: string;
  expiresIn: number;
  interval: number;
}

export interface QwenCodeDevicePoll {
  status: "pending" | "completed" | "expired" | "error" | string;
  message: string;
  interval?: number | null;
  providerId?: string | null;
  name?: string | null;
  provider?: KeyProvider | null;
}

export interface ZcodeQuotaBucket {
  showName?: string | null;
  unitType?: string | null;
  meter?: string | null;
  totalUnits?: number | null;
  usedUnits?: number | null;
  remainingUnits?: number | null;
  availableUnits?: number | null;
  expiresAt?: number | null;
}

export interface ZcodeQuotaSummary {
  accountId: string;
  enterprise: boolean;
  planName?: string | null;
  remaining: number;
  total: number;
  expiresAt?: number | null;
  buckets: ZcodeQuotaBucket[];
  summaryText: string;
  checkedAt: string;
}

/** 本机 Grok Bot 桌面客户端状态。 */
export interface GrokBotAppStatus {
  installed: boolean;
  running: boolean;
  appVersion: string | null;
  signedIn: boolean | null;
}

export interface GrokBotStatus {
  app: GrokBotAppStatus;
  activeEmail: string | null;
  activeSlot: string | null;
  directStale: boolean;
}

export interface GrokBotIdentity {
  email: string | null;
  name: string | null;
  subject: string | null;
  hasRefresh: boolean;
}

export interface GrokBotClientSwitched {
  email: string;
  slot: string;
}



