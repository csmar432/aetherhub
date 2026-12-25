/**
 * 到 Rust 的唯一通道。
 *
 * 组件不直接 `invoke` —— 全走这里。这样命令名只写一遍（拼错会在这一个文件里被发现），
 * 参数和返回值都有类型，错误也统一成 `AppError` 形状。
 */
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { startOfLocalDay } from "../ui/usage";
import type {
  Account,
  AccountBilling,
  AccountHealthProbe,
  AccountIsolationOutcome,
  AccountPriorityProfile,
  AccountUsage,
  IsolatedProfileLaunch,
  ActiveSession,
  ActivityEntry,
  AntigravityActiveInfo,
  AntigravitySwitchOutcome,
  AppError,
  AppStatus,
  LatestReleaseInfo,
  AuthBackup,
  AccountProxyBinding,
  AutoAssignMode,
  AutoAssignOutcome,
  AutoPinOutcome,
  BundleExportOptions,
  BundleExportResult,
  BundleImportResult,
  BundleInspectResult,
  ChannelKeepalivePatch,
  ClashApplyListenersOptions,
  ClashApplyListenersOutcome,
  ClashImportOptions,
  ClashImportOutcome,
  ClashRollbackOutcome,
  ClashVergeDetection,
  DailyActionLedgerEntry,
  DailyTaskSweepReport,
  GrokBotClientSwitched,
  GrokBotIdentity,
  GrokBotStatus,
  KeepalivePreset,
  KeepaliveStatus,
  KeepaliveSweepReport,
  KimiCodeDevicePoll,
  KimiCodeDeviceStart,
  QwenCodeDevicePoll,
  QwenCodeDeviceStart,
  LoomySmsSendResult,
  LoomySmsVerifyResult,
  LoomyWechatBindSendResult,
  LoomyWechatBindVerifyResult,
  LoomyWechatQrPoll,
  LoomyWechatQrStart,
  NodeEvaluationResult,
  QuietHoursConfig,
  ProxyNode,
  ProxyNodeInput,
  RaccoonQrPoll,
  RaccoonQrStart,
  SmartAssignOptions,
  WebviewLoginStartRequest,
  WebviewLoginStatusView,
  ChatGptAccount,
  ChatGptBilling,
  ChatGptImportOutcome,
  ChatGptLoginHandle,
  ChatGptLoginState,
  ChatGptManifestModel,
  ChatGptUsage,
  CodexDeviceIds,
  CodexSwitchOptions,
  CodexSwitchOutcome,
  CodexSwitchStatus,
  ChannelInput,
  ChannelPatch,
  GatewayChannelId,
  PlatformAccountView,
  ClientRoute,
  ClientState,
  ConnectResult,
  ConnectTest,
  KeyProvider,
  KeyProviderInput,
  ProviderPing,
  SyncProviderModelsOutcome,
  CatalogRefreshOutcome,
  RequestLogEntry,
  ConnectReverted,
  DeviceAccount,
  DeviceLoginHandle,
  SocialLoginStart,
  DeviceLoginState,
  DoubaoLocalProbe,
  DoubaoQrPoll,
  DoubaoQrStart,
  DoubaoSmsLoginResult,
  DoubaoSmsSendResult,
  ExitIpProbe,
  KiroActiveInfo,
  KiroSwitchOutcome,
  ExportOutcome,
  GatewaySettings,
  GatewayStatus,
  ProxyTestOutcome,
  ImportOutcome,
  ImportPreview,
  KickOutcome,
  LocalBackup,
  LocalClientImportOutcome,
  LocalClientRadarItem,
  MediaJob,
  MintedApiKey,
  ModelRoutingRow,
  OauthStarted,
  OauthState,
  Overview,
  PermReport,
  PoolBatchImportResult,
  ProvisionPlan,
  ProvisionReport,
  RoutingPolicy,
  RestoreOutcome,
  CrsrBackup,
  CrsrCredentialInfo,
  CrsrOutcome,
  CrsrProgress,
  CrsrStatus,
  DirectTakeoverStatus,
  SecretKind,
  SwitchOutcome,
  SwitchProfile,
  SwitchProgress,
  UnifiedPlatformPool,
  UsageEventsReport,
  UsageRecent,
  UsageSummary,
  ZcodeClientProbe,
  ZcodeImportReport,
  ZcodeQuotaSummary,
  MeshConfig,
  MeshStatus,
  PairingCodeInfo,
  MeshPeer,
  HostChannel,
  SubKeyCreated,
  SubKeyInput,
  SubKeyPatch,
  SubKeyStatement,
  SubKeyView,
} from "./types";

/** Rust 侧返回的错误都是 `AppError`；这里把它认出来，别让界面显示 `[object Object]`。 */
export function isAppError(value: unknown): value is AppError {
  return (
    typeof value === "object" &&
    value !== null &&
    typeof (value as AppError).code === "string" &&
    typeof (value as AppError).message === "string"
  );
}

/** 任意抛出物 → 能显示给人看的一句话（含下一步）。 */
export function errorText(err: unknown): string {
  if (isAppError(err)) return err.hint ? `${err.message}（${err.hint}）` : err.message;
  if (err instanceof Error) return err.message;
  return String(err);
}

async function call<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  return invoke<T>(cmd, args);
}

// ── app ─────────────────────────────────────────────────────────────────────

export const app = {
  status: () => call<AppStatus>("app_status"),
  activity: (limit?: number) => call<ActivityEntry[]>("app_activity", { limit }),
  pickDir: () => call<string | null>("app_pick_dir"),
  checkLatestRelease: () => call<LatestReleaseInfo | null>("app_check_latest_release"),
  updateSettings: (patch: {
    switchMachineIds?: boolean;
    backupKeep?: number;
    cursorUserDir?: string;
    cursorAppDir?: string;
  }) => call<AppStatus>("app_update_settings", patch),
};

// ── 切号 ────────────────────────────────────────────────────────────────────

export const switcher = {
  overview: () => call<Overview>("switcher_overview"),
  list: () => call<SwitchProfile[]>("switcher_list"),
  captureCurrent: (note?: string) => call<SwitchProfile>("switcher_capture_current", { note }),
  setNote: (id: string, note: string | null) => call<void>("switcher_set_note", { id, note }),
  remove: (id: string) => call<void>("switcher_remove", { id }),
  switchTo: (id: string, relaunch = true) =>
    call<SwitchOutcome>("switcher_switch_to", { id, relaunch }),
  backups: () => call<AuthBackup[]>("switcher_backups"),
  backupNow: () => call<AuthBackup | null>("switcher_backup_now"),
  removeBackup: (id: string) => call<void>("switcher_remove_backup", { id }),
  restoreBackup: (id: string, relaunch = true) =>
    call<SwitchOutcome>("switcher_restore_backup", { id, relaunch }),
  restoreMachine: (relaunch = true) => call<string>("switcher_restore_machine", { relaunch }),
};

// ── 我的账号 ─────────────────────────────────────────────────────────────────

export const accounts = {
  /** 连归档的一起给；页面自己按 `archivedAt` 分开。 */
  list: () => call<Account[]>("accounts_list"),
  /** 归档 / 取消归档一批号。只是收起来，凭证不动。 */
  setArchived: (ids: string[], archived: boolean) => call<Account[]>("accounts_set_archived", { ids, archived }),
  add: (input: {
    email: string;
    refreshToken?: string;
    /** session / access token：`user_xxx::<jwt>` 或裸 JWT。没 refresh 时靠它撑到过期。 */
    accessToken?: string;
    /** 长期 `crsr_…` User API Key。 */
    apiKey?: string;
    cursorPassword?: string;
    emailPassword?: string;
    recoveryEmail?: string;
    note?: string;
    tag?: string;
    proxyNodeId?: string | null;
    autoPinMachineId?: boolean;
  }) =>
    call<Account>("accounts_add", {
      ...input,
      proxyNodeId: input.proxyNodeId?.trim() || null,
      autoPinMachineId: input.autoPinMachineId ?? null,
    }),
  /** 解析一份粘进来的清单，只预览不写库。 */
  parseDump: (text: string, proxyNodeId?: string | null) =>
    call<ImportPreview>("accounts_parse_dump", {
      text,
      proxyNodeId: proxyNodeId?.trim() || null,
    }),
  importDump: (
    text: string,
    tag?: string,
    opts?: { proxyNodeId?: string | null; autoPinMachineId?: boolean },
  ) =>
    call<ImportOutcome>("accounts_import_dump", {
      text,
      tag,
      proxyNodeId: opts?.proxyNodeId?.trim() || null,
      autoPinMachineId: opts?.autoPinMachineId ?? null,
    }),
  /**
   * 多选账号按格式复制。`info` 按账号 id 附一行说明（界面排好的用量 / 按需 / 积分 / 重置），
   * 文本格式另起一行跟在凭证后面，JSON 落进 `info` 字段。
   */
  copySelected: (
    ids: string[],
    format: "email" | "email_password" | "email_refresh" | "email_session" | "json",
    info?: Record<string, string>,
  ) => call<string>("accounts_copy_selected", { ids, format, info }),
  /**
   * 把全部账号连凭证导出成清单文件（`~/.roviix/exports`），与 `importDump` 是同一种文件。
   * 只回路径和条数；文件里是明文凭证，Rust 侧会记一条 warn 级活动日志。
   */
  exportDump: () => call<ExportOutcome>("accounts_export_dump"),
  patch: (
    id: string,
    patch: { note?: string; tags?: string[]; codeChannel?: string; status?: string },
  ) => call<Account>("accounts_patch", { id, patch }),
  remove: (id: string) => call<void>("accounts_remove", { id }),
  // 本地零点由这边递过去：「今天」从几点算只有 WebView 知道得可靠，Rust 在多线程进程里
  // 拿不到本地时区。Rust 拿它多问两次（今天 / 近 7 天）。
  refreshUsage: (id: string) =>
    call<AccountUsage>("accounts_refresh_usage", { id, dayStartMs: startOfLocalDay() }),
  /** 读这个号的 Stripe 订阅账单（标价 / 折扣 / 发票）。门户密钥不回给前端。 */
  refreshBilling: (id: string) => call<AccountBilling>("accounts_refresh_billing", { id }),
  /** 拉取这个号的单次调用明细记录（官方 GetFilteredUsageEvents）。 */
  listUsageEvents: (
    id: string,
    opts?: { page?: number; pageSize?: number; startMs?: number; endMs?: number },
  ) =>
    call<UsageEventsReport>("accounts_list_usage_events", {
      id,
      page: opts?.page,
      pageSize: opts?.pageSize,
      startMs: opts?.startMs,
      endMs: opts?.endMs,
    }),
  /** 改按需计费。`limitCents` 不传且开启 = 不封顶。成功后返回刚刷过的用量。 */
  setOnDemand: (id: string, enabled: boolean, limitCents?: number | null) =>
    call<AccountUsage>("accounts_set_on_demand", {
      id,
      enabled,
      limitCents: limitCents ?? null,
      dayStartMs: startOfLocalDay(),
    }),
  refreshAll: (ids?: string[]) =>
    call<number>("accounts_refresh_all", { ids, dayStartMs: startOfLocalDay() }),
  /**
   * 给一个号跑一遍自动配置：铸 crsr_ Key → 换桌面 session → 开按需（不封顶）→ 开数据保留 → 刷用量。
   *
   * 不抛「配置失败」：每一步的结论都在报告里。这几步的失败多半是正当的（Apple 内购的号
   * 开不了按需、团队号只有管理员能改），要能看出是哪一步、还剩什么能用。
   */
  provision: (id: string, plan?: ProvisionPlan) =>
    call<ProvisionReport>("accounts_provision", { id, plan, dayStartMs: startOfLocalDay() }),
  /** 批量自动配置。逐个推 `accounts://provisioned`，进度靠 `onAccountProvisioned` 收。 */
  provisionAll: (ids?: string[], plan?: ProvisionPlan) =>
    call<ProvisionReport[]>("accounts_provision_all", {
      ids,
      plan,
      dayStartMs: startOfLocalDay(),
    }),
  /** 把只有网站 web token 的号转成长期号（官方 loginDeepControl）：转完就有 refresh。 */
  convertWebToSession: (id: string) => call<Account>("accounts_convert_web_to_session", { id }),
  startOauth: (email: string, opts?: { proxyNodeId?: string | null; openBrowser?: boolean }) =>
    call<OauthStarted>("accounts_start_oauth", {
      email,
      proxyNodeId: opts?.proxyNodeId?.trim() || null,
      openBrowser: opts?.openBrowser ?? null,
    }),
  cancelOauth: (uuid: string) => call<void>("accounts_cancel_oauth", { uuid }),
  listSessions: (id: string) => call<ActiveSession[]>("accounts_list_sessions", { id }),
  kickSessions: (id: string) => call<KickOutcome>("accounts_kick_sessions", { id }),
  /** 秘密唯一的 IPC 出口。会记活动日志。 */
  revealSecret: (id: string, kind: SecretKind) =>
    call<string>("accounts_reveal_secret", { id, kind }),
  /** 会话 token（`user_xxx::<jwt>`）。派生自 refresh_token，手上那把过期就当场换一把。 */
  revealSession: (id: string) => call<string>("accounts_reveal_session", { id }),
  /**
   * 用这个号手上那把 access 铸一把长期 `crsr_` API Key 并落库。
   *
   * 给只有 session token 的号保命用：那批号没有 refresh、接不了验证码，access 一过期就
   * 彻底拿不回来。铸 key 只认 access，不要密码、不要验证码。铸完额度仍能用（网关 / CRSR
   * 通道），但**换不回切号能力**——`crsr_` 兑出来的 JWT 登不进 Cursor。
   */
  mintApiKey: (id: string) => call<MintedApiKey>("accounts_mint_api_key", { id }),
  /** 改一条凭证（线下改过密码就从这里更新）。传空字符串 = 清除这一条。 */
  setSecret: (id: string, kind: SecretKind, value: string) =>
    call<Account>("accounts_set_secret", { id, kind, value }),
  /**
   * 把这个号的登录态拷进切号本 —— `aetherhub-accounts` 与 `aetherhub-switcher` 之间唯一的数据通路。
   * 只由切号池的显式「添加账号」动作调用。
   */
  addToSwitchBook: (id: string) => call<SwitchProfile>("accounts_add_to_switch_book", { id }),
  /** 用系统无痕 / 隐私浏览器窗口打开指定链接（防旧 Cookie 串号）。 */
  openUrlIncognito: (url: string) => call<boolean>("accounts_open_url_incognito", { url }),
  /** 独立配置多开：不关闭当前主窗口，以专属 --user-data-dir + 固定机器码拉起新窗口。 */
  launchIsolated: (id: string) => call<IsolatedProfileLaunch>("accounts_launch_isolated", { id }),
  /** 切换前快速探活：刷新实时用量与订阅状态，提前发现 401/失效、欠费或额度打满。 */
  probeHealth: (id: string) => call<AccountHealthProbe>("accounts_probe_health", { id }),
};

// ── 本地备份（~/.aetherhub/backups）─────────────────────────────────────────

export const backup = {
  list: () => call<LocalBackup[]>("backup_list"),
  /** 现在快照一份整库（账号、凭证、切号本、设置…）。 */
  create: () => call<LocalBackup>("backup_create"),
  /**
   * 用某份备份覆盖当前库。Rust 侧会先把当前状态另存为 `pre-restore`。
   * 还原后要 `relaunch()`：有些模块在启动时读过库就攥在内存里。
   */
  restore: (fileName: string) => call<RestoreOutcome>("backup_restore", { fileName }),
  remove: (fileName: string) => call<void>("backup_remove", { fileName }),
  /** 在 Finder / 资源管理器里显示一个文件；不传就打开备份目录。只认 `~/.aetherhub` 下的路径。 */
  reveal: (path?: string) => call<void>("backup_reveal", { path }),
  /** 弹出系统保存对话框选择加密保险箱（`.aetherhub-vault`）导出路径。 */
  pickVaultSave: () => call<string | null>("backup_pick_vault_save"),
  /** 弹出系统打开对话框选择加密保险箱（`.aetherhub-vault`）文件。 */
  pickVaultOpen: () => call<string | null>("backup_pick_vault_open"),
  /** 导出 AES-256-GCM 加密保险箱；`destPath` 为空时直接写入备份目录。 */
  exportVault: (password: string, destPath?: string | null) =>
    call<LocalBackup>("backup_export_vault", { password, destPath: destPath ?? null }),
  /** 从加密保险箱文件或备份目录文件名还原整库（还原前自动留存 `pre-restore` 安全备份）。 */
  importVault: (sourcePath: string, password: string) =>
    call<RestoreOutcome>("backup_import_vault", { sourcePath, password }),
};

// ── CRSR 补丁（原生 Agent 面板走 crsr_）─────────────────────────────────────

export const crsr = {
  status: () => call<CrsrStatus>("crsr_status"),
  install: (relaunch = true) => call<CrsrOutcome>("crsr_install", { relaunch }),
  uninstall: (relaunch = true) => call<CrsrOutcome>("crsr_uninstall", { relaunch }),
  backups: () => call<CrsrBackup[]>("crsr_backups"),
  removeBackup: (id: string) => call<void>("crsr_remove_backup", { id }),
  restoreBackup: (id: string, relaunch = true) =>
    call<CrsrOutcome>("crsr_restore_backup", { id, relaunch }),
  /** 用这个号的 crsr_ 兑票写成凭证。不必重装补丁。 */
  mintForAccount: (id: string) => call<CrsrCredentialInfo>("crsr_mint_for_account", { id }),
  clearCredential: () => call<void>("crsr_clear_credential"),
  setGatewayUrl: (gatewayUrl: string | null) =>
    call<CrsrCredentialInfo | null>("crsr_set_gateway_url", { gatewayUrl }),
  /** 把自定义扩展模型写入 Cursor 的 state.vscdb，使其直接显示在 Cursor 模型选择器中 */
  syncCustomModel: (model: string) => call<boolean>("crsr_sync_custom_model", { model }),
  /** 获取当前已同步进 Cursor 库的自定义模型列表 */
  getCustomModels: () => call<string[]>("crsr_get_custom_models"),
  /** 零补丁 `--test-backend-url` 原生协议中继接管状态 / 一键启动 / 断开 */
  directStatus: () => call<DirectTakeoverStatus>("cursor_direct_status"),
  directLaunch: () => call<DirectTakeoverStatus>("cursor_direct_launch"),
  directLaunchRemote: (backendUrl: string, accessJwt: string) =>
    call<DirectTakeoverStatus>("cursor_direct_launch_remote", { backendUrl, accessJwt }),
  directDetach: (relaunch = true) => call<DirectTakeoverStatus>("cursor_direct_detach", { relaunch }),
};

// ── Grok Bot 客户端登录注入 ──────────────────────────────────────────────────

export const grokbot = {
  /** 只读状态：装没装、是否在运行、当前登录槽（不弹钥匙串授权）。 */
  status: () => call<GrokBotStatus>("grokbot_status"),
  /** 打开（或前置）本机 Grok Bot 客户端。 */
  launch: () => call<void>("grokbot_launch"),
  /** 识别本机 Grok Bot 当前登着哪个账号（解钥匙串 / DPAPI，首次可能弹系统授权）。 */
  identify: () => call<GrokBotIdentity>("grokbot_identify"),
  /** 把账号库里选中的 Cursor 账号直接注入写入本机 Grok Bot 客户端并重启登录。 */
  switchClient: (id: string) => call<GrokBotClientSwitched>("grokbot_switch_client", { id }),
  /** 把本机 Grok Bot 当前登着的账号收进 Cursor 账号库。 */
  importActiveAccount: () => call<Account>("grokbot_import_active_account"),
  /** 清空内存缓存的钥匙串解析态。 */
  forget: () => call<void>("grokbot_forget"),
};

// ── 本地网关 ─────────────────────────────────────────────────────────────────

export const gateway = {
  status: () => call<GatewayStatus>("gateway_status"),
  /**
   * 最近 `days` 天的本地用量。时区偏移在这里算好带过去：「今天」得按用户墙上的钟，
   * Rust 侧不知道 WebView 在哪个时区。
   */
  usage: (days: number) =>
    call<UsageSummary>("gateway_usage", { days, tzOffsetMin: -new Date().getTimezoneOffset() }),
  recentUsage: (limit: number) => call<UsageRecent[]>("gateway_recent_usage", { limit }),
  start: () => call<GatewayStatus>("gateway_start"),
  stop: () => call<GatewayStatus>("gateway_stop"),
  updateSettings: (patch: {
    port?: number;
    bindHost?: string;
    autostart?: boolean;
    forceModel?: string | null;
    defaultChannel?: string;
    proxyUrl?: string | null;
    publicUrl?: string | null;
  }) => call<GatewaySettings>("gateway_update_settings", { patch }),
  /** 测试可选出站代理是否可达。 */
  testProxy: (proxyUrl: string) => call<ProxyTestOutcome>("gateway_test_proxy", { proxyUrl }),
  /** 更新指定客户端（如 cursor）的路由。 */
  setRoute: (client: string, route: ClientRoute | null) =>
    call<GatewayStatus>("gateway_set_route", { client, route }),
  /** 读取多厂商统一模型路由与优先级策略。 */
  getRoutingPolicy: () => call<RoutingPolicy>("gateway_get_routing_policy"),
  /** 保存并热更新多厂商模型路由与优先级策略。 */
  setRoutingPolicy: (policy: RoutingPolicy) =>
    call<RoutingPolicy>("gateway_set_routing_policy", { policy }),
  /** 读取全部已联通通道的聚合模型矩阵（含同名多源模型标注与当前优先级）。 */
  modelRoutingMatrix: () => call<ModelRoutingRow[]>("gateway_model_routing_matrix"),
  /** 主动从上游刷新所有活跃号池与供应商的最新模型目录。 */
  refreshAllCatalogs: () => call<CatalogRefreshOutcome>("gateway_refresh_all_catalogs"),
  /** 一键启用 OpenCode Zen 公共免费池（无需个人 API Key）。 */
  opencodeZenEnableFree: () => call<KeyProvider>("provider_opencode_zen_enable_free"),
  /** 批量导入 WorkBuddy 号池。 */
  batchImportWorkbuddyPool: (lines: string, baseUrl?: string, models?: string[]) =>
    call<PoolBatchImportResult>("pool_workbuddy_batch_import", {
      lines,
      baseUrl: baseUrl ?? null,
      models: models ?? null,
    }),
  /** 批量导入豆包号池（手动多号凭证）。 */
  batchImportDoubaoPool: (lines: string, models?: string[]) =>
    call<PoolBatchImportResult>("pool_doubao_batch_import", {
      lines,
      models: models ?? null,
    }),
  /** 探测本机豆包桌面客户端安装与登录状态。 */
  probeLocalDoubao: () => call<DoubaoLocalProbe>("doubao_probe_local"),
  /** 发起内置豆包扫码登录（免打开本机豆包客户端，支持扫码添加多号）。 */
  startDoubaoQrLogin: (accountName?: string, proxyNodeId?: string) =>
    call<DoubaoQrStart>("doubao_qr_start", {
      accountName: accountName?.trim() || null,
      proxyNodeId: proxyNodeId?.trim() || null,
    }),
  /** 轮询内置豆包扫码登录状态；确认后自动写入豆包号池。 */
  pollDoubaoQrLogin: (sessionId: string) => call<DoubaoQrPoll>("doubao_qr_poll", { sessionId }),
  /** 取消内置豆包扫码登录会话，释放后台会话态。 */
  cancelDoubaoQrLogin: (sessionId: string) => call<boolean>("doubao_qr_cancel", { sessionId }),
  /** 向豆包发送手机号短信验证码（支持预选代理节点）。 */
  sendDoubaoSmsCode: (input: {
    phone: string;
    countryCode?: string | null;
    accountName?: string | null;
    proxyNodeId?: string | null;
  }) =>
    call<DoubaoSmsSendResult>("doubao_sms_send", {
      phone: input.phone,
      countryCode: input.countryCode ?? "+86",
      accountName: input.accountName ?? null,
      proxyNodeId: input.proxyNodeId ?? null,
    }),
  /** 使用短信验证码完成豆包登录并自动导入豆包号池。 */
  completeDoubaoSmsLogin: (input: {
    sessionId: string;
    code: string;
    autoPinMachineId?: boolean;
  }) =>
    call<DoubaoSmsLoginResult>("doubao_sms_login", {
      sessionId: input.sessionId,
      code: input.code,
      autoPinMachineId: input.autoPinMachineId ?? true,
    }),
  /** 批量导入高性价比划算渠道预设（DeepSeek / Google AI Studio / OpenRouter / 硅基流动 / NVIDIA NIM / Groq / 魔搭 / 智谱 / 百炼 / 火山方舟 / Kimi / MiniMax / 本地 Ollama）。 */
  batchImportPresetPool: (presetId: string, lines: string, models?: string[]) =>
    call<PoolBatchImportResult>("pool_preset_batch_import", {
      presetId,
      lines,
      models: models ?? null,
    }),
  /** 批量导入内置协议号池（Amazon Quick / Trae / Loomy / QuWork / 商汤小浣熊 / 华为 CodeArts / Kimi Code / 美团 CatPaw / WorkBuddy / 豆包）。 */
  poolBuiltinBatchImport: (
    platform: string,
    lines: string,
    baseUrl?: string,
    models?: string[],
    opts?: { proxyNodeId?: string | null; autoPinMachineId?: boolean; safeDisabled?: boolean },
  ) =>
    call<PoolBatchImportResult>("pool_builtin_batch_import", {
      platform,
      lines,
      baseUrl: baseUrl?.trim() || null,
      models: models?.length ? models : null,
      proxyNodeId: opts?.proxyNodeId?.trim() || null,
      autoPinMachineId: opts?.autoPinMachineId ?? true,
      safeDisabled: opts?.safeDisabled ?? false,
    }),
  /** 扫描本机已安装的桌面/CLI 客户端凭证雷达。 */
  localClientsScan: () => call<LocalClientRadarItem[]>("local_clients_scan"),
  /** 一键导入指定本机客户端凭证进入号池。 */
  localClientImport: (
    platform: string,
    opts?: { proxyNodeId?: string | null; autoPinMachineId?: boolean },
  ) =>
    call<LocalClientImportOutcome>("local_client_import", {
      platform,
      proxyNodeId: opts?.proxyNodeId?.trim() || null,
      autoPinMachineId: opts?.autoPinMachineId ?? true,
    }),
  /** 全平台统一聚合号池概览（含各平台账号参战状态、风控绑定与 Grok Bot 资格）。 */
  poolOverview: () => call<UnifiedPlatformPool[]>("gateway_pool_overview"),
  /** 批量设置某个平台参战聚合网关的账号集合（勾选即生效，免手动建通道）。 */
  poolSetMembers: (platform: string, accountIds: string[]) =>
    call<GatewayStatus>("gateway_pool_set_members", { platform, accountIds }),
  /** 切换单个账号是否参战聚合网关。 */
  poolToggleAccount: (platform: string, accountId: string, enrolled: boolean) =>
    call<GatewayStatus>("gateway_pool_toggle_account", { platform, accountId, enrolled }),
  /** 出口 IP 与防风控地区探测（支持直连或任意代理节点）。 */
  probeExitIp: (proxyUrl?: string | null) =>
    call<ExitIpProbe>("gateway_probe_exit_ip", { proxyUrl: proxyUrl ?? null }),
  /** 把号放进网关的接力队。名单外的号网关一概不碰，所以只有用户点了才进来。 */
  enroll: (labels: string[]) => call<GatewayStatus>("gateway_enroll", { labels }),
  unenroll: (label: string) => call<GatewayStatus>("gateway_unenroll", { label }),
  setCurrent: (label: string) => call<GatewayStatus>("gateway_set_current", { label }),
  resetLane: () => call<GatewayStatus>("gateway_reset_lane"),
  /** 用户建的一条通道的接力队：指定当前号 / 清掉耗尽与冷却。 */
  channelSetCurrent: (channel: GatewayChannelId, label: string) =>
    call<GatewayStatus>("gateway_channel_set_current", { channel, label }),
  channelResetLane: (channel: GatewayChannelId) => call<GatewayStatus>("gateway_channel_reset_lane", { channel }),
  /** 某个平台的全部号：开没开、能不能用、已经在哪几条通道里。建通道、挑号时列它。 */
  channelAccounts: (platform: string) => call<PlatformAccountView[]>("gateway_channel_accounts", { platform }),
  /** 新建一条通道：选平台、起前缀、挑号。 */
  createChannel: (input: ChannelInput) => call<GatewayStatus>("gateway_channel_create", { input }),
  /** 改名、换成员。前缀不能改。 */
  updateChannel: (id: GatewayChannelId, patch: ChannelPatch) => call<GatewayStatus>("gateway_channel_update", { id, patch }),
  /** 删掉一条通道：前缀留作墓碑，写着它的请求会被明确拒绝；正借给 Mesh 设备的一并停借。 */
  deleteChannel: (id: GatewayChannelId) => call<GatewayStatus>("gateway_channel_delete", { id }),
  /** 一个号在这个平台的哪几条通道里（整份换掉）。 */
  setAccountChannels: (platform: string, accountId: string, channels: GatewayChannelId[]) =>
    call<GatewayStatus>("gateway_account_channels", { platform, accountId, channels }),
  /** 账号页「用这个」：它在这个平台的哪几条通道里，就在哪几条里当当前号。 */
  platformSetCurrent: (platform: string, label: string) =>
    call<GatewayStatus>("gateway_platform_set_current", { platform, label }),
  /** 账号页「重置接力状态」：这个平台的每条通道都清掉耗尽 / 冷却。 */
  platformResetLane: (platform: string) => call<GatewayStatus>("gateway_platform_reset_lane", { platform }),
  /** 最近的异步媒体任务（生视频）。 */
  mediaJobs: (limit = 20) => call<MediaJob[]>("gateway_media_jobs", { limit }),
  /** 最近请求的明细（只在内存里，新的在前）。 */
  requests: (limit = 100) => call<RequestLogEntry[]>("gateway_requests", { limit }),
  clearRequests: () => call<void>("gateway_clear_requests"),
  /** 口令的唯一出口。用户显式点「显示 / 复制」才调。 */
  revealKey: () => call<string>("gateway_reveal_key"),
  rotateKey: () => call<string>("gateway_rotate_key"),
  /** 分发子密钥（Sub-Keys）与先跑后付（Run-Pay）对账单。 */
  subKeysList: () => call<SubKeyView[]>("gateway_sub_keys_list"),
  subKeyCreate: (input: SubKeyInput) => call<SubKeyCreated>("gateway_sub_key_create", { input }),
  subKeyUpdate: (id: string, patch: SubKeyPatch) =>
    call<SubKeyView>("gateway_sub_key_update", { id, patch }),
  subKeyDelete: (id: string) => call<void>("gateway_sub_key_delete", { id }),
  subKeyReveal: (id: string) => call<string>("gateway_sub_key_reveal", { id }),
  subKeySettleReset: (id: string) => call<SubKeyView>("gateway_sub_key_settle_reset", { id }),
  subKeyStatement: (id: string, cnyRate?: number | null) =>
    call<SubKeyStatement>("gateway_sub_key_statement", { id, cnyRate: cnyRate ?? null }),
  mintCursorJwt: (subKeyId?: string | null) =>
    call<string>("gateway_mint_cursor_jwt", { subKeyId: subKeyId ?? null }),
  localIps: () => call<string[]>("gateway_local_ips"),
  bundleInspect: (input: {
    text: string;
    platform?: string | null;
    protectExisting?: boolean;
    allowExpired?: boolean;
  }) =>
    call<BundleInspectResult>("bundle_inspect", {
      text: input.text,
      platform: input.platform ?? null,
      protectExisting: input.protectExisting ?? true,
      allowExpired: input.allowExpired ?? false,
    }),
  bundleImport: (input: {
    text: string;
    platform?: string | null;
    note?: string | null;
    autoChannel?: boolean;
    safeDisabled?: boolean;
    protectExisting?: boolean;
    allowExpired?: boolean;
    proxyNodeId?: string | null;
    autoPinMachineId?: boolean;
  }) =>
    call<BundleImportResult>("bundle_import", {
      text: input.text,
      platform: input.platform ?? null,
      note: input.note ?? null,
      autoChannel: input.autoChannel ?? true,
      safeDisabled: input.safeDisabled ?? false,
      protectExisting: input.protectExisting ?? true,
      allowExpired: input.allowExpired ?? false,
      proxyNodeId: input.proxyNodeId?.trim() || null,
      autoPinMachineId: input.autoPinMachineId ?? true,
    }),
  bundleExport: (options?: BundleExportOptions) =>
    call<BundleExportResult>("bundle_export", { options: options ?? {} }),
  keepaliveStatus: () => call<KeepaliveStatus>("keepalive_status"),
  keepaliveSetConfig: (input: {
    enabled?: boolean;
    autoResyncLocal?: boolean;
    intervalSecs?: number;
    preset?: KeepalivePreset;
    quietHours?: QuietHoursConfig;
    resetChannels?: boolean;
  }) =>
    call<KeepaliveStatus>("keepalive_set_config", {
      enabled: input.enabled ?? null,
      autoResyncLocal: input.autoResyncLocal ?? null,
      intervalSecs: input.intervalSecs ?? null,
      preset: input.preset ?? null,
      quietHours: input.quietHours ?? null,
      resetChannels: input.resetChannels ?? null,
    }),
  keepaliveSetChannelConfig: (patch: ChannelKeepalivePatch) =>
    call<KeepaliveStatus>("keepalive_set_channel_config", { patch }),
  keepaliveResetCircuit: (platform?: string | null) =>
    call<KeepaliveStatus>("keepalive_reset_circuit", { platform: platform ?? null }),
  keepaliveRunNow: (platform?: string | null) =>
    call<KeepaliveSweepReport>("keepalive_run_now", { platform: platform ?? null }),
  keepaliveRunDailyNow: (
    platform?: string | null,
    action?: string | null,
    accountId?: string | null,
  ) =>
    call<DailyTaskSweepReport>("keepalive_run_daily_now", {
      platform: platform ?? null,
      action: action ?? null,
      accountId: accountId ?? null,
    }),
  keepaliveDailyLedger: (platform?: string | null) =>
    call<DailyActionLedgerEntry[]>("keepalive_daily_ledger", { platform: platform ?? null }),
  keepaliveSetDailyConfig: (input: {
    dailyTasksEnabled?: boolean;
    dailyStartHour?: number;
    dailyEndHour?: number;
  }) =>
    call<KeepaliveStatus>("keepalive_set_daily_config", {
      dailyTasksEnabled: input.dailyTasksEnabled ?? null,
      dailyStartHour: input.dailyStartHour ?? null,
      dailyEndHour: input.dailyEndHour ?? null,
    }),
  proxyNodesList: () => call<ProxyNode[]>("gateway_proxy_nodes_list"),
  proxyNodeUpsert: (input: ProxyNodeInput) =>
    call<ProxyNode>("gateway_proxy_node_upsert", { input }),
  proxyNodeDelete: (nodeId: string) =>
    call<boolean>("gateway_proxy_node_delete", { nodeId }),
  accountProxyBindingsList: () =>
    call<AccountProxyBinding[]>("gateway_account_proxy_bindings_list"),
  accountProxyBind: (platform: string, accountId: string, nodeId: string | null) =>
    call<AccountProxyBinding[]>("gateway_account_proxy_bind", {
      platform,
      accountId,
      nodeId,
    }),
  accountProxyAutoAssign: (platform: string, mode: AutoAssignMode = "unbound_only") =>
    call<AutoAssignOutcome>("gateway_account_proxy_auto_assign", { platform, mode }),
  clashVergeDetect: (customDir?: string | null) =>
    call<ClashVergeDetection>("gateway_clash_verge_detect", { customDir: customDir ?? null }),
  clashVergeImportNodes: (options?: ClashImportOptions) =>
    call<ClashImportOutcome>("gateway_clash_verge_import_nodes", { options: options ?? {} }),
  clashVergeApplyListeners: (options?: ClashApplyListenersOptions) =>
    call<ClashApplyListenersOutcome>("gateway_clash_verge_apply_listeners", {
      options: options ?? {},
    }),
  clashVergeRollbackListeners: (customDir?: string | null) =>
    call<ClashRollbackOutcome>("gateway_clash_verge_rollback_listeners", {
      customDir: customDir ?? null,
    }),
  proxyNodesEvaluate: (nodeIds?: string[] | null, concurrency?: number | null) =>
    call<NodeEvaluationResult[]>("gateway_proxy_nodes_evaluate", {
      nodeIds: nodeIds ?? null,
      concurrency: concurrency ?? null,
    }),
  accountProxySmartAssign: (options?: SmartAssignOptions) =>
    call<AutoAssignOutcome>("gateway_account_proxy_smart_assign", { options: options ?? {} }),
  accountPriorityProfiles: (platform?: string | null) =>
    call<AccountPriorityProfile[]>("gateway_account_priority_profiles", {
      platform: platform ?? null,
    }),
  webviewLoginStart: (opts: WebviewLoginStartRequest) =>
    call<WebviewLoginStatusView>("webview_login_start", {
      req: {
        ...opts,
        clientSurface: opts.clientSurface?.trim() || null,
      },
    }),
  webviewLoginStatus: (sessionId: string) =>
    call<WebviewLoginStatusView>("webview_login_status", { sessionId }),
  webviewLoginCancel: (sessionId: string) =>
    call<void>("webview_login_cancel", { sessionId }),
  kimicodeOauthStart: (realm?: string | null, proxyNodeId?: string | null) =>
    call<KimiCodeDeviceStart>("kimicode_oauth_start", {
      realm: realm ?? null,
      proxyNodeId: proxyNodeId?.trim() || null,
    }),
  kimicodeOauthPoll: (input: {
    sessionId: string;
    accountName?: string | null;
    proxyNodeId?: string | null;
    autoPinMachineId?: boolean;
  }) =>
    call<KimiCodeDevicePoll>("kimicode_oauth_poll", {
      sessionId: input.sessionId,
      accountName: input.accountName ?? null,
      proxyNodeId: input.proxyNodeId?.trim() || null,
      autoPinMachineId: input.autoPinMachineId ?? true,
    }),
  kimicodeOauthCancel: (sessionId: string) =>
    call<boolean>("kimicode_oauth_cancel", { sessionId }),
  qwencodeOauthStart: (proxyNodeId?: string | null) =>
    call<QwenCodeDeviceStart>("qwencode_oauth_start", {
      proxyNodeId: proxyNodeId?.trim() || null,
    }),
  qwencodeOauthPoll: (input: {
    sessionId: string;
    accountName?: string | null;
    proxyNodeId?: string | null;
    autoPinMachineId?: boolean;
  }) =>
    call<QwenCodeDevicePoll>("qwencode_oauth_poll", {
      sessionId: input.sessionId,
      accountName: input.accountName ?? null,
      proxyNodeId: input.proxyNodeId?.trim() || null,
      autoPinMachineId: input.autoPinMachineId ?? true,
    }),
  qwencodeOauthCancel: (sessionId: string) =>
    call<boolean>("qwencode_oauth_cancel", { sessionId }),
  /** 一键为指定平台（或全平台 null）的所有未锁定账号生成 64 位独立固定机器码。 */
  autoPinMachineIds: (platform?: string | null) =>
    call<AutoPinOutcome>("gateway_account_auto_pin_machine_ids", {
      platform: platform ?? null,
    }),
  /** 为刚添加/导入的账号立即绑定代理节点并锁定 64 位独立固定机器码。 */
  applyAccountIsolation: (input: {
    platform: string;
    accountId: string;
    accountLabel: string;
    proxyNodeId?: string | null;
    autoPinMachineId?: boolean;
  }) =>
    call<AccountIsolationOutcome>("gateway_apply_account_isolation", {
      platform: input.platform,
      accountId: input.accountId,
      accountLabel: input.accountLabel,
      proxyNodeId: input.proxyNodeId?.trim() || null,
      autoPinMachineId: input.autoPinMachineId ?? true,
    }),
};

// ── 订阅通道的账号（ChatGPT / Grok / Kiro）──────────────────────────────────────

export const chatgpt = {
  list: () => call<ChatGptAccount[]>("chatgpt_list"),
  /** 上次从上游拉到的模型目录；空 = 还没拉过，网关用静态清单。 */
  models: () => call<ChatGptManifestModel[]>("chatgpt_models"),
  /** 现在拉一次目录（加号和开网关时也会自动拉）。 */
  refreshModels: () => call<ChatGptManifestModel[]>("chatgpt_refresh_models"),
  /**
   * 发起授权：Rust 侧拼好链接、在本机 1455 上把回调监听绑起来、打开系统浏览器。
   * `callbackListening` 为 true 时后续状态经 `onChatGptLogin` 推回；否则要 `loginComplete`。
   */
  loginStart: (note?: string, opts?: { proxyNodeId?: string | null; openBrowser?: boolean }) =>
    call<ChatGptLoginHandle>("chatgpt_login_start", {
      note,
      proxyNodeId: opts?.proxyNodeId?.trim() || null,
      openBrowser: opts?.openBrowser ?? null,
    }),
  /** 手贴路径：把浏览器地址栏的回调地址（或 `code#state`）贴回来。 */
  loginComplete: (sessionId: string, callback: string, proxyNodeId?: string | null) =>
    call<ChatGptAccount>("chatgpt_login_complete", {
      sessionId,
      callback,
      proxyNodeId: proxyNodeId?.trim() || null,
    }),
  loginCancel: (sessionId: string) => call<void>("chatgpt_login_cancel", { sessionId }),
  /** 读本机 `~/.codex/auth.json`（`codex login` 留下的）。 */
  importCodexCli: (opts?: { proxyNodeId?: string | null; autoPinMachineId?: boolean }) =>
    call<ChatGptAccount>("chatgpt_import_codex_cli", {
      proxyNodeId: opts?.proxyNodeId?.trim() || null,
      autoPinMachineId: opts?.autoPinMachineId ?? null,
    }),
  /** `auth.json` / sub2api Codex session JSON / `access----refresh` / 单个 refresh。可一次多个。明文只进 Rust。 */
  importText: (
    text: string,
    note?: string,
    opts?: { proxyNodeId?: string | null; autoPinMachineId?: boolean },
  ) =>
    call<ChatGptImportOutcome>("chatgpt_import_text", {
      text,
      note,
      proxyNodeId: opts?.proxyNodeId?.trim() || null,
      autoPinMachineId: opts?.autoPinMachineId ?? null,
    }),
  remove: (id: string) => call<void>("chatgpt_remove", { id }),
  setEnabled: (id: string, enabled: boolean) =>
    call<ChatGptAccount>("chatgpt_set_enabled", { id, enabled }),
  setNote: (id: string, note: string | null) =>
    call<ChatGptAccount>("chatgpt_set_note", { id, note }),
  refreshUsage: (id: string) => call<ChatGptUsage>("chatgpt_refresh_usage", { id }),
  refreshBilling: (id: string) => call<ChatGptBilling>("chatgpt_refresh_billing", { id }),
  codexStatus: () => call<CodexSwitchStatus>("chatgpt_codex_status"),
  codexDeviceIds: (id: string) => call<CodexDeviceIds | null>("chatgpt_codex_device_ids", { id }),
  codexSwitch: (id: string, options?: CodexSwitchOptions) =>
    call<CodexSwitchOutcome>("chatgpt_codex_switch", { id, options }),
  codexRestore: () => call<CodexSwitchStatus>("chatgpt_codex_restore"),
  /** 接力队操作作用在这个平台的每条通道上（一个号可以同时在几条通道里）。 */
  setCurrent: (label: string) => gateway.platformSetCurrent("chatgpt", label),
  resetLane: () => gateway.platformResetLane("chatgpt"),
};

export const kiro = {
  list: () => call<DeviceAccount[]>("kiro_list"),
  loginStart: (note?: string, opts?: { proxyNodeId?: string | null; openBrowser?: boolean }) =>
    call<DeviceLoginHandle>("kiro_login_start", {
      note,
      proxyNodeId: opts?.proxyNodeId?.trim() || null,
      openBrowser: opts?.openBrowser ?? null,
    }),
  loginCancel: (sessionId: string) => call<void>("kiro_login_cancel", { sessionId }),
  socialStart: (
    provider?: string,
    note?: string,
    opts?: { proxyNodeId?: string | null; openBrowser?: boolean },
  ) =>
    call<SocialLoginStart>("kiro_social_start", {
      provider,
      note,
      proxyNodeId: opts?.proxyNodeId?.trim() || null,
      openBrowser: opts?.openBrowser ?? null,
    }),
  socialComplete: (sessionId: string, callback: string, proxyNodeId?: string | null) =>
    call<DeviceAccount>("kiro_social_complete", {
      sessionId,
      callback,
      proxyNodeId: proxyNodeId?.trim() || null,
    }),
  socialCancel: (sessionId: string) => call<void>("kiro_social_cancel", { sessionId }),
  importLocal: (opts?: { proxyNodeId?: string | null; autoPinMachineId?: boolean }) =>
    call<DeviceAccount>("kiro_import_cli", {
      proxyNodeId: opts?.proxyNodeId?.trim() || null,
      autoPinMachineId: opts?.autoPinMachineId ?? null,
    }),
  importText: (
    text: string,
    note?: string,
    opts?: { proxyNodeId?: string | null; autoPinMachineId?: boolean },
  ) =>
    call<DeviceAccount>("kiro_import_text", {
      text,
      note,
      proxyNodeId: opts?.proxyNodeId?.trim() || null,
      autoPinMachineId: opts?.autoPinMachineId ?? null,
    }),
  remove: (id: string) => call<void>("kiro_remove", { id }),
  setEnabled: (id: string, enabled: boolean) => call<DeviceAccount>("kiro_set_enabled", { id, enabled }),
  setNote: (id: string, note: string | null) => call<DeviceAccount>("kiro_set_note", { id, note }),
  /** 现在问一次套餐和额度。 */
  refreshQuota: (id: string) => call<DeviceAccount>("kiro_refresh_usage", { id }),
  /** 切号到本机 Kiro IDE 客户端。 */
  switchToClient: (id: string) => call<KiroSwitchOutcome>("kiro_switch_to_client", { id }),
  /** 获取本机 Kiro IDE 客户端当前激活账号信息。 */
  activeClient: () => call<KiroActiveInfo | null>("kiro_active_client"),
  setCurrent: (label: string) => gateway.platformSetCurrent("kiro", label),
  resetLane: () => gateway.platformResetLane("kiro"),
};

/**
 * ZCode（智谱 GLM 编码套餐）。
 *
 * 没有 `loginStart`：官方 ZCode 客户端登录后把凭证写在 `~/.zcode/v2/credentials.json`，
 * 用户在那边登录一次，这里直接读。所以入口只有「从客户端导入」和「粘贴」两个。
 *
 * 导入回的是一份报告而不是一个号：一份凭证文件里常常同时有个人版、团队版和体验套餐。
 */
export const zcode = {
  list: () => call<DeviceAccount[]>("zcode_list"),
  /** 本机官方客户端在不在、凭证文件在哪。 */
  probeClient: () => call<ZcodeClientProbe>("zcode_probe_client"),
  importLocal: (
    note?: string,
    opts?: { proxyNodeId?: string | null; autoPinMachineId?: boolean },
  ) =>
    call<ZcodeImportReport>("zcode_import_client", {
      note,
      proxyNodeId: opts?.proxyNodeId?.trim() || null,
      autoPinMachineId: opts?.autoPinMachineId ?? null,
    }),
  /** 一行 `{apiKeyId}.{apiKeySecret}`、一个 JWT，或一整份 credentials.json 都认。 */
  importText: (
    text: string,
    note?: string,
    backend?: string,
    opts?: { proxyNodeId?: string | null; autoPinMachineId?: boolean },
  ) =>
    call<ZcodeImportReport>("zcode_import_text", {
      text,
      note,
      provider: backend ?? null,
      proxyNodeId: opts?.proxyNodeId?.trim() || null,
      autoPinMachineId: opts?.autoPinMachineId ?? null,
    }),
  remove: (id: string) => call<void>("zcode_remove", { id }),
  setEnabled: (id: string, enabled: boolean) => call<DeviceAccount>("zcode_set_enabled", { id, enabled }),
  setNote: (id: string, note: string | null) => call<DeviceAccount>("zcode_set_note", { id, note }),
  refreshQuota: (id: string) => call<ZcodeQuotaSummary>("zcode_refresh_quota", { id }),
  setCurrent: (label: string) => gateway.platformSetCurrent("zcode", label),
  resetLane: () => gateway.platformResetLane("zcode"),
};

/**
 * Claude 订阅。OAuth / setup-token / Console API Key 直连 api.anthropic.com 的 Messages。
 * OAuth 出站按 Claude Code 指纹发，用量记在套餐额度。
 * 授权是 PKCE：本机 54545 在听时同意后自动完成，端口被占再贴回调地址。
 * 也可以导入本机 Claude Code 的凭证文件或钥匙串。
 */
export const claude = {
  list: () => call<DeviceAccount[]>("claude_list"),
  loginStart: (note?: string, proxyNodeId?: string | null) =>
    call<{ loginId: string; authorizeUrl: string; callbackListening: boolean }>("claude_login_start", {
      note,
      proxyNodeId: proxyNodeId?.trim() || null,
    }),
  loginCancel: () => call<void>("claude_login_cancel"),
  importText: (
    text: string,
    note?: string,
    proxyNodeId?: string | null,
    autoPinMachineId?: boolean,
  ) =>
    call<{ accounts: DeviceAccount[]; skipped: string[] }>("claude_import_text", {
      text,
      note,
      proxyNodeId: proxyNodeId?.trim() || null,
      autoPinMachineId: autoPinMachineId ?? null,
    }),
  probeLocal: () => call<{ present: boolean; path: string; also?: string | null }>("claude_probe_local"),
  importLocal: (
    note?: string,
    opts?: { proxyNodeId?: string | null; autoPinMachineId?: boolean },
  ) =>
    call<{ accounts: DeviceAccount[]; skipped: string[] }>("claude_import_local", {
      note,
      proxyNodeId: opts?.proxyNodeId?.trim() || null,
      autoPinMachineId: opts?.autoPinMachineId ?? null,
    }),
  refreshQuota: (id: string) => call<DeviceAccount>("claude_refresh_quota", { id }),
  remove: (id: string) => call<void>("claude_remove", { id }),
  setEnabled: (id: string, enabled: boolean) => call<DeviceAccount>("claude_set_enabled", { id, enabled }),
  setNote: (id: string, note: string | null) => call<DeviceAccount>("claude_set_note", { id, note }),
  setCurrent: (label: string) => gateway.platformSetCurrent("claude", label),
  resetLane: () => gateway.platformResetLane("claude"),
};

/**
 * Google 反重力 (Antigravity)。Google OAuth 2.0 PKCE 授权与静默续期。
 */
export const antigravity = {
  list: () => call<DeviceAccount[]>("antigravity_list"),
  loginStart: (note?: string, proxyNodeId?: string | null) =>
    call<{ loginId: string; authorizeUrl: string; callbackListening: boolean }>(
      "antigravity_login_start",
      { note, proxyNodeId: proxyNodeId?.trim() || null },
    ),
  loginCancel: () => call<void>("antigravity_login_cancel"),
  importText: (
    text: string,
    note?: string,
    opts?: { proxyNodeId?: string | null; autoPinMachineId?: boolean },
  ) =>
    call<DeviceAccount>("antigravity_import_text", {
      text,
      note,
      proxyNodeId: opts?.proxyNodeId?.trim() || null,
      autoPinMachineId: opts?.autoPinMachineId ?? null,
    }),
  probeLocal: () => call<{ present: boolean; path: string; also?: string | null }>("antigravity_probe_local"),
  importLocal: (
    note?: string,
    opts?: { proxyNodeId?: string | null; autoPinMachineId?: boolean },
  ) =>
    call<DeviceAccount>("antigravity_import_local", {
      note,
      proxyNodeId: opts?.proxyNodeId?.trim() || null,
      autoPinMachineId: opts?.autoPinMachineId ?? null,
    }),
  refreshQuota: (id: string) => call<DeviceAccount>("antigravity_refresh_quota", { id }),
  /** 切号到本机反重力客户端。 */
  switchToClient: (id: string) => call<AntigravitySwitchOutcome>("antigravity_switch_to_client", { id }),
  /** 获取本机反重力客户端当前激活账号信息。 */
  activeClient: () => call<AntigravityActiveInfo | null>("antigravity_active_client"),
  remove: (id: string) => call<void>("antigravity_remove", { id }),
  setEnabled: (id: string, enabled: boolean) => call<DeviceAccount>("antigravity_set_enabled", { id, enabled }),
  setNote: (id: string, note: string | null) => call<DeviceAccount>("antigravity_set_note", { id, note }),
  setCurrent: (label: string) => gateway.platformSetCurrent("antigravity", label),
  resetLane: () => gateway.platformResetLane("antigravity"),
};

/**
 * Qoder。聊天走官方网关的 COSY 签名 SSE，不经过 qodercli。没有设备码登录：贴一把
 * Personal Access Token，国际版和国内版各算一个号。
 */
export const qoder = {
  list: () => call<DeviceAccount[]>("qoder_list"),
  importText: (
    text: string,
    note?: string,
    backend?: string,
    proxyNodeId?: string | null,
    autoPinMachineId?: boolean,
  ) =>
    call<ZcodeImportReport>("qoder_import_text", {
      text,
      note,
      backend,
      proxyNodeId: proxyNodeId?.trim() || null,
      autoPinMachineId: autoPinMachineId ?? null,
    }),
  remove: (id: string) => call<void>("qoder_remove", { id }),
  setEnabled: (id: string, enabled: boolean) => call<DeviceAccount>("qoder_set_enabled", { id, enabled }),
  setNote: (id: string, note: string | null) => call<DeviceAccount>("qoder_set_note", { id, note }),
  refreshQuota: (id: string) => call<DeviceAccount>("qoder_refresh_usage", { id }),
  setCurrent: (label: string) => gateway.platformSetCurrent("qoder", label),
  resetLane: () => gateway.platformResetLane("qoder"),
};

// ── 一键接入 ─────────────────────────────────────────────────────────────────

/** 有能直接写的配置文件的客户端。 */
export type ConnectTool =
  | "claude"
  | "codex"
  | "opencode"
  | "grok"
  | "pi"
  | "dsh"
  | "gemini"
  | "qwencode"
  | "droid"
  | "aider"
  | "goose";

export const connect = {
  /** 这个工具的配置现在指向哪。不改任何东西。 */
  inspect: (tool: ConnectTool) => call<ClientState>("connect_inspect", { tool }),
  /** 所有客户端一起查。 */
  inspectAll: () => call<ClientState[]>("connect_inspect_all"),
  /**
   * 接入 / 更新接入：记下这个客户端的路由、确保网关开着、备份原文件、合并写入。
   * 钥匙不经过前端。已经接好的客户端改路由也调它——路由即时生效，配置里的显示名跟着更新。
   */
  apply: (tool: ConnectTool, route: ClientRoute) => call<ConnectResult>("connect_apply", { tool, route }),
  /** 撤销：按清单还原备份 / 删掉我们建的文件；没清单就只剔我们的键。 */
  revert: (tool: ConnectTool) => call<ConnectReverted>("connect_revert", { tool }),
  /** 照这个客户端的样子（同一个口、同一种方言、配置里那个模型名）发一句。 */
  test: (tool: ConnectTool, prompt?: string) => call<ConnectTest>("connect_test", { tool, prompt: prompt ?? null }),
};

export const keyProviders = {
  list: () => call<KeyProvider[]>("key_providers_list"),
  save: (input: KeyProviderInput) => call<KeyProvider>("key_providers_save", { input }),
  setEnabled: (id: string, enabled: boolean) => call<KeyProvider>("key_providers_set_enabled", { id, enabled }),
  remove: (id: string) => call<void>("key_providers_delete", { id }),
  reveal: (id: string) => call<string>("key_providers_reveal", { id }),
  models: (query: {
    baseUrl: string;
    apiFormat: KeyProvider["apiFormat"];
    authField: KeyProvider["authField"];
    apiKey?: string | null;
    providerId?: string | null;
  }) => call<string[]>("key_providers_models", { query }),
  /** 直接打这家（不经过网关）：钥匙、地址、模型通不通。模型空着测清单里第一个。 */
  ping: (providerId: string, model?: string | null) =>
    call<ProviderPing>("key_providers_ping", { query: { providerId, model: model ?? null } }),
  /** 从上游实时同步这家供应商 / 内置号池的模型目录并落库刷新网关。 */
  syncModels: (providerId: string) =>
    call<SyncProviderModelsOutcome>("key_providers_sync_models", { providerId }),
  /** 让这家排到它所有模型的最前面（网关「用这家」）。 */
  prefer: (name: string) => gateway.platformSetCurrent("provider", name),
  resetLane: () => gateway.platformResetLane("provider"),
  /** 设置 WorkBuddy / Trae 等内置号池账号的协议出口身份（如 codebuddy-cli / workbuddy / codebuddy-ide / trae-ide / trae-solo）。 */
  setClientSurface: (id: string, clientSurface: string) =>
    call<KeyProvider>("provider_set_client_surface", { id, clientSurface }),
  /** 读取各供应商 / 内置号池账号当前的协议出口身份映射。 */
  clientSurfaces: () => call<Record<string, string>>("provider_client_surfaces"),
  /** Loomy 原生手机号发送短信验证码。 */
  loomySmsSend: (phone: string, proxyNodeId?: string | null) =>
    call<LoomySmsSendResult>("loomy_sms_send", {
      phone,
      proxyNodeId: proxyNodeId?.trim() || null,
    }),
  /** Loomy 原生手机验证码校验并入池。 */
  loomySmsVerify: (opts: {
    phone: string;
    code: string;
    msgid: string;
    accountName?: string | null;
    proxyNodeId?: string | null;
    autoPinMachineId?: boolean;
  }) =>
    call<LoomySmsVerifyResult>("loomy_sms_verify", {
      phone: opts.phone,
      code: opts.code,
      msgid: opts.msgid,
      accountName: opts.accountName?.trim() || null,
      proxyNodeId: opts.proxyNodeId?.trim() || null,
      autoPinMachineId: opts.autoPinMachineId ?? true,
    }),
  /** Loomy 原生微信扫码登录发起。 */
  loomyWechatQrStart: (proxyNodeId?: string | null) =>
    call<LoomyWechatQrStart>("loomy_wechat_qr_start", {
      proxyNodeId: proxyNodeId?.trim() || null,
    }),
  /** Loomy 原生微信扫码登录轮询。 */
  loomyWechatQrPoll: (opts: {
    uuid: string;
    lastErrcode?: number | null;
    accountName?: string | null;
    proxyNodeId?: string | null;
    autoPinMachineId?: boolean;
  }) =>
    call<LoomyWechatQrPoll>("loomy_wechat_qr_poll", {
      uuid: opts.uuid,
      lastErrcode: opts.lastErrcode ?? null,
      accountName: opts.accountName?.trim() || null,
      proxyNodeId: opts.proxyNodeId?.trim() || null,
      autoPinMachineId: opts.autoPinMachineId ?? true,
    }),
  /** Loomy 原生微信首次登录绑定手机：发送短信验证码。 */
  loomyWechatBindSend: (opts: {
    rcode: string;
    phone: string;
    proxyNodeId?: string | null;
  }) =>
    call<LoomyWechatBindSendResult>("loomy_wechat_bind_send", {
      rcode: opts.rcode,
      phone: opts.phone,
      proxyNodeId: opts.proxyNodeId?.trim() || null,
    }),
  /** Loomy 原生微信首次登录绑定手机：校验短信验证码并入池。 */
  loomyWechatBindVerify: (opts: {
    rcode: string;
    phone: string;
    code: string;
    msgid: string;
    accountName?: string | null;
    proxyNodeId?: string | null;
    autoPinMachineId?: boolean;
  }) =>
    call<LoomyWechatBindVerifyResult>("loomy_wechat_bind_verify", {
      rcode: opts.rcode,
      phone: opts.phone,
      code: opts.code,
      msgid: opts.msgid,
      accountName: opts.accountName?.trim() || null,
      proxyNodeId: opts.proxyNodeId?.trim() || null,
      autoPinMachineId: opts.autoPinMachineId ?? true,
    }),
  /** 商汤小浣熊原生微信扫码登录发起。 */
  raccoonQrStart: (proxyNodeId?: string | null) =>
    call<RaccoonQrStart>("raccoon_qr_start", {
      proxyNodeId: proxyNodeId?.trim() || null,
    }),
  /** 商汤小浣熊原生微信扫码登录轮询。 */
  raccoonQrPoll: (opts: {
    code: string;
    accountName?: string | null;
    proxyNodeId?: string | null;
    autoPinMachineId?: boolean;
  }) =>
    call<RaccoonQrPoll>("raccoon_qr_poll", {
      code: opts.code,
      accountName: opts.accountName?.trim() || null,
      proxyNodeId: opts.proxyNodeId?.trim() || null,
      autoPinMachineId: opts.autoPinMachineId ?? true,
    }),
};

/** `keyProviders` 的简短别名（含协议出口身份与 Loomy / 商汤小浣熊原生登录能力）。 */
export const providers = keyProviders;

// ── 权限预检 ────────────────────────────────────────────────────────────────

export const perms = {
  /** 现状。不弹任何系统窗。 */
  check: () => call<PermReport>("perms_check"),
  /** 申请：会弹系统窗的探针真跑一遍。不传 id = 全部。 */
  request: (id?: string) => call<PermReport>("perms_request", { id: id ?? null }),
  /** 首次启动的准备工作走完了（不管结果），以后不再主动弹。 */
  markPreflight: () => call<void>("perms_mark_preflight"),
  /** 打开系统设置里对应的那一页（macOS）。 */
  openSettings: (id: string) => call<void>("perms_open_settings", { id }),
};

// ── 事件 ────────────────────────────────────────────────────────────────────

/** 事件名。与 `commands::events` 一一对应。 */
export const EVENTS = {
  switchProgress: "switcher://progress",
  oauthState: "oauth://state",
  chatgptLogin: "chatgpt://login",
  claudeLogin: "claude://login",
  antigravityLogin: "antigravity://login",
  kiroLogin: "kiro://login",
  accountRefreshed: "accounts://refreshed",
  accountProvisioned: "accounts://provisioned",
  crsrProgress: "crsr://progress",
  webviewLoginUpdate: "webview-login://update",
} as const;

export function onWebviewLoginUpdate(
  cb: (s: WebviewLoginStatusView) => void,
): Promise<UnlistenFn> {
  return listen<WebviewLoginStatusView>(EVENTS.webviewLoginUpdate, (e) => cb(e.payload));
}

export function onCrsrProgress(cb: (p: CrsrProgress) => void): Promise<UnlistenFn> {
  return listen<CrsrProgress>(EVENTS.crsrProgress, (e) => cb(e.payload));
}

export function onSwitchProgress(cb: (p: SwitchProgress) => void): Promise<UnlistenFn> {
  return listen<SwitchProgress>(EVENTS.switchProgress, (e) => cb(e.payload));
}

export function onOauthState(cb: (s: OauthState) => void): Promise<UnlistenFn> {
  return listen<OauthState>(EVENTS.oauthState, (e) => cb(e.payload));
}

export function onChatGptLogin(cb: (s: ChatGptLoginState) => void): Promise<UnlistenFn> {
  return listen<ChatGptLoginState>(EVENTS.chatgptLogin, (e) => cb(e.payload));
}

export type ClaudeLoginState =
  | { state: "waiting"; sessionId: string; elapsedSecs: number }
  | { state: "succeeded"; sessionId: string }
  | { state: "failed"; sessionId: string; message: string; hint: string | null }
  | { state: "cancelled"; sessionId: string };

export function onClaudeLogin(cb: (s: ClaudeLoginState) => void): Promise<UnlistenFn> {
  return listen<ClaudeLoginState>(EVENTS.claudeLogin, (e) => cb(e.payload));
}

export type AntigravityLoginState =
  | { state: "waiting"; sessionId: string; elapsedSecs: number }
  | { state: "succeeded"; sessionId: string; account: DeviceAccount }
  | { state: "failed"; sessionId: string; message: string; hint: string | null }
  | { state: "cancelled"; sessionId: string };

export function onAntigravityLogin(cb: (s: AntigravityLoginState) => void): Promise<UnlistenFn> {
  return listen<AntigravityLoginState>(EVENTS.antigravityLogin, (e) => cb(e.payload));
}

export function onKiroLogin(cb: (s: DeviceLoginState) => void): Promise<UnlistenFn> {
  return listen<DeviceLoginState>(EVENTS.kiroLogin, (e) => cb(e.payload));
}

export interface AccountRefreshed {
  id: string;
  ok: boolean;
  message?: string | null;
}

export function onAccountRefreshed(cb: (r: AccountRefreshed) => void): Promise<UnlistenFn> {
  return listen<AccountRefreshed>(EVENTS.accountRefreshed, (e) => cb(e.payload));
}

/** 批量自动配置的逐个结果。一批号是分钟级的活，界面靠它一行一行填上去。 */
export function onAccountProvisioned(cb: (r: ProvisionReport) => void): Promise<UnlistenFn> {
  return listen<ProvisionReport>(EVENTS.accountProvisioned, (e) => cb(e.payload));
}

// ==========================================
// AetherHub Mesh (去中心化共享网络)
// ==========================================

export async function meshGetStatus(): Promise<MeshStatus> {
  return invoke<MeshStatus>("mesh_get_status");
}

export async function meshSetSharing(enabled: boolean): Promise<MeshStatus> {
  return invoke<MeshStatus>("mesh_set_sharing", { enabled });
}

export async function meshUpdateConfig(config: MeshConfig): Promise<MeshStatus> {
  return invoke<MeshStatus>("mesh_update_config", { config });
}

export async function meshGeneratePairingCode(opts?: {
  maxUses?: number;
  ttlSecs?: number;
}): Promise<PairingCodeInfo> {
  return invoke<PairingCodeInfo>("mesh_generate_pairing_code", {
    maxUses: opts?.maxUses,
    ttlSecs: opts?.ttlSecs,
  });
}

export async function meshPairDevice(code: string, peerName?: string): Promise<MeshPeer> {
  return invoke<MeshPeer>("mesh_pair_device", { code, peerName: peerName ?? null });
}

/** 出借方撤销一台使用方设备的授权，它的下一个请求立即被拒。 */
export async function meshRevokeAuthorizedPeer(pubkey: string): Promise<boolean> {
  return invoke<boolean>("mesh_revoke_authorized_peer", { pubkey });
}

export async function meshUnpairDevice(peerNodeId: string): Promise<boolean> {
  return invoke<boolean>("mesh_unpair_device", { peerNodeId });
}

export async function meshUpdatePeerChannels(peerNodeId: string, sharedChannels: string[]): Promise<boolean> {
  return invoke<boolean>("mesh_update_peer_channels", { peerNodeId, sharedChannels });
}

export async function meshUpdateAuthorizedPeerChannels(pubkey: string, channels: string[]): Promise<boolean> {
  return invoke<boolean>("mesh_update_authorized_peer_channels", { pubkey, channels });
}

export async function meshSyncPeer(peerNodeId: string): Promise<MeshPeer> {
  return invoke<MeshPeer>("mesh_sync_peer", { peerNodeId });
}

export async function meshUpdateHostChannel(channel: HostChannel): Promise<boolean> {
  return invoke<boolean>("mesh_update_host_channel", { channel });
}

export async function meshUpdateDeviceName(name: string): Promise<MeshStatus> {
  return invoke<MeshStatus>("mesh_update_device_name", { name });
}

