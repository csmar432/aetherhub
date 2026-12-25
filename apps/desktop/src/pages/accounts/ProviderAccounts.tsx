/**
 * 账号页的品牌化号源视图：承载 14 大内置协议号池（Amazon Quick / Trae IDE / Loomy / QuWork /
 * 商汤小浣熊 / 华为 CodeArts / Kimi Code / 美团 CatPaw / WorkBuddy / 豆包 / 通义 Qwen Code / 心流 iFlow / 百炼 Coding Plan / OpenCode Zen）与 API 渠道（25 预设）。
 *
 * - 每个内置号池顶部提供能力驱动的标准化引导条（一键同步本机客户端 / 扫码与设备码登录 / 折叠批量粘贴）；
 * - 实时按对应通道读取网关接力状态（冷却 / 当前主用 / 耗尽）；
 * - 每张号卡页脚内联展示专属代理线路与固定机器码风控标签（含强隔离未绑线路拦截预警）。
 */
import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { laneOf } from "../../gateway/channels";
import { accounts as accountsApi, errorText, gateway, keyProviders, providers as providerApi } from "../../ipc/api";
import type {
  ApiFormat,
  DailyActionLedgerEntry,
  DailyTaskSweepReport,
  DoubaoLocalProbe,
  DoubaoQrStart,
  GatewayCandidateState,
  GatewayStatus,
  KeyProvider,
  KimiCodeDeviceStart,
  LoomyWechatQrStart,
  QwenCodeDeviceStart,
  RaccoonQrStart,
  WebviewLoginStatusView,
} from "../../ipc/types";
import {
  BATCH_API_PRESETS,
  BUILTIN_POOL_API_FORMAT,
  channelMeta,
  type BuiltinPoolCategory,
} from "../../registry/channels";
import { ChannelLogo } from "../../relay/ChannelPicker";
import { gatewayChanged, onGatewayChanged } from "../../relay/gatewayBus";
import { go, type ProviderCategory, type Route } from "../../shell/nav";
import { CopyButton, Empty, ErrorNote, Icon, Spinner } from "../../ui/primitives";
import { QrCodeSvg } from "../../ui/QrCode";
import { Segmented } from "../../ui/Segmented";
import { Select } from "../../ui/Select";
import { toast } from "../../ui/toast";
import { fmtMs } from "../../ui/traffic";
import { AccountsToolbar, FilterRow, type MenuItem, type StatusPillItem } from "./AccountsToolbar";
import { ChannelChips, type ChannelPick } from "./ChannelChips";
import { placeAndToast } from "./channelPlacement";
import { eachLimit, SkeletonCards } from "./ChatGptProviderParts";
import { GatewayCard } from "./GatewayCard";
import { KeyProviderModal } from "./KeyProviderModal";
import {
  builtinPoolCategoryOf,
  FORMAT_ORDER,
  formatLabel,
  hostOf,
  primaryModel,
  providerBucket,
  providerHealth,
  providerMatches,
  type ProviderBucket,
  type ProviderPingResult,
} from "./keyModel";
import { accountsChanged } from "./platformCounts";
import { ProviderDrawer } from "./ProviderDrawer";
import {
  AccountRiskBadges,
  applyIsolationBatch,
  DEFAULT_RISK_PRESELECT,
  RiskPreselectRow,
  useAccountRiskMap,
  type RiskPreselectValue,
} from "./RiskPreselectRow";
import { WebviewLoginPanel } from "./WebviewLoginPanel";
import "./acct-chatgpt-provider.css";

type View = "all" | ProviderBucket;
type FormatFilter = "all" | ApiFormat;
type DoubaoLoginTab = "webview" | "qr" | "sms";
type LoomyLoginTab = "wechat_qr" | "sms" | "webview";
type RaccoonLoginTab = "webview" | "wechat_qr";
type DeviceOauthPlatform = "kimicode" | "qwen-code";
type DeviceOauthSession = KimiCodeDeviceStart | QwenCodeDeviceStart;

/** 支持「官方隔离窗口登录」直捕入池的内置号池（豆包已有专属三模登录面板，Kimi Code / Qwen Code 走原生设备码授权）。 */
const WEBVIEW_POOL_CATEGORIES = new Set<BuiltinPoolCategory>([
  "catpaw",
  "raccoon",
  "loomy",
  "quwork",
  "workbuddy",
  "trae",
  "codearts",
  "amazon-quick",
  "iflow",
]);

/** 支持积分/额度只读同步的内置号池。 */
const QUOTA_CAPABLE_POOLS = new Set<BuiltinPoolCategory>([
  "workbuddy",
  "trae",
  "loomy",
  "quwork",
  "raccoon",
  "doubao",
  "codearts",
  "kimicode",
  "qwen-code",
  "iflow",
  "bailian-coding",
  "opencode-zen",
]);

/** 支持每日签到/福利领取的内置号池（Kimi Code 仅支持额度同步，无每日签到接口）。 */
const CHECKIN_CAPABLE_POOLS = new Set<BuiltinPoolCategory>([
  "workbuddy",
  "trae",
  "loomy",
  "quwork",
  "raccoon",
  "doubao",
  "codearts",
]);

function clientSurfaceBadge(
  apiFormat: ApiFormat,
  rawSurface?: string | null,
): { label: string; title: string } | null {
  const norm = (rawSurface ?? "").trim().toLowerCase();
  if (apiFormat === "workbuddy") {
    switch (norm) {
      case "workbuddy":
        return {
          label: "WorkBuddy 出口",
          title: "当前协议出口身份：WorkBuddy 桌面端（可在详情抽屉切换）",
        };
      case "codebuddy-ide":
        return {
          label: "IDE 出口",
          title: "当前协议出口身份：CodeBuddy IDE（可在详情抽屉切换）",
        };
      case "codebuddy-cli":
      case "":
      default:
        return {
          label: "CLI 出口",
          title: "当前协议出口身份：CodeBuddy CLI（推荐默认，可在详情抽屉切换）",
        };
    }
  }
  if (apiFormat === "trae") {
    switch (norm) {
      case "trae-solo":
        return {
          label: "SOLO 出口",
          title: "当前协议出口身份：Trae SOLO（可在详情抽屉切换）",
        };
      case "trae-ide":
      case "":
      default:
        return {
          label: "IDE 出口",
          title: "当前协议出口身份：Trae IDE（可在详情抽屉切换）",
        };
    }
  }
  return null;
}

function QrVisual({ url, alt }: { url: string; alt: string }) {
  if (url.trim().startsWith("data:")) {
    return <img src={url} alt={alt} className="prov-doubao-qr-img" />;
  }
  return <QrCodeSvg text={url} size={136} className="prov-doubao-qr-img" label={alt} />;
}

function entryBalanceOf(entry: DailyActionLedgerEntry): string | null {
  const ext = entry as DailyActionLedgerEntry & { creditsAfter?: string | number | null };
  if (ext.creditsAfter != null && String(ext.creditsAfter).trim()) {
    return String(ext.creditsAfter).trim();
  }
  return entry.balanceText?.trim() || null;
}

function todayLocalDate(): string {
  const now = new Date();
  const y = now.getFullYear();
  const m = String(now.getMonth() + 1).padStart(2, "0");
  const d = String(now.getDate()).padStart(2, "0");
  return `${y}-${m}-${d}`;
}

interface BrandPasteMeta {
  subtitle: string;
  pastePlaceholder: string;
  pasteHint: string;
}

const BRAND_PASTE_META: Record<BuiltinPoolCategory, BrandPasteMeta> = {
  "amazon-quick": {
    subtitle: "推荐优先使用「一键同步本机」同步本机 Amazon Quick / Outpost 客户端登录态，亦支持官方隔离窗口或批量粘贴会话凭证接入号池。",
    pastePlaceholder: 'quick-1----{"accessToken":"..."}\n或直接粘贴会话凭证 JSON / 单行 Token',
    pasteHint:
      "推荐优先点击上方「一键同步本机」自动导入本机 Amazon Quick / Outpost 客户端登录态；手动粘贴支持每行一条（备注----凭证）或会话凭证 JSON。",
  },
  trae: {
    subtitle: "支持字节 Trae 官方回环 OAuth 登录（Trae IDE / Trae SOLO 出口自由切换）、本机一键同步与国内外多号池轮询。",
    pastePlaceholder: "trae-1----eyJhbGciOi...\neyJhbGciOi...",
    pasteHint:
      "推荐使用上方「官方隔离窗口登录」（官方 OAuth 回环）或「一键同步本机」；手动提取可读取客户端 User/globalStorage/storage.json 中的 iCubeAuthInfo。",
  },
  loomy: {
    subtitle: "支持原生微信扫码登录与手机验证码登录（支持代理隔离与机码锁定），亦支持一键同步本机 Loomy 客户端或批量粘贴入池。",
    pastePlaceholder: "loomy-1----token...\ntoken...",
    pasteHint:
      "推荐直接使用上方「微信扫码 / 短信登录」或「一键同步本机」；手动粘贴支持每行一条（备注----凭证）或整段 JSON。",
  },
  quwork: {
    subtitle: "推荐优先使用「一键同步本机客户端」同步本机微服 QuWork 桌面端会话，亦支持官方隔离窗口或粘贴多号凭证纳入聚合号池。",
    pastePlaceholder: "quwork-1----token...\ntoken...",
    pasteHint:
      "推荐优先点击上方「一键同步本机客户端」直接读取本机微服 QuWork 桌面端会话；手动粘贴支持每行一条（备注----凭证）或整段 JSON。",
  },
  raccoon: {
    subtitle: "支持商汤小浣熊官方桌面回环授权窗口与原生微信扫码登录，亦支持一键同步本机客户端或批量导入多号轮询。",
    pastePlaceholder: "raccoon-1----token...\ntoken...",
    pasteHint:
      "推荐直接使用上方「授权窗口 / 微信扫码登录」或「一键同步本机」；手动粘贴支持每行一条（备注----凭证）或整段 JSON。",
  },
  codearts: {
    subtitle: "支持华为云 CodeArts 官方 OAuth 隔离窗口直连授权（免手抄密钥）、一键同步本机客户端或批量粘贴凭证。",
    pastePlaceholder: "codearts-1----ak:sk[:security_token[:auth_token]]\n或直接粘贴凭证 JSON",
    pasteHint:
      "推荐直接使用上方「官方隔离窗口登录」（官方 OAuth 授权自动入池）或「一键同步本机」；手动粘贴兼容 AK:SK / Auth Token / 凭证 JSON。",
  },
  kimicode: {
    subtitle: "支持免装 CLI 直接设备码授权（隔离窗口 / 无痕浏览器）、实时额度同步与一键同步本机凭证，兼容国内站 (.com) 与国际站 (.ai)。",
    pastePlaceholder: "kimi-1----eyJhbGciOi...\neyJhbGciOi...",
    pasteHint:
      "提取路径：推荐直接用上方「设备码登录（免装 CLI）」；也可运行 kimi 后读取 ~/.kimi/credentials/kimi-code.json，支持 备注----Token 或整段 JSON。",
  },
  catpaw: {
    subtitle: "支持一键同步本机美团 CatPaw 客户端登录态，或批量导入多号凭证参与网关接力。",
    pastePlaceholder: "catpaw-1----X-Passport-Token\ncatpaw-2----token::uid\nX-Passport-Token",
    pasteHint:
      "提取路径：本机美团 CatPaw 客户端缓存（auth.json）或请求头 X-Passport-Token（SSO 票据）；每行一条，格式为 备注----X-Passport-Token 或 备注----token::uid（注意 uid 用 :: 拼接，切勿写成 token----uid），亦支持整段 JSON。",
  },
  workbuddy: {
    subtitle: "支持官方 OAuth / 桌面回环授权与多出口身份切换（默认推荐 CodeBuddy CLI，兼容 WorkBuddy 桌面端 / CodeBuddy IDE）及本机一键同步。",
    pastePlaceholder: "wb-1----eyJhbGciOi...::uid123\neyJhbGciOi...",
    pasteHint:
      "推荐使用上方「官方隔离窗口登录」或「一键同步本机」；手动提取支持 accessToken、token::uid 或 备注----token::uid。",
  },
  doubao: {
    subtitle: "推荐用官方隔离窗口登录（独立代理与无痕 Cookie，支持扫码/短信/滑块防 2046），亦支持本机同步与批量 Cookie 导入。",
    pastePlaceholder: "豆包号-1----sessionid=...; ttwid=...\nsessionid=...; ttwid=...",
    pasteHint:
      "提取路径：推荐直接用上方「隔离窗口 / 扫码登录」或「一键同步本机」；手动提取可在 doubao.com 开发者工具 Network 复制含 sessionid 与 ttwid 的 Cookie。",
  },
  "qwen-code": {
    subtitle: "支持免装 CLI 直接设备码授权（二维码扫码 / 隔离窗口 / 无痕浏览器）、实时额度同步与一键同步本机 ~/.qwen 凭证。",
    pastePlaceholder: 'qwen-1----{"access_token":"...","refresh_token":"..."}\n或直接粘贴 ~/.qwen/oauth_creds.json / 裸 Token',
    pasteHint:
      "提取路径：推荐直接用上方「设备码登录（免装 CLI）」或「一键同步本机 ~/.qwen」；手动提取可读取 ~/.qwen/oauth_creds.json，支持 备注----Token 或整段 JSON。",
  },
  iflow: {
    subtitle: "支持官方隔离窗口自动捕获 BXAuth 会话换取 API Key、一键同步本机 ~/.iflow 凭证，以及批量粘贴 API Key / Cookie。",
    pastePlaceholder: "iflow-1----sk-...\niflow-2----BXAuth=...\n或直接粘贴 ~/.iflow/settings.json",
    pasteHint:
      "推荐使用上方「官方隔离窗口登录」（自动捕获 BXAuth）或「一键同步本机 ~/.iflow」；手动粘贴支持 sk-... API Key、BXAuth=... Cookie、Netscape Cookie 行或 ~/.iflow/settings.json。",
  },
  "bailian-coding": {
    subtitle: "支持阿里云百炼 Coding Plan 国内版（coding.dashscope.aliyuncs.com）与国际版（coding-intl.dashscope.aliyuncs.com），一键同步本机配置或粘贴 sk-sp-* Key。",
    pastePlaceholder: "bailian-1----sk-sp-...\nsk-sp-...",
    pasteHint:
      "选择国内版或国际版区域后粘贴 sk-sp-* API Key（每行一条或 备注----sk-sp-...），网关会自动附加 Coding Plan 所需 User-Agent。",
  },
  "opencode-zen": {
    subtitle: "免注册即可 1 键启用 OpenCode Zen 免费公共池，也支持一键同步本机 OpenCode auth.json 或粘贴 oc_sk_* API Key。",
    pastePlaceholder: "zen-1----oc_sk_...\noc_sk_...\n或填入 public 启用免费公共池",
    pasteHint:
      '点击上方「启用 Zen 免费公共池」即可免注册激活免费编程模型；也可一键同步本机 OpenCode 凭证，或粘贴 oc_sk_* Key / auth.json（备注----oc_sk_...）。',
  },
};

function categoryOf(p: KeyProvider): ProviderCategory {
  return builtinPoolCategoryOf(p.apiFormat);
}

function brandTitleOf(cat: ProviderCategory): string {
  if (cat === "presets") return "API 渠道";
  return channelMeta(cat)?.label ?? cat;
}

function isBuiltinPoolCategory(cat: ProviderCategory): cat is BuiltinPoolCategory {
  return cat !== "presets" && cat in BUILTIN_POOL_API_FORMAT;
}

/** 一张供应商卡的高度（量过：没有提示行时 166）。骨架照它画，加载完不跳。 */
const CARD_HEIGHT = 166;

let cachedProviders: KeyProvider[] | null = null;
let cachedProviderStatus: GatewayStatus | null = null;
let cachedClientSurfaces: Record<string, string> = {};

export function ProviderAccounts({
  initialCategory,
  onGo,
}: {
  tabs?: ReactNode;
  initialCategory?: ProviderCategory;
  onGo: (r: Route) => void;
}) {
  const [list, setList] = useState<KeyProvider[] | null>(() => cachedProviders);
  const [status, setStatus] = useState<GatewayStatus | null>(() => cachedProviderStatus);
  const [clientSurfaces, setClientSurfaces] = useState<Record<string, string>>(() => cachedClientSurfaces);
  const [error, setError] = useState<unknown>(null);
  const category: ProviderCategory = initialCategory ?? "presets";
  const isBuiltinPool = isBuiltinPoolCategory(category);
  const metaEntry = isBuiltinPool ? channelMeta(category) : undefined;
  const brandPasteMeta: BrandPasteMeta | null = isBuiltinPool ? BRAND_PASTE_META[category] : null;
  const regionOptions = metaEntry?.regionOptions;
  const canLocalHarvest = Boolean(metaEntry?.capabilities.localHarvest);
  const hasDoubaoQr = category === "doubao" && Boolean(metaEntry?.capabilities.qrLogin);
  const hasWebviewPool = isBuiltinPool && WEBVIEW_POOL_CATEGORIES.has(category);
  const isQuotaCapable = isBuiltinPool && QUOTA_CAPABLE_POOLS.has(category);
  const isCheckinCapable = isBuiltinPool && CHECKIN_CAPABLE_POOLS.has(category);
  const isQwenCode = category === "qwen-code";
  const isOpencodeZen = category === "opencode-zen";
  const isDeviceOauthPool = category === "kimicode" || isQwenCode;
  const deviceOauthLabel = isQwenCode ? "Qwen Code" : "Kimi Code";

  const [view, setView] = useState<View>("all");
  const [query, setQuery] = useState("");
  const [format, setFormat] = useState<FormatFilter>("all");
  const [modal, setModal] = useState<KeyProvider | null | "closed">("closed");
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [pinging, setPinging] = useState<Set<string>>(() => new Set());
  const [syncingModels, setSyncingModels] = useState<Set<string>>(() => new Set());
  const [pings, setPings] = useState<Record<string, ProviderPingResult>>({});
  const [bulkPing, setBulkPing] = useState(false);
  const [dailyLedger, setDailyLedger] = useState<DailyActionLedgerEntry[]>([]);
  const [syncingBrandQuota, setSyncingBrandQuota] = useState(false);
  const [runningBrandCheckin, setRunningBrandCheckin] = useState(false);
  const [syncingCardQuota, setSyncingCardQuota] = useState<Set<string>>(() => new Set());

  // 风控元数据：节点池、绑定关系、强隔离与机器码锁定
  const riskMap = useAccountRiskMap();
  const { proxyNodes, strictIsolation, reload: reloadRiskMeta } = riskMap;

  // 标准化品牌引导条 & 批量导入状态
  const [quickOpen, setQuickOpen] = useState(false);
  const [regionKey, setRegionKey] = useState<string>("cn");
  const [presetId, setPresetId] = useState<string>("deepseek");
  const [quickLines, setQuickLines] = useState("");
  const [quickBusy, setQuickBusy] = useState(false);
  const [syncingLocal, setSyncingLocal] = useState(false);
  const [enablingZenFree, setEnablingZenFree] = useState(false);
  const [poolRisk, setPoolRisk] = useState<RiskPreselectValue>(DEFAULT_RISK_PRESELECT);

  // 豆包探测与内置三模登录（官方隔离窗口 + 直连扫码 + 手机验证码）状态
  const [doubaoProbe, setDoubaoProbe] = useState<DoubaoLocalProbe | null>(null);
  const [probingDoubao, setProbingDoubao] = useState(false);
  const [qrOpen, setQrOpen] = useState(false);
  const [doubaoTab, setDoubaoTab] = useState<DoubaoLoginTab>("webview");
  const [doubaoAutoLaunchNonce, setDoubaoAutoLaunchNonce] = useState(0);
  const [qrName, setQrName] = useState("");
  const [qrBusy, setQrBusy] = useState(false);
  const [qrSession, setQrSession] = useState<DoubaoQrStart | null>(null);
  const [qrStatus, setQrStatus] = useState<string>("idle");
  const [qrMessage, setQrMessage] = useState<string>("");
  const qrSessionRef = useRef<DoubaoQrStart | null>(null);
  qrSessionRef.current = qrSession;

  // 其余内置协议号池：官方隔离窗口 / 原生扫码 / 短信登录抽屉状态
  const [webviewOpen, setWebviewOpen] = useState(false);

  // Loomy 原生微信扫码 + 手机验证码登录状态
  const [loomyTab, setLoomyTab] = useState<LoomyLoginTab>("wechat_qr");
  const [loomyName, setLoomyName] = useState("");
  const [loomyQrBusy, setLoomyQrBusy] = useState(false);
  const [loomyQrSession, setLoomyQrSession] = useState<LoomyWechatQrStart | null>(null);
  const [loomyQrStatus, setLoomyQrStatus] = useState<string>("idle");
  const [loomyQrMessage, setLoomyQrMessage] = useState("");
  const loomyLastErrcodeRef = useRef<number | null>(null);
  const [loomyBindRcode, setLoomyBindRcode] = useState<string | null>(null);
  const [loomyBindNickname, setLoomyBindNickname] = useState<string | null>(null);
  const [loomyBindPhone, setLoomyBindPhone] = useState("");
  const [loomyBindCode, setLoomyBindCode] = useState("");
  const [loomyBindMsgId, setLoomyBindMsgId] = useState<string | null>(null);
  const [loomyBindSending, setLoomyBindSending] = useState(false);
  const [loomyBindVerifying, setLoomyBindVerifying] = useState(false);
  const [loomyBindCooldown, setLoomyBindCooldown] = useState(0);
  const [loomyBindMessage, setLoomyBindMessage] = useState("");
  const [loomyPhone, setLoomyPhone] = useState("");
  const [loomyCode, setLoomyCode] = useState("");
  const [loomyMsgId, setLoomyMsgId] = useState<string | null>(null);
  const [loomySmsSending, setLoomySmsSending] = useState(false);
  const [loomySmsVerifying, setLoomySmsVerifying] = useState(false);
  const [loomySmsCooldown, setLoomySmsCooldown] = useState(0);
  const [loomySmsMessage, setLoomySmsMessage] = useState("");

  // 商汤小浣熊：官方桌面回环授权窗口 + 原生微信扫码登录状态
  const [raccoonTab, setRaccoonTab] = useState<RaccoonLoginTab>("webview");
  const [raccoonName, setRaccoonName] = useState("");
  const [raccoonQrBusy, setRaccoonQrBusy] = useState(false);
  const [raccoonQrSession, setRaccoonQrSession] = useState<RaccoonQrStart | null>(null);
  const [raccoonQrStatus, setRaccoonQrStatus] = useState<string>("idle");
  const [raccoonQrMessage, setRaccoonQrMessage] = useState("");

  // Kimi Code / Qwen Code 原生设备码 OAuth 状态（免装 CLI，支持扫码 + 隔离窗口）
  const [deviceOpen, setDeviceOpen] = useState(false);
  const [deviceName, setDeviceName] = useState("");
  const [deviceBusy, setDeviceBusy] = useState(false);
  const [deviceSession, setDeviceSession] = useState<DeviceOauthSession | null>(null);
  const [deviceStatus, setDeviceStatus] = useState<string>("idle");
  const [deviceMessage, setDeviceMessage] = useState("");
  const deviceSessionRef = useRef<DeviceOauthSession | null>(null);
  deviceSessionRef.current = deviceSession;
  const devicePlatformRef = useRef<DeviceOauthPlatform | null>(null);
  const deviceGenRef = useRef(0);
  const deviceNameRef = useRef(deviceName);
  deviceNameRef.current = deviceName;
  const deviceProxyRef = useRef<string | null>(null);
  const deviceWvSessionRef = useRef<string | null>(null);
  const poolRiskRef = useRef(poolRisk);
  poolRiskRef.current = poolRisk;
  const loomyNameRef = useRef(loomyName);
  loomyNameRef.current = loomyName;
  const raccoonNameRef = useRef(raccoonName);
  raccoonNameRef.current = raccoonName;
  const loomyQrProxyRef = useRef<string | null>(null);
  const loomySmsProxyRef = useRef<string | null>(null);
  const raccoonQrProxyRef = useRef<string | null>(null);

  // 豆包手机验证码登录状态
  const [smsCountryCode, setSmsCountryCode] = useState("+86");
  const [smsPhone, setSmsPhone] = useState("");
  const [smsCode, setSmsCode] = useState("");
  const [smsSessionId, setSmsSessionId] = useState<string | null>(null);
  const [smsSending, setSmsSending] = useState(false);
  const [smsLoggingIn, setSmsLoggingIn] = useState(false);
  const [smsCooldown, setSmsCooldown] = useState(0);
  const [smsMessage, setSmsMessage] = useState("");
  const [smsCaptchaWarn, setSmsCaptchaWarn] = useState(false);

  const cancelActiveQr = useCallback(() => {
    const active = qrSessionRef.current;
    if (active?.sessionId) {
      qrSessionRef.current = null;
      void gateway.cancelDoubaoQrLogin(active.sessionId).catch(() => {});
    }
    setQrSession(null);
    setQrStatus("idle");
  }, []);

  const cancelActiveDeviceOauth = useCallback(() => {
    deviceGenRef.current += 1;
    const active = deviceSessionRef.current;
    const activePlat = devicePlatformRef.current;
    if (active?.sessionId) {
      deviceSessionRef.current = null;
      const cancelCall =
        activePlat === "qwen-code"
          ? gateway.qwencodeOauthCancel(active.sessionId)
          : gateway.kimicodeOauthCancel(active.sessionId);
      void cancelCall.catch(() => {});
    }
    devicePlatformRef.current = null;
    if (deviceWvSessionRef.current) {
      const wvId = deviceWvSessionRef.current;
      deviceWvSessionRef.current = null;
      void gateway.webviewLoginCancel(wvId).catch(() => {});
    }
    deviceProxyRef.current = null;
    setDeviceSession(null);
    setDeviceStatus("idle");
  }, []);

  const resetLoomyQrState = useCallback((opts?: { keepMessage?: boolean }) => {
    setLoomyQrSession(null);
    setLoomyQrStatus("idle");
    if (!opts?.keepMessage) setLoomyQrMessage("");
    loomyLastErrcodeRef.current = null;
    loomyQrProxyRef.current = null;
    setLoomyBindRcode(null);
    setLoomyBindNickname(null);
    setLoomyBindPhone("");
    setLoomyBindCode("");
    setLoomyBindMsgId(null);
    setLoomyBindCooldown(0);
    setLoomyBindMessage("");
  }, []);

  const resetRaccoonQrState = useCallback((opts?: { keepMessage?: boolean }) => {
    setRaccoonQrSession(null);
    setRaccoonQrStatus("idle");
    if (!opts?.keepMessage) setRaccoonQrMessage("");
    raccoonQrProxyRef.current = null;
  }, []);

  // 组件卸载时确保清理残留的豆包扫码与设备码 OAuth 会话
  useEffect(() => () => {
    deviceGenRef.current += 1;
    const active = qrSessionRef.current;
    if (active?.sessionId) {
      void gateway.cancelDoubaoQrLogin(active.sessionId).catch(() => {});
    }
    const deviceActive = deviceSessionRef.current;
    const devicePlat = devicePlatformRef.current;
    if (deviceActive?.sessionId) {
      const cancelCall =
        devicePlat === "qwen-code"
          ? gateway.qwencodeOauthCancel(deviceActive.sessionId)
          : gateway.kimicodeOauthCancel(deviceActive.sessionId);
      void cancelCall.catch(() => {});
    }
    if (deviceWvSessionRef.current) {
      void gateway.webviewLoginCancel(deviceWvSessionRef.current).catch(() => {});
    }
  }, []);

  // 短信验证码重发倒计时（豆包 / Loomy）
  useEffect(() => {
    if (smsCooldown <= 0) return;
    const t = window.setInterval(() => {
      setSmsCooldown((s) => (s <= 1 ? 0 : s - 1));
    }, 1000);
    return () => window.clearInterval(t);
  }, [smsCooldown]);

  useEffect(() => {
    if (loomySmsCooldown <= 0) return;
    const t = window.setInterval(() => {
      setLoomySmsCooldown((s) => (s <= 1 ? 0 : s - 1));
    }, 1000);
    return () => window.clearInterval(t);
  }, [loomySmsCooldown]);

  useEffect(() => {
    if (loomyBindCooldown <= 0) return;
    const t = window.setInterval(() => {
      setLoomyBindCooldown((s) => (s <= 1 ? 0 : s - 1));
    }, 1000);
    return () => window.clearInterval(t);
  }, [loomyBindCooldown]);

  // 代理节点切换时清理已发出的 Loomy 短信会话上下文，防止跨节点校验失效
  const prevProxyNodeIdRef = useRef(poolRisk.proxyNodeId);
  useEffect(() => {
    if (prevProxyNodeIdRef.current !== poolRisk.proxyNodeId) {
      prevProxyNodeIdRef.current = poolRisk.proxyNodeId;
      setLoomyMsgId(null);
      loomySmsProxyRef.current = null;
    }
  }, [poolRisk.proxyNodeId]);

  // 切换品牌时重置筛子与引导面板状态，并清理活跃登录会话
  useEffect(() => {
    setFormat("all");
    setView("all");
    setQuery("");
    setQuickOpen(false);
    setQuickLines("");
    setWebviewOpen(false);
    setRegionKey(channelMeta(category)?.regionOptions?.[0]?.value ?? "cn");
    cancelActiveQr();
    cancelActiveDeviceOauth();
    resetLoomyQrState();
    resetRaccoonQrState();
    setQrOpen(false);
    setDoubaoAutoLaunchNonce(0);
    setDoubaoTab("webview");
    setQrMessage("");
    setDeviceOpen(false);
    setDeviceName("");
    setDeviceMessage("");
    setSmsSessionId(null);
    setSmsCode("");
    setSmsMessage("");
    setSmsCaptchaWarn(false);
    setLoomyTab("wechat_qr");
    setLoomyName("");
    setLoomyPhone("");
    setLoomyCode("");
    setLoomyMsgId(null);
    loomySmsProxyRef.current = null;
    setLoomySmsCooldown(0);
    setLoomySmsMessage("");
    setRaccoonTab("webview");
    setRaccoonName("");
  }, [category, cancelActiveQr, cancelActiveDeviceOauth, resetLoomyQrState, resetRaccoonQrState]);

  const reloadStatus = useCallback(async () => {
    try {
      const next = await gateway.status();
      cachedProviderStatus = next;
      setStatus(next);
    } catch {
      setStatus(null);
    }
  }, []);

  const reloadDailyLedger = useCallback(async () => {
    if (!isQuotaCapable) {
      setDailyLedger([]);
      return;
    }
    try {
      const entries = await gateway.keepaliveDailyLedger(category);
      setDailyLedger(entries);
    } catch {
      // 读取今日账本失败不影响主列表
    }
  }, [isQuotaCapable, category]);

  const reloadClientSurfaces = useCallback(async () => {
    try {
      const surfaces = await providerApi.clientSurfaces();
      if (surfaces && typeof surfaces === "object") {
        cachedClientSurfaces = surfaces;
        setClientSurfaces(surfaces);
      }
    } catch {
      // 旧后端或不支持时静默忽略，不影响主列表渲染
    }
  }, []);

  const load = useCallback(async () => {
    const [p] = await Promise.allSettled([
      keyProviders.list(),
      reloadClientSurfaces(),
      reloadStatus(),
      reloadRiskMeta(),
      reloadDailyLedger(),
    ]);
    if (p.status === "fulfilled") {
      const next = [...p.value];
      cachedProviders = next;
      setList(next);
      setError(null);
    } else {
      setError(p.reason);
      setList((prev) => prev ?? []);
    }
  }, [reloadClientSurfaces, reloadStatus, reloadRiskMeta, reloadDailyLedger]);

  const triggerProviderModelSync = useCallback((providerId: string) => {
    void keyProviders
      .syncModels(providerId)
      .then((res) => {
        setList((prev) => {
          if (!prev) return prev;
          const next = prev.map((item) => (item.id === res.provider.id ? res.provider : item));
          cachedProviders = next;
          return next;
        });
        gatewayChanged();
      })
      .catch(() => {});
  }, []);

  const triggerCatalogRefresh = useCallback(() => {
    void gateway
      .refreshAllCatalogs()
      .then(() => {
        void load();
        gatewayChanged();
      })
      .catch(() => {});
  }, [load]);

  const triggerSilentQuotaSync = useCallback(
    (platform: string, accountId?: string | null) => {
      if (!QUOTA_CAPABLE_POOLS.has(platform as BuiltinPoolCategory)) return;
      void gateway
        .keepaliveRunDailyNow(platform, "credits_sync", accountId ?? null)
        .then(() => {
          void reloadDailyLedger();
          gatewayChanged();
        })
        .catch(() => {});
    },
    [reloadDailyLedger],
  );

  useEffect(() => {
    void load();
  }, [load]);

  useEffect(
    () =>
      onGatewayChanged(() => {
        void reloadStatus();
        void reloadRiskMeta();
        void reloadDailyLedger();
        void reloadClientSurfaces();
      }),
    [reloadStatus, reloadRiskMeta, reloadDailyLedger, reloadClientSurfaces],
  );

  useEffect(() => {
    if (!status?.running) return;
    const t = window.setInterval(() => void reloadStatus(), 5000);
    return () => window.clearInterval(t);
  }, [status?.running, reloadStatus]);

  // Bug Fix #1：按当前内置号池真实通道 ID 读取接力状态（不再全部硬编码 "provider"）
  const laneChannelId = category === "presets" ? "provider" : category;
  const lane = useMemo(() => laneOf(status, laneChannelId), [status, laneChannelId]);
  const stateOf = useCallback(
    (p: KeyProvider): GatewayCandidateState | null =>
      lane.candidates.find((c) => c.label.toLowerCase() === p.name.toLowerCase())?.state ?? null,
    [lane],
  );
  const bucketOf = useCallback(
    (p: KeyProvider) => providerBucket(p, stateOf(p), pings[p.id]),
    [stateOf, pings],
  );

  const providers = useMemo(() => list ?? [], [list]);
  const inCategory = useMemo(
    () => providers.filter((p) => categoryOf(p) === category),
    [providers, category],
  );

  const searched = useMemo(() => inCategory.filter((p) => providerMatches(p, query)), [inCategory, query]);
  const formatted = useMemo(
    () => (format === "all" ? searched : searched.filter((p) => p.apiFormat === format)),
    [searched, format],
  );
  const shown = useMemo(
    () => (view === "all" ? formatted : formatted.filter((p) => bucketOf(p) === view)),
    [formatted, view, bucketOf],
  );

  const statusItems = useMemo(() => {
    const by: Record<ProviderBucket, number> = { ok: 0, attention: 0, paused: 0 };
    for (const p of formatted) by[bucketOf(p)] += 1;
    const items: StatusPillItem<View>[] = [{ value: "all", label: "全部", count: formatted.length }];
    if (by.ok || view === "ok") items.push({ value: "ok", label: "可用", count: by.ok, dot: "long_lived" });
    if (by.attention || view === "attention") {
      items.push({
        value: "attention",
        label: "需要处理",
        count: by.attention,
        dot: "dead",
        title: "开着却出不了流量：直连测试没通，或网关正因报错晾着它",
      });
    }
    if (by.paused || view === "paused") {
      items.push({
        value: "paused",
        label: "已暂停",
        count: by.paused,
        icon: "power",
        title: "暂停的号源留在库里，但不接请求",
      });
    }
    return items;
  }, [formatted, view, bucketOf]);

  const formats = useMemo(
    () => FORMAT_ORDER.filter((f) => inCategory.some((p) => p.apiFormat === f)),
    [inCategory],
  );
  const formatOptions = useMemo(() => {
    const pool = view === "all" ? searched : searched.filter((p) => bucketOf(p) === view);
    const shownFormats = format === "all" || formats.includes(format) ? formats : [...formats, format];
    return [
      { value: "all" as FormatFilter, label: "全部格式", meta: pool.length },
      ...shownFormats.map((f) => ({
        value: f as FormatFilter,
        label: formatLabel(f),
        meta: pool.filter((p) => p.apiFormat === f).length,
      })),
    ];
  }, [searched, view, bucketOf, formats, format]);

  const selected = useMemo(() => providers.find((p) => p.id === selectedId) ?? null, [providers, selectedId]);
  const dailyFor = useCallback(
    (
      p: KeyProvider,
    ): {
      todayEntries: DailyActionLedgerEntry[];
      recentEntries: DailyActionLedgerEntry[];
      latestBalance: string | null;
      latestSummary: string | null;
    } => {
      if (!isQuotaCapable || dailyLedger.length === 0) {
        return { todayEntries: [], recentEntries: [], latestBalance: null, latestSummary: null };
      }
      const pid = p.id.trim().toLowerCase();
      const pname = p.name.trim().toLowerCase();
      const today = todayLocalDate();
      const matched = dailyLedger.filter((e) => {
        const eid = e.accountId.trim().toLowerCase();
        const elabel = e.accountLabel.trim().toLowerCase();
        return eid === pid || eid === pname || elabel === pname;
      });
      const todayEntries = matched.filter((e) => e.lastDate === today);
      const recentEntries = todayEntries.length > 0 ? todayEntries : matched.slice(0, 4);
      const latestBalance =
        todayEntries.map(entryBalanceOf).find((v): v is string => Boolean(v)) ??
        matched.map(entryBalanceOf).find((v): v is string => Boolean(v)) ??
        null;
      const latestSummary =
        todayEntries.find((e) => e.summary?.trim())?.summary?.trim() ??
        matched.find((e) => e.summary?.trim())?.summary?.trim() ??
        null;
      return { todayEntries, recentEntries, latestBalance, latestSummary };
    },
    [isQuotaCapable, dailyLedger],
  );
  const selectedDaily = useMemo(
    () =>
      selected
        ? dailyFor(selected)
        : { todayEntries: [], recentEntries: [], latestBalance: null, latestSummary: null },
    [selected, dailyFor],
  );
  const enabledInCategoryCount = useMemo(
    () => inCategory.filter((p) => p.enabled).length,
    [inCategory],
  );
  const pingTargets = useMemo(() => shown.filter((p) => p.enabled), [shown]);
  const currentPreset = useMemo(
    () => BATCH_API_PRESETS.find((p) => p.id === presetId) ?? BATCH_API_PRESETS[0]!,
    [presetId],
  );
  const currentPresetLabel = currentPreset.batch.label ?? currentPreset.label;

  const refreshDoubaoProbe = useCallback(async () => {
    setProbingDoubao(true);
    try {
      const res = await gateway.probeLocalDoubao();
      setDoubaoProbe(res);
    } catch (err) {
      setDoubaoProbe({
        present: false,
        appVersion: null,
        cookiesPath: null,
        cookieCount: 0,
        message: errorText(err),
      });
    } finally {
      setProbingDoubao(false);
    }
  }, []);

  useEffect(() => {
    if (category === "doubao") {
      void refreshDoubaoProbe();
    }
  }, [category, refreshDoubaoProbe]);

  const startDoubaoQr = useCallback(
    async (overrideName?: string, overrideNodeId?: string) => {
      // 若已有进行中的扫码会话，先取消清理旧会话
      if (qrSessionRef.current?.sessionId) {
        const oldSid = qrSessionRef.current.sessionId;
        qrSessionRef.current = null;
        void gateway.cancelDoubaoQrLogin(oldSid).catch(() => {});
      }
      setQrOpen(true);
      setQrBusy(true);
      setQrStatus("loading");
      setQrMessage("正在向豆包官方申请登录二维码…");
      try {
        const chosenNode = overrideNodeId !== undefined ? overrideNodeId : poolRisk.proxyNodeId;
        const res = await gateway.startDoubaoQrLogin(overrideName ?? qrName, chosenNode || undefined);
        setQrSession(res);
        setQrStatus("new");
        setQrMessage(
          chosenNode
            ? "请使用手机「豆包」或「抖音」App 扫码（确认后将自动绑定所选专属代理节点）"
            : "请使用手机「豆包」或「抖音」App 扫描下方二维码",
        );
      } catch (err) {
        setQrSession(null);
        setQrStatus("error");
        const detail = errorText(err);
        setQrMessage(detail);
        toast.error("获取豆包登录二维码失败", { detail });
      } finally {
        setQrBusy(false);
      }
    },
    [qrName, poolRisk.proxyNodeId],
  );

  async function sendDoubaoSms() {
    const phone = smsPhone.trim();
    if (!phone) {
      toast.error("请输入手机号");
      return;
    }
    setSmsSending(true);
    setSmsCaptchaWarn(false);
    setSmsMessage("");
    try {
      const res = await gateway.sendDoubaoSmsCode({
        phone,
        countryCode: smsCountryCode.trim() || "+86",
        accountName: qrName.trim() || null,
        proxyNodeId: poolRisk.proxyNodeId.trim() || null,
      });
      setSmsSessionId(res.sessionId);
      setSmsMessage(res.message);
      setSmsCaptchaWarn(Boolean(res.captchaRequired));
      if (res.captchaRequired) {
        toast.error("豆包触发图形/滑块风控验证", {
          detail: res.message || "建议切换至「扫码登录」或更换纯净住宅代理节点重试。",
        });
      } else {
        setSmsCooldown(60);
        toast.ok(res.message || "短信验证码已发送，请注意查收");
      }
    } catch (err) {
      const detail = errorText(err);
      setSmsMessage(detail);
      toast.error("发送豆包短信验证码失败", { detail });
    } finally {
      setSmsSending(false);
    }
  }

  async function submitDoubaoSmsLogin() {
    if (!smsSessionId) {
      toast.error("请先点击发送短信验证码");
      return;
    }
    const code = smsCode.trim();
    if (!code) {
      toast.error("请输入短信验证码");
      return;
    }
    setSmsLoggingIn(true);
    try {
      const res = await gateway.completeDoubaoSmsLogin({
        sessionId: smsSessionId,
        code,
        autoPinMachineId: poolRisk.autoPinMachineId,
      });
      setSmsSessionId(null);
      setSmsCode("");
      setSmsPhone("");
      setQrName("");
      setSmsMessage("");
      setSmsCaptchaWarn(false);
      setSmsCooldown(0);
      await load();
      accountsChanged();
      gatewayChanged();
      triggerProviderModelSync(res.provider.id);
      triggerSilentQuotaSync("doubao", res.provider.id);
      toast.ok(res.message || `已通过手机验证码导入豆包账号「${res.provider.name}」`);
    } catch (err) {
      const detail = errorText(err);
      setSmsMessage(detail);
      toast.error("豆包手机验证码登录失败", { detail });
    } finally {
      setSmsLoggingIn(false);
    }
  }

  useEffect(() => {
    if (!qrOpen || doubaoTab !== "qr" || !qrSession || (qrStatus !== "new" && qrStatus !== "scanned")) return;
    let alive = true;
    let timerId: number | null = null;
    const sid = qrSession.sessionId;

    const pollOnce = async () => {
      try {
        const res = await gateway.pollDoubaoQrLogin(sid);
        if (!alive) return;
        setQrStatus(res.status);
        setQrMessage(res.message);
        if (res.status === "confirmed") {
          qrSessionRef.current = null;
          setQrSession(null);
          setQrName("");
          const risk = poolRiskRef.current;
          if (res.provider && (risk.proxyNodeId || risk.autoPinMachineId)) {
            await applyIsolationBatch(
              "doubao",
              [{ id: res.provider.id, label: res.provider.name }],
              risk,
            ).catch(() => {});
          }
          await load();
          accountsChanged();
          gatewayChanged();
          if (res.provider?.id) {
            triggerProviderModelSync(res.provider.id);
            triggerSilentQuotaSync("doubao", res.provider.id);
          } else {
            triggerCatalogRefresh();
            triggerSilentQuotaSync("doubao");
          }
          toast.ok(res.message || "扫码登录成功，已导入豆包账号");
          return;
        }
        if (res.status === "risk_blocked" || res.message.includes("2046")) {
          qrSessionRef.current = null;
          setQrSession(null);
          setQrStatus("risk_blocked");
          return;
        }
        if (res.status === "expired" || res.status === "error") {
          qrSessionRef.current = null;
          setQrSession(null);
          return;
        }
      } catch (err) {
        if (!alive) return;
        const detail = errorText(err);
        setQrStatus(detail.includes("2046") ? "risk_blocked" : "error");
        setQrMessage(detail);
        qrSessionRef.current = null;
        setQrSession(null);
        return;
      }
      if (alive) {
        timerId = window.setTimeout(() => void pollOnce(), 2000);
      }
    };

    timerId = window.setTimeout(() => void pollOnce(), 2000);
    return () => {
      alive = false;
      if (timerId !== null) window.clearTimeout(timerId);
    };
  }, [qrOpen, doubaoTab, qrSession, qrStatus, load, triggerProviderModelSync, triggerCatalogRefresh, triggerSilentQuotaSync]);

  // Kimi Code / Qwen Code 设备码发起与自动轮询（串行 setTimeout + Ref，输入备注不重置定时器、慢代理不叠发）
  async function startDeviceOauth() {
    if (!isDeviceOauthPool) return;
    const targetPlatform: DeviceOauthPlatform = isQwenCode ? "qwen-code" : "kimicode";
    const targetLabel = targetPlatform === "qwen-code" ? "Qwen Code" : "Kimi Code";
    cancelActiveDeviceOauth();
    const gen = deviceGenRef.current;
    setDeviceBusy(true);
    setDeviceStatus("loading");
    setDeviceMessage(`正在向 ${targetLabel} 官方申请设备授权码…`);
    try {
      const chosenNode = poolRiskRef.current.proxyNodeId.trim() || null;
      const started =
        targetPlatform === "qwen-code"
          ? await gateway.qwencodeOauthStart(chosenNode)
          : await gateway.kimicodeOauthStart(regionKey, chosenNode);
      if (deviceGenRef.current !== gen) {
        const cancelCall =
          targetPlatform === "qwen-code"
            ? gateway.qwencodeOauthCancel(started.sessionId)
            : gateway.kimicodeOauthCancel(started.sessionId);
        void cancelCall.catch(() => {});
        return;
      }
      devicePlatformRef.current = targetPlatform;
      deviceProxyRef.current = chosenNode;
      setDeviceSession(started);
      deviceSessionRef.current = started;
      setDeviceStatus("pending");
      setDeviceMessage(`请使用手机扫码或在隔离窗口 / 无痕浏览器确认授权，完成后将自动写入 ${targetLabel} 号池。`);
    } catch (err) {
      if (deviceGenRef.current !== gen) return;
      const detail = errorText(err);
      devicePlatformRef.current = null;
      deviceProxyRef.current = null;
      setDeviceStatus("error");
      setDeviceMessage(detail);
      toast.error(`发起 ${targetLabel} 设备码授权失败`, { detail });
    } finally {
      if (deviceGenRef.current === gen) setDeviceBusy(false);
    }
  }

  async function openDeviceInWebview() {
    if (!deviceSession) return;
    const gen = deviceGenRef.current;
    const targetPlatform: DeviceOauthPlatform = devicePlatformRef.current ?? (isQwenCode ? "qwen-code" : "kimicode");
    const targetLabel = targetPlatform === "qwen-code" ? "Qwen Code" : "Kimi Code";
    try {
      if (deviceWvSessionRef.current) {
        const prevWvId = deviceWvSessionRef.current;
        deviceWvSessionRef.current = null;
        await gateway.webviewLoginCancel(prevWvId).catch(() => {});
        if (deviceGenRef.current !== gen) return;
      }
      const wv = await gateway.webviewLoginStart({
        platform: targetPlatform,
        authorizeUrl: deviceSession.verificationUriComplete,
        proxyNodeId: deviceProxyRef.current ?? (poolRiskRef.current.proxyNodeId.trim() || null),
        autoPinMachineId: poolRiskRef.current.autoPinMachineId,
        oauthSessionId: deviceSession.sessionId,
      });
      if (deviceGenRef.current !== gen) {
        void gateway.webviewLoginCancel(wv.sessionId).catch(() => {});
        return;
      }
      deviceWvSessionRef.current = wv.sessionId;
    } catch (err) {
      if (deviceGenRef.current !== gen) return;
      toast.error(`打开 ${targetLabel} 隔离窗口失败`, { detail: errorText(err) });
    }
  }

  useEffect(() => {
    if (!deviceOpen || !deviceSession?.sessionId) return;
    let alive = true;
    let timerId: number | null = null;
    const sid = deviceSession.sessionId;
    const activePlat: DeviceOauthPlatform = devicePlatformRef.current ?? "kimicode";
    const activeLabel = activePlat === "qwen-code" ? "Qwen Code" : "Kimi Code";
    let delaySecs = Math.max(2, deviceSession.interval || 5);

    const pollOnce = async () => {
      try {
        const pollInput = {
          sessionId: sid,
          accountName: deviceNameRef.current.trim() || null,
          proxyNodeId: deviceProxyRef.current ?? (poolRiskRef.current.proxyNodeId.trim() || null),
          autoPinMachineId: poolRiskRef.current.autoPinMachineId,
        };
        const res =
          activePlat === "qwen-code"
            ? await gateway.qwencodeOauthPoll(pollInput)
            : await gateway.kimicodeOauthPoll(pollInput);
        if (!alive) return;
        if (res.interval && res.interval > delaySecs) {
          delaySecs = res.interval;
        }
        if (res.message) setDeviceMessage(res.message);
        if (res.status === "completed") {
          deviceSessionRef.current = null;
          devicePlatformRef.current = null;
          deviceProxyRef.current = null;
          setDeviceSession(null);
          setDeviceStatus("completed");
          setDeviceMessage("");
          setDeviceName("");
          if (deviceWvSessionRef.current) {
            const wvId = deviceWvSessionRef.current;
            deviceWvSessionRef.current = null;
            void gateway.webviewLoginCancel(wvId).catch(() => {});
          }
          await load();
          accountsChanged();
          gatewayChanged();
          const syncedId = res.provider?.id ?? res.providerId;
          if (syncedId) {
            triggerProviderModelSync(syncedId);
            triggerSilentQuotaSync(activePlat, syncedId);
          } else {
            triggerCatalogRefresh();
            triggerSilentQuotaSync(activePlat);
          }
          toast.ok(
            res.name
              ? `已通过设备码授权导入 ${activeLabel} 账号「${res.name}」`
              : res.message || `${activeLabel} 设备码授权成功，已入池`,
          );
          setDeviceOpen(false);
          return;
        }
        if (res.status === "expired" || res.status === "error") {
          deviceSessionRef.current = null;
          devicePlatformRef.current = null;
          deviceProxyRef.current = null;
          setDeviceSession(null);
          setDeviceStatus(res.status);
          return;
        }
      } catch (err) {
        if (!alive) return;
        deviceSessionRef.current = null;
        devicePlatformRef.current = null;
        deviceProxyRef.current = null;
        setDeviceStatus("error");
        setDeviceMessage(errorText(err));
        setDeviceSession(null);
        return;
      }
      if (alive) {
        timerId = window.setTimeout(() => void pollOnce(), delaySecs * 1000);
      }
    };

    timerId = window.setTimeout(() => void pollOnce(), delaySecs * 1000);
    return () => {
      alive = false;
      if (timerId !== null) window.clearTimeout(timerId);
    };
  }, [deviceOpen, deviceSession?.sessionId, deviceSession?.interval, load, triggerProviderModelSync, triggerCatalogRefresh, triggerSilentQuotaSync]);

  // ── Loomy 原生微信扫码 & 手机验证码登录 ───────────────────────────────────
  const startLoomyWechatQr = useCallback(
    async (overrideNodeId?: string) => {
      setLoomyQrBusy(true);
      setLoomyQrStatus("loading");
      setLoomyQrMessage("正在申请 Loomy 微信登录二维码…");
      loomyLastErrcodeRef.current = null;
      setLoomyBindRcode(null);
      setLoomyBindNickname(null);
      setLoomyBindMsgId(null);
      setLoomyBindCode("");
      setLoomyBindMessage("");
      try {
        const chosenNode = (overrideNodeId !== undefined ? overrideNodeId : poolRiskRef.current.proxyNodeId).trim() || null;
        const res = await providerApi.loomyWechatQrStart(chosenNode);
        loomyQrProxyRef.current = res.proxyNodeId ?? chosenNode;
        setLoomyQrSession(res);
        setLoomyQrStatus("waiting");
        setLoomyQrMessage(
          loomyQrProxyRef.current
            ? "请使用手机微信扫描下方二维码确认登录（确认后自动绑定所选代理节点并锁定机码）"
            : "请使用手机微信扫描下方二维码并在手机上确认授权",
        );
      } catch (err) {
        const detail = errorText(err);
        loomyQrProxyRef.current = null;
        setLoomyQrSession(null);
        setLoomyQrStatus("error");
        setLoomyQrMessage(detail);
        toast.error("获取 Loomy 微信登录二维码失败", { detail });
      } finally {
        setLoomyQrBusy(false);
      }
    },
    [],
  );

  useEffect(() => {
    if (
      category !== "loomy" ||
      !webviewOpen ||
      loomyTab !== "wechat_qr" ||
      !loomyQrSession?.uuid
    ) {
      return;
    }
    let alive = true;
    let timerId: number | null = null;
    let consecutiveErrors = 0;
    const uuid = loomyQrSession.uuid;

    const pollOnce = async () => {
      try {
        const res = await providerApi.loomyWechatQrPoll({
          uuid,
          lastErrcode: loomyLastErrcodeRef.current,
          accountName: loomyNameRef.current.trim() || null,
          proxyNodeId: loomyQrProxyRef.current ?? (poolRiskRef.current.proxyNodeId.trim() || null),
          autoPinMachineId: poolRiskRef.current.autoPinMachineId,
        });
        if (!alive) return;
        consecutiveErrors = 0;
        if (res.errcode != null) loomyLastErrcodeRef.current = res.errcode;
        setLoomyQrStatus(res.status);
        if (res.message) setLoomyQrMessage(res.message);

        if (res.status === "confirmed" || res.status === "completed") {
          resetLoomyQrState();
          setLoomyName("");
          const savedId = res.saved?.providerId ?? res.providerId ?? null;
          const savedName = res.saved?.name ?? res.name ?? null;
          await load();
          accountsChanged();
          gatewayChanged();
          if (savedId) {
            triggerProviderModelSync(savedId);
            triggerSilentQuotaSync("loomy", savedId);
          } else {
            triggerCatalogRefresh();
            triggerSilentQuotaSync("loomy");
          }
          toast.ok(
            savedName
              ? `已通过微信扫码导入 Loomy 账号「${savedName}」`
              : res.message || "Loomy 微信扫码登录成功，已入池",
          );
          setWebviewOpen(false);
          return;
        }
        if (res.status === "need_phone") {
          setLoomyQrSession(null);
          loomyLastErrcodeRef.current = null;
          if (res.rcode) {
            // 保留 loomyQrProxyRef，便于绑定验证码与校验走同一出口节点
            setLoomyBindRcode(res.rcode);
            setLoomyBindNickname(res.nickname ?? null);
            setLoomyBindMsgId(null);
            setLoomyBindCode("");
            setLoomyBindMessage("");
            setLoomyQrMessage(
              res.message || "微信扫码已确认，该微信首次登录需绑定手机号，请在下方完成验证入池。",
            );
            toast.info("该微信需首次绑定手机号，请在下方输入手机号完成绑定");
          } else {
            setLoomyBindRcode(null);
            loomyQrProxyRef.current = null;
            setLoomyQrMessage(
              res.message || "该微信尚未绑定手机号，请切换到「手机验证码登录」完成首次绑定入池。",
            );
            toast.info("该微信尚未绑定手机号，请改用「手机验证码登录」");
          }
          return;
        }
        if (
          res.status === "expired" ||
          res.status === "error" ||
          res.status === "cancelled" ||
          res.status === "canceled"
        ) {
          setLoomyQrSession(null);
          loomyLastErrcodeRef.current = null;
          loomyQrProxyRef.current = null;
          return;
        }
      } catch (err) {
        if (!alive) return;
        consecutiveErrors += 1;
        if (consecutiveErrors <= 3) {
          setLoomyQrMessage(`网络波动，正在自动重试（${consecutiveErrors}/3）…`);
          timerId = window.setTimeout(() => void pollOnce(), 2000);
          return;
        }
        const detail = errorText(err);
        setLoomyQrStatus("error");
        setLoomyQrMessage(detail);
        setLoomyQrSession(null);
        loomyLastErrcodeRef.current = null;
        loomyQrProxyRef.current = null;
        return;
      }
      if (alive) {
        timerId = window.setTimeout(() => void pollOnce(), 2000);
      }
    };

    timerId = window.setTimeout(() => void pollOnce(), 1500);
    return () => {
      alive = false;
      if (timerId !== null) window.clearTimeout(timerId);
    };
  }, [
    category,
    webviewOpen,
    loomyTab,
    loomyQrSession?.uuid,
    resetLoomyQrState,
    load,
    triggerProviderModelSync,
    triggerCatalogRefresh,
    triggerSilentQuotaSync,
  ]);

  async function sendLoomyWechatBindSms() {
    if (!loomyBindRcode) {
      toast.error("微信绑定凭据已失效，请重新扫码");
      return;
    }
    const phone = loomyBindPhone.trim();
    if (!phone) {
      toast.error("请输入手机号");
      return;
    }
    setLoomyBindSending(true);
    setLoomyBindMessage("");
    try {
      const chosenNode = loomyQrProxyRef.current ?? (poolRiskRef.current.proxyNodeId.trim() || null);
      const res = await providerApi.loomyWechatBindSend({
        rcode: loomyBindRcode,
        phone,
        proxyNodeId: chosenNode,
      });
      loomyQrProxyRef.current = res.proxyNodeId ?? chosenNode;
      setLoomyBindMsgId(res.msgid);
      setLoomyBindCooldown(60);
      setLoomyBindMessage("绑定验证码已发送，请输入收到的短信验证码完成微信绑定入池。");
      toast.ok("Loomy 微信绑定验证码已发送");
    } catch (err) {
      const detail = errorText(err);
      setLoomyBindMessage(detail);
      toast.error("发送微信绑定验证码失败", { detail });
    } finally {
      setLoomyBindSending(false);
    }
  }

  async function submitLoomyWechatBindVerify() {
    if (!loomyBindRcode || !loomyBindMsgId) {
      toast.error("请先点击发送绑定验证码");
      return;
    }
    const phone = loomyBindPhone.trim();
    const code = loomyBindCode.trim();
    if (!phone || !code) {
      toast.error("请输入手机号与短信验证码");
      return;
    }
    setLoomyBindVerifying(true);
    try {
      const res = await providerApi.loomyWechatBindVerify({
        rcode: loomyBindRcode,
        phone,
        code,
        msgid: loomyBindMsgId,
        accountName: loomyName.trim() || null,
        proxyNodeId: loomyQrProxyRef.current ?? (poolRiskRef.current.proxyNodeId.trim() || null),
        autoPinMachineId: poolRiskRef.current.autoPinMachineId,
      });
      resetLoomyQrState();
      setLoomyName("");
      await load();
      accountsChanged();
      gatewayChanged();
      if (res.providerId) {
        triggerProviderModelSync(res.providerId);
        triggerSilentQuotaSync("loomy", res.providerId);
      } else {
        triggerCatalogRefresh();
        triggerSilentQuotaSync("loomy");
      }
      toast.ok(`已完成微信绑定并导入 Loomy 账号「${res.name}」`);
      setWebviewOpen(false);
    } catch (err) {
      const detail = errorText(err);
      setLoomyBindMessage(detail);
      toast.error("Loomy 微信绑定入池失败", { detail });
    } finally {
      setLoomyBindVerifying(false);
    }
  }

  async function sendLoomySms() {
    const phone = loomyPhone.trim();
    if (!phone) {
      toast.error("请输入手机号");
      return;
    }
    setLoomySmsSending(true);
    setLoomySmsMessage("");
    try {
      const chosenNode = poolRiskRef.current.proxyNodeId.trim() || null;
      const res = await providerApi.loomySmsSend(phone, chosenNode);
      loomySmsProxyRef.current = res.proxyNodeId ?? chosenNode;
      setLoomyMsgId(res.msgid);
      setLoomySmsCooldown(60);
      setLoomySmsMessage("短信验证码已发送，请输入收到的验证码完成登录。");
      toast.ok("Loomy 短信验证码已发送");
    } catch (err) {
      const detail = errorText(err);
      setLoomySmsMessage(detail);
      toast.error("发送 Loomy 短信验证码失败", { detail });
    } finally {
      setLoomySmsSending(false);
    }
  }

  async function submitLoomySmsVerify() {
    if (!loomyMsgId) {
      toast.error("请先发送短信验证码");
      return;
    }
    const phone = loomyPhone.trim();
    const code = loomyCode.trim();
    if (!phone || !code) {
      toast.error("请输入手机号与短信验证码");
      return;
    }
    setLoomySmsVerifying(true);
    try {
      const res = await providerApi.loomySmsVerify({
        phone,
        code,
        msgid: loomyMsgId,
        accountName: loomyName.trim() || null,
        proxyNodeId: loomySmsProxyRef.current ?? (poolRiskRef.current.proxyNodeId.trim() || null),
        autoPinMachineId: poolRiskRef.current.autoPinMachineId,
      });
      loomySmsProxyRef.current = null;
      setLoomyMsgId(null);
      setLoomyCode("");
      setLoomyPhone("");
      setLoomyName("");
      setLoomySmsCooldown(0);
      setLoomySmsMessage("");
      await load();
      accountsChanged();
      gatewayChanged();
      if (res.providerId) {
        triggerProviderModelSync(res.providerId);
        triggerSilentQuotaSync("loomy", res.providerId);
      } else {
        triggerCatalogRefresh();
        triggerSilentQuotaSync("loomy");
      }
      toast.ok(`已通过手机验证码导入 Loomy 账号「${res.name}」`);
      setWebviewOpen(false);
    } catch (err) {
      const detail = errorText(err);
      setLoomySmsMessage(detail);
      toast.error("Loomy 手机验证码登录失败", { detail });
    } finally {
      setLoomySmsVerifying(false);
    }
  }

  // ── 商汤小浣熊原生微信扫码登录 ─────────────────────────────────────────────
  const startRaccoonQr = useCallback(
    async (overrideNodeId?: string) => {
      setRaccoonQrBusy(true);
      setRaccoonQrStatus("loading");
      setRaccoonQrMessage("正在申请商汤小浣熊微信登录二维码…");
      try {
        const chosenNode = (overrideNodeId !== undefined ? overrideNodeId : poolRiskRef.current.proxyNodeId).trim() || null;
        const res = await providerApi.raccoonQrStart(chosenNode);
        raccoonQrProxyRef.current = res.proxyNodeId ?? chosenNode;
        setRaccoonQrSession(res);
        setRaccoonQrStatus("waiting");
        setRaccoonQrMessage(
          raccoonQrProxyRef.current
            ? "请使用手机微信扫描下方二维码确认登录（确认后自动绑定所选代理节点并锁定机码）"
            : "请使用手机微信扫描下方二维码确认授权",
        );
      } catch (err) {
        const detail = errorText(err);
        raccoonQrProxyRef.current = null;
        setRaccoonQrSession(null);
        setRaccoonQrStatus("error");
        setRaccoonQrMessage(detail);
        toast.error("获取商汤小浣熊登录二维码失败", { detail });
      } finally {
        setRaccoonQrBusy(false);
      }
    },
    [],
  );

  useEffect(() => {
    if (
      category !== "raccoon" ||
      !webviewOpen ||
      raccoonTab !== "wechat_qr" ||
      !raccoonQrSession?.code
    ) {
      return;
    }
    let alive = true;
    let timerId: number | null = null;
    let consecutiveErrors = 0;
    const code = raccoonQrSession.code;

    const pollOnce = async () => {
      try {
        const res = await providerApi.raccoonQrPoll({
          code,
          accountName: raccoonNameRef.current.trim() || null,
          proxyNodeId: raccoonQrProxyRef.current ?? (poolRiskRef.current.proxyNodeId.trim() || null),
          autoPinMachineId: poolRiskRef.current.autoPinMachineId,
        });
        if (!alive) return;
        consecutiveErrors = 0;
        setRaccoonQrStatus(res.status);
        if (res.message) setRaccoonQrMessage(res.message);

        if (res.status === "success" || res.status === "confirmed" || res.status === "completed") {
          resetRaccoonQrState();
          setRaccoonName("");
          const savedId = res.saved?.providerId ?? res.providerId ?? null;
          const savedName = res.saved?.name ?? res.name ?? null;
          await load();
          accountsChanged();
          gatewayChanged();
          if (savedId) {
            triggerProviderModelSync(savedId);
            triggerSilentQuotaSync("raccoon", savedId);
          } else {
            triggerCatalogRefresh();
            triggerSilentQuotaSync("raccoon");
          }
          toast.ok(
            savedName
              ? `已通过微信扫码导入商汤小浣熊账号「${savedName}」`
              : res.message || "商汤小浣熊微信扫码登录成功，已入池",
          );
          setWebviewOpen(false);
          return;
        }
        if (
          res.status === "expired" ||
          res.status === "error" ||
          res.status === "canceled" ||
          res.status === "cancelled"
        ) {
          setRaccoonQrSession(null);
          raccoonQrProxyRef.current = null;
          return;
        }
      } catch (err) {
        if (!alive) return;
        consecutiveErrors += 1;
        if (consecutiveErrors <= 3) {
          setRaccoonQrMessage(`网络波动，正在自动重试（${consecutiveErrors}/3）…`);
          timerId = window.setTimeout(() => void pollOnce(), 2000);
          return;
        }
        const detail = errorText(err);
        setRaccoonQrStatus("error");
        setRaccoonQrMessage(detail);
        setRaccoonQrSession(null);
        raccoonQrProxyRef.current = null;
        return;
      }
      if (alive) {
        timerId = window.setTimeout(() => void pollOnce(), 2000);
      }
    };

    timerId = window.setTimeout(() => void pollOnce(), 1500);
    return () => {
      alive = false;
      if (timerId !== null) window.clearTimeout(timerId);
    };
  }, [
    category,
    webviewOpen,
    raccoonTab,
    raccoonQrSession?.code,
    resetRaccoonQrState,
    load,
    triggerProviderModelSync,
    triggerCatalogRefresh,
    triggerSilentQuotaSync,
  ]);

  const handleDoubaoWebviewSuccess = useCallback(
    async (st: WebviewLoginStatusView) => {
      setQrName("");
      await load();
      accountsChanged();
      gatewayChanged();
      void refreshDoubaoProbe();
      if (st.accountId) {
        triggerProviderModelSync(st.accountId);
      } else {
        triggerCatalogRefresh();
      }
      toast.ok(
        st.accountName
          ? `已通过隔离窗口导入豆包账号「${st.accountName}」`
          : st.message || "豆包隔离窗口登录成功，已入池",
      );
      setDoubaoAutoLaunchNonce(0);
      setQrOpen(false);
    },
    [load, refreshDoubaoProbe, triggerProviderModelSync, triggerCatalogRefresh],
  );

  const handlePoolWebviewSuccess = useCallback(
    async (st: WebviewLoginStatusView) => {
      setLoomyName("");
      setRaccoonName("");
      resetLoomyQrState();
      resetRaccoonQrState();
      await load();
      accountsChanged();
      gatewayChanged();
      if (st.accountId) {
        triggerProviderModelSync(st.accountId);
      } else {
        triggerCatalogRefresh();
      }
      toast.ok(
        st.accountName
          ? `已通过隔离窗口导入 ${brandTitleOf(category)} 账号「${st.accountName}」`
          : st.message || `${brandTitleOf(category)} 隔离窗口登录成功，已入池`,
      );
      setWebviewOpen(false);
    },
    [category, load, resetLoomyQrState, resetRaccoonQrState, triggerProviderModelSync, triggerCatalogRefresh],
  );

  function switchDoubaoToWebviewAndLaunch() {
    cancelActiveQr();
    setDoubaoTab("webview");
    setDoubaoAutoLaunchNonce((n) => n + 1);
  }

  async function syncLocalClient() {
    if (!isBuiltinPool) return;
    setSyncingLocal(true);
    try {
      const out = await gateway.localClientImport(category, {
        proxyNodeId: poolRisk.proxyNodeId.trim() || null,
        autoPinMachineId: poolRisk.autoPinMachineId,
      });
      await load();
      accountsChanged();
      gatewayChanged();
      if (out.imported > 0) {
        triggerCatalogRefresh();
        triggerSilentQuotaSync(category);
      }
      if (category === "doubao") void refreshDoubaoProbe();
      toast.ok(out.message || `已同步本机 ${brandTitleOf(category)} 客户端`);
    } catch (err) {
      toast.error(`同步本机 ${brandTitleOf(category)} 客户端失败`, { detail: errorText(err) });
    } finally {
      setSyncingLocal(false);
    }
  }

  async function enableZenFreePool() {
    setEnablingZenFree(true);
    try {
      const saved = await gateway.opencodeZenEnableFree();
      await load();
      accountsChanged();
      gatewayChanged();
      triggerCatalogRefresh();
      toast.ok(`已启用 ${saved.name || "OpenCode Zen 免费公共池"}`, {
        detail: saved.models.length ? `已就绪 ${saved.models.length} 个模型（含免费编程模型）` : undefined,
      });
    } catch (err) {
      toast.error("启用 Zen 免费公共池失败", { detail: errorText(err) });
    } finally {
      setEnablingZenFree(false);
    }
  }

  async function submitQuickImport() {
    const raw = quickLines.trim();
    if (!raw) {
      toast.error("请先粘贴至少一行凭证");
      return;
    }
    setQuickBusy(true);
    try {
      let res;
      let label = "";
      if (isBuiltinPool) {
        const chosenRegion = regionOptions?.find((r) => r.value === regionKey) ?? regionOptions?.[0];
        const title = brandTitleOf(category);
        label = chosenRegion ? `${title}（${chosenRegion.label}）` : title;
        res = await gateway.poolBuiltinBatchImport(category, raw, chosenRegion?.baseUrl, undefined, {
          proxyNodeId: poolRisk.proxyNodeId.trim() || null,
          autoPinMachineId: poolRisk.autoPinMachineId,
        });
      } else {
        label = currentPresetLabel;
        const beforeIds = new Set(providers.map((p) => p.id));
        res = await gateway.batchImportPresetPool(presetId, raw);
        if (res.imported > 0 && (poolRisk.proxyNodeId || poolRisk.autoPinMachineId)) {
          const afterList = await keyProviders.list().catch(() => [] as KeyProvider[]);
          const added = afterList
            .filter((p) => !beforeIds.has(p.id))
            .map((p) => ({ id: p.id, label: p.name }));
          if (added.length > 0) {
            await applyIsolationBatch("provider", added, poolRisk).catch(() => {});
          }
        }
      }

      if (res.imported > 0) {
        setQuickLines("");
        await load();
        accountsChanged();
        gatewayChanged();
        triggerCatalogRefresh();
        if (isBuiltinPool) {
          triggerSilentQuotaSync(category);
        }
        toast.ok(`${label} 已批量导入 ${res.imported} 个号源${res.skipped > 0 ? `（跳过 ${res.skipped} 行）` : ""}`);
      } else {
        toast.error(`未能导入 ${label}`, { detail: res.errors[0] || "请检查粘贴格式" });
      }
    } catch (err) {
      toast.error("批量导入失败", { detail: errorText(err) });
    } finally {
      setQuickBusy(false);
    }
  }

  async function runBrandDaily(action: "credits_sync" | "daily_checkin") {
    const isQuota = action === "credits_sync";
    if (isQuota ? !isQuotaCapable : !isCheckinCapable) return;
    if (isQuota) setSyncingBrandQuota(true);
    else setRunningBrandCheckin(true);
    const title = brandTitleOf(category);
    const label = isQuota ? "刷新额度" : "每日签到";
    try {
      const rep: DailyTaskSweepReport = await gateway.keepaliveRunDailyNow(category, action);
      await reloadDailyLedger();
      gatewayChanged();

      const failEntry = rep.entries.find((e) => e.status === "error" || e.status === "auth_expired");
      const okEntry = rep.entries.find((e) => e.status === "done");
      const alreadyEntry = rep.entries.find((e) => e.status === "already_done");
      const skipEntry = rep.entries.find((e) => e.status === "skipped");

      if (rep.failed > 0) {
        const counts = [
          rep.done > 0 ? `成功 ${rep.done}` : "",
          rep.alreadyDone > 0 ? `已签 ${rep.alreadyDone}` : "",
          `失败 ${rep.failed}`,
          rep.skipped > 0 ? `跳过 ${rep.skipped}` : "",
        ]
          .filter(Boolean)
          .join(" · ");
        toast.error(`${title} ${label}：${counts}`, {
          detail: failEntry
            ? `${failEntry.accountLabel}：${failEntry.summary || failEntry.status}`
            : undefined,
        });
      } else if (rep.done > 0) {
        const counts = [
          `成功 ${rep.done}`,
          rep.alreadyDone > 0 ? `今日已签 ${rep.alreadyDone}` : "",
          rep.skipped > 0 ? `跳过 ${rep.skipped}` : "",
        ]
          .filter(Boolean)
          .join(" · ");
        const sampleBal = okEntry ? entryBalanceOf(okEntry) : null;
        toast.ok(`${title} ${label}完成（${counts}）`, {
          detail: sampleBal
            ? `${okEntry?.accountLabel}：${sampleBal}`
            : okEntry?.summary || undefined,
        });
      } else if (rep.alreadyDone > 0) {
        toast.info(
          `${title} 今日已签 ${rep.alreadyDone} 项${rep.skipped > 0 ? ` · 跳过 ${rep.skipped}` : ""}`,
          { detail: alreadyEntry?.summary || undefined },
        );
      } else {
        toast.info(`${title} ${label}：暂无可执行项`, {
          detail: skipEntry?.summary || (rep.skipped > 0 ? `跳过 ${rep.skipped} 项` : "请检查该号池是否已有启用账号"),
        });
      }
    } catch (err) {
      toast.error(`${title} ${label}失败`, { detail: errorText(err) });
    } finally {
      if (isQuota) setSyncingBrandQuota(false);
      else setRunningBrandCheckin(false);
    }
  }

  async function syncCardQuota(p: KeyProvider) {
    if (!isQuotaCapable) return;
    setSyncingCardQuota((prev) => {
      const next = new Set(prev);
      next.add(p.id);
      return next;
    });
    try {
      const rep: DailyTaskSweepReport = await gateway.keepaliveRunDailyNow(category, "credits_sync", p.id);
      await reloadDailyLedger();
      gatewayChanged();

      const pid = p.id.trim().toLowerCase();
      const pname = p.name.trim().toLowerCase();
      const matched = rep.entries.filter((e) => {
        const eid = e.accountId.trim().toLowerCase();
        const elabel = e.accountLabel.trim().toLowerCase();
        return eid === pid || eid === pname || elabel === pname;
      });
      const entries = matched.length > 0 ? matched : rep.entries;
      const failEntry = entries.find((e) => e.status === "error" || e.status === "auth_expired") ?? entries[0];
      const okEntry = entries.find((e) => e.status === "done") ?? entries[0];
      const alreadyEntry = entries.find((e) => e.status === "already_done") ?? entries[0];
      const skipEntry = entries.find((e) => e.status === "skipped") ?? entries[0];

      if (rep.failed > 0) {
        toast.error(`刷新「${p.name}」额度失败`, {
          detail: failEntry?.summary || `失败 ${rep.failed} 项`,
        });
      } else if (rep.done > 0) {
        const bal = okEntry ? entryBalanceOf(okEntry) : null;
        const summary = okEntry?.summary?.trim() || "";
        toast.ok(`「${p.name}」额度已刷新${bal ? `：${bal}` : ""}`, {
          detail: summary && (!bal || !summary.includes(bal)) ? summary : undefined,
        });
      } else if (rep.alreadyDone > 0) {
        const bal = alreadyEntry ? entryBalanceOf(alreadyEntry) : null;
        toast.info(`「${p.name}」今日已同步${bal ? `：${bal}` : ""}`, {
          detail: alreadyEntry?.summary || undefined,
        });
      } else {
        toast.info(`「${p.name}」暂未查到新额度`, {
          detail: skipEntry?.summary || "当前无可执行额度同步项",
        });
      }
    } catch (err) {
      toast.error(`刷新「${p.name}」额度失败`, { detail: errorText(err) });
    } finally {
      setSyncingCardQuota((prev) => {
        const next = new Set(prev);
        next.delete(p.id);
        return next;
      });
    }
  }

  function marking(id: string, on: boolean) {
    setPinging((prev) => {
      const next = new Set(prev);
      if (on) next.add(id);
      else next.delete(id);
      return next;
    });
  }

  async function syncProviderModels(p: KeyProvider) {
    setSyncingModels((prev) => {
      const next = new Set(prev);
      next.add(p.id);
      return next;
    });
    try {
      const res = await keyProviders.syncModels(p.id);
      setList((prev) => {
        const next = (prev ?? []).map((item) => (item.id === res.provider.id ? res.provider : item));
        cachedProviders = next;
        return next;
      });
      gatewayChanged();
      void reloadStatus();
      toast.ok(`已从上游同步 ${res.total} 个模型${res.added > 0 ? `（新增 ${res.added} 个）` : ""}`);
    } catch (err) {
      toast.error(`同步「${p.name}」模型列表失败`, { detail: err });
    } finally {
      setSyncingModels((prev) => {
        const next = new Set(prev);
        next.delete(p.id);
        return next;
      });
    }
  }

  async function ping(p: KeyProvider, quiet = false): Promise<boolean> {
    marking(p.id, true);
    try {
      const r = await keyProviders.ping(p.id);
      setPings((m) => ({ ...m, [p.id]: { ok: true, r, at: Date.now() } }));
      if (!quiet) toast.ok(`「${p.name}」连得通 · ${fmtMs(r.durationMs)}`);
      return true;
    } catch (err) {
      setPings((m) => ({ ...m, [p.id]: { ok: false, error: errorText(err), at: Date.now() } }));
      if (!quiet) toast.error(`「${p.name}」连不上`, { detail: err });
      return false;
    } finally {
      marking(p.id, false);
      if (!quiet) void reloadStatus();
    }
  }

  async function pingAll() {
    const targets = pingTargets;
    if (!targets.length) return;
    setBulkPing(true);
    const bad: string[] = [];
    await eachLimit(targets, 3, async (p) => {
      if (!(await ping(p, true))) bad.push(p.name);
    });
    setBulkPing(false);
    void reloadStatus();
    if (bad.length === 0) {
      toast.ok(targets.length > 1 ? `${targets.length} 家都连得通` : `「${targets[0]!.name}」连得通`);
    } else {
      toast.error(bad.length === targets.length && targets.length > 1 ? `${bad.length} 家都连不上` : `${bad.length} 家连不上`, {
        detail: bad.map((n) => `「${n}」`).join(""),
      });
    }
  }

  async function resetLane() {
    try {
      const next =
        category === "presets"
          ? await keyProviders.resetLane()
          : await gateway.platformResetLane(laneChannelId);
      setStatus(next);
      gatewayChanged();
      toast.ok("已重置接力状态");
    } catch (err) {
      toast.error("没能重置接力状态", { detail: err });
    }
  }

  async function statusChanged() {
    await reloadStatus();
    gatewayChanged();
  }

  async function saved(p: KeyProvider, pick: ChannelPick | null, created: boolean) {
    setModal("closed");
    await load();
    gatewayChanged();
    if (!created) {
      toast.ok(`已保存「${p.name}」`);
      return;
    }
    accountsChanged();
    toast.ok(`已添加「${p.name}」`);
    if (pick?.on) {
      const fresh = await gateway.status().catch(() => status);
      await placeAndToast({
        status: fresh,
        platform: "provider",
        accountIds: [p.id],
        target: pick.target,
        unit: "家",
        onChanged: reloadStatus,
      });
    }
  }

  const more: MenuItem[] = [
    {
      label: "全部测连通",
      hint: pingTargets.length > 0 ? `逐家直连发一句，看眼前 ${pingTargets.length} 家通不通` : "眼前没有开着的号源",
      icon: "gauge",
      disabled: bulkPing || pingTargets.length === 0,
      onSelect: () => void pingAll(),
    },
    {
      label: "重置接力状态",
      hint: "清掉耗尽 / 冷却记录，号会重新参与接力",
      icon: "undo",
      sep: true,
      onSelect: () => void resetLane(),
    },
  ];

  const loaded = list !== null;
  const brandLabel = brandTitleOf(category);
  const showBar = !loaded || inCategory.length > 0;
  const preferLocalSyncPrimary = category === "amazon-quick" || category === "quwork";
  const localSyncButtonLabel =
    category === "amazon-quick"
      ? "一键同步本机客户端 / Outpost"
      : category === "quwork"
        ? "一键同步本机客户端"
        : category === "qwen-code"
          ? "一键同步本机 ~/.qwen"
          : category === "iflow"
            ? "一键同步本机 ~/.iflow"
            : category === "opencode-zen"
              ? "一键同步本机 OpenCode"
              : category === "bailian-coding"
                ? "一键同步本机百炼配置"
                : "一键同步本机";
  const webviewButtonLabel =
    category === "loomy"
      ? webviewOpen
        ? "收起登录"
        : "微信扫码 / 短信登录"
      : category === "raccoon"
        ? webviewOpen
          ? "收起登录"
          : "授权窗口 / 微信扫码登录"
        : webviewOpen
          ? "收起隔离登录"
          : "官方隔离窗口登录";

  return (
    <>
      <section className="prov-brand-bar" aria-label={`${brandLabel} 快捷操作`}>
        <div className="prov-brand-bar-top">
          <div className="prov-brand-bar-info">
            {category === "doubao" ? (
              <div className="prov-brand-bar-title">
                <span className={`chn-dot ${doubaoProbe?.present ? "is-ok" : ""}`} aria-hidden />
                <span className="prov-quick-hint">
                  {probingDoubao
                    ? "正在探测本机 Doubao.app…"
                    : doubaoProbe?.present
                      ? `本机客户端${doubaoProbe.appVersion ? ` v${doubaoProbe.appVersion}` : ""}${doubaoProbe.cookieCount > 0 ? ` · ${doubaoProbe.cookieCount} 项凭证` : ""}`
                      : doubaoProbe?.message || brandPasteMeta?.subtitle}
                </span>
                <button
                  type="button"
                  className="ti-key is-sm is-icon is-quiet"
                  disabled={probingDoubao || syncingLocal}
                  aria-label="重新探测本机豆包客户端"
                  title="重新探测本机豆包客户端"
                  onClick={() => void refreshDoubaoProbe()}
                >
                  <Icon name="refresh" size={12} className={probingDoubao ? "is-spinning" : undefined} />
                </button>
              </div>
            ) : (
              <p className="prov-quick-hint">
                {isBuiltinPool && brandPasteMeta
                  ? brandPasteMeta.subtitle
                  : `支持 DeepSeek / Google AI Studio / 火山方舟 Coding Plan / OpenRouter / 本地 Ollama 等 ${BATCH_API_PRESETS.length} 个高性价比预设。`}
              </p>
            )}
          </div>
          <div className="prov-brand-bar-acts">
            {isOpencodeZen ? (
              <button
                type="button"
                className="ti-key is-sm is-ink"
                disabled={enablingZenFree || syncingLocal}
                onClick={() => void enableZenFreePool()}
              >
                {enablingZenFree ? <Spinner /> : <Icon name="globe" size={13} />}
                <span>{enablingZenFree ? "启用中…" : "启用 Zen 免费公共池"}</span>
              </button>
            ) : null}
            {hasDoubaoQr ? (
              <button
                type="button"
                className="ti-key is-sm is-ink"
                aria-expanded={qrOpen}
                onClick={() => {
                  if (qrOpen) {
                    cancelActiveQr();
                    setDoubaoAutoLaunchNonce(0);
                    setQrOpen(false);
                  } else {
                    setQuickOpen(false);
                    setQrOpen(true);
                  }
                }}
              >
                <Icon name="external" size={13} />
                <span>{qrOpen ? "收起登录" : "隔离窗口 / 扫码登录"}</span>
              </button>
            ) : null}
            {isDeviceOauthPool ? (
              <button
                type="button"
                className="ti-key is-sm is-ink"
                aria-expanded={deviceOpen}
                onClick={() => {
                  if (deviceOpen) {
                    cancelActiveDeviceOauth();
                    setDeviceOpen(false);
                  } else {
                    setQuickOpen(false);
                    setDeviceMessage("");
                    setDeviceOpen(true);
                  }
                }}
              >
                <Icon name="qr" size={13} />
                <span>{deviceOpen ? "收起设备码登录" : "设备码登录（免装 CLI）"}</span>
              </button>
            ) : null}
            {hasWebviewPool ? (
              <button
                type="button"
                className={`ti-key is-sm${preferLocalSyncPrimary ? "" : " is-ink"}`}
                aria-expanded={webviewOpen}
                onClick={() => {
                  if (webviewOpen) {
                    resetLoomyQrState();
                    resetRaccoonQrState();
                    setWebviewOpen(false);
                  } else {
                    setQuickOpen(false);
                    setWebviewOpen(true);
                  }
                }}
              >
                <Icon name={category === "loomy" ? "qr" : "external"} size={13} />
                <span>{webviewButtonLabel}</span>
              </button>
            ) : null}
            {canLocalHarvest ? (
              <button
                type="button"
                className={`ti-key is-sm${preferLocalSyncPrimary || (!isOpencodeZen && !hasDoubaoQr && !isDeviceOauthPool && !hasWebviewPool) ? " is-ink" : ""}`}
                disabled={syncingLocal || enablingZenFree || (category === "doubao" && probingDoubao)}
                onClick={() => void syncLocalClient()}
              >
                {syncingLocal ? <Spinner /> : <Icon name="download" size={13} />}
                <span>{syncingLocal ? "同步中…" : localSyncButtonLabel}</span>
              </button>
            ) : null}
            <button
              type="button"
              className={`ti-key is-sm${!canLocalHarvest ? " is-ink" : ""}`}
              aria-expanded={quickOpen}
              onClick={() => {
                const next = !quickOpen;
                if (next) {
                  cancelActiveQr();
                  cancelActiveDeviceOauth();
                  resetLoomyQrState();
                  resetRaccoonQrState();
                  setDoubaoAutoLaunchNonce(0);
                  setQrOpen(false);
                  setDeviceOpen(false);
                  setWebviewOpen(false);
                }
                setQuickOpen(next);
              }}
            >
              <Icon name="plus" size={13} />
              <span>
                {quickOpen
                  ? "收起批量导入"
                  : isBuiltinPool
                    ? "批量粘贴"
                    : "预设批量导入"}
              </span>
            </button>
            {isQuotaCapable ? (
              <>
                <button
                  type="button"
                  className="ti-key is-sm"
                  disabled={syncingBrandQuota || runningBrandCheckin || enabledInCategoryCount === 0}
                  title={
                    enabledInCategoryCount === 0
                      ? "暂无已启用账号"
                      : `只读同步全部已启用 ${brandLabel} 账号的当前额度/积分余额`
                  }
                  onClick={() => void runBrandDaily("credits_sync")}
                >
                  <Icon name="refresh" size={13} className={syncingBrandQuota ? "is-spinning" : undefined} />
                  <span>{syncingBrandQuota ? "刷新额度中…" : "刷新额度"}</span>
                </button>
                {isCheckinCapable ? (
                  <button
                    type="button"
                    className="ti-key is-sm"
                    disabled={runningBrandCheckin || syncingBrandQuota || enabledInCategoryCount === 0}
                    title={
                      enabledInCategoryCount === 0
                        ? "暂无已启用账号"
                        : `执行 ${brandLabel} 账号的每日签到与福利领取`
                    }
                    onClick={() => void runBrandDaily("daily_checkin")}
                  >
                    {runningBrandCheckin ? <Spinner /> : <Icon name="check" size={13} />}
                    <span>{runningBrandCheckin ? "签到中…" : "每日签到"}</span>
                  </button>
                ) : null}
              </>
            ) : null}
            {!canLocalHarvest ? (
              <button
                type="button"
                className="ti-key is-sm"
                onClick={() => setModal(null)}
              >
                <span>手动添加</span>
              </button>
            ) : null}
          </div>
        </div>

        {category === "doubao" && qrOpen ? (
          <div className="prov-doubao-login">
            <div className="prov-doubao-login-head">
              <Segmented<DoubaoLoginTab>
                size="sm"
                label="豆包登录方式"
                value={doubaoTab}
                onChange={(next) => {
                  if (next !== "qr") cancelActiveQr();
                  setDoubaoAutoLaunchNonce(0);
                  setDoubaoTab(next);
                }}
                items={[
                  { value: "webview", label: "官方隔离窗口登录（推荐 · 扫码/短信/验证防 2046）" },
                  { value: "qr", label: "直连扫码" },
                  { value: "sms", label: "手机验证码" },
                ]}
              />
              <input
                type="text"
                className="input prov-doubao-name-input"
                value={qrName}
                onChange={(e) => setQrName(e.target.value)}
                placeholder="可选：账号备注名（留空自动命名）"
                spellCheck={false}
              />
              <button
                type="button"
                className="ti-key is-sm is-icon is-quiet"
                aria-label="关闭豆包登录面板"
                title="关闭"
                onClick={() => {
                  cancelActiveQr();
                  setDoubaoAutoLaunchNonce(0);
                  setQrOpen(false);
                }}
              >
                <Icon name="close" size={12} />
              </button>
            </div>

            <RiskPreselectRow
              value={poolRisk}
              onChange={(next) => {
                const nodeChanged = next.proxyNodeId !== poolRisk.proxyNodeId;
                setPoolRisk(next);
                // 若正在等待扫码且切换了代理节点，自动用新节点重签二维码
                if (nodeChanged && doubaoTab === "qr" && qrSession) {
                  void startDoubaoQr(qrName, next.proxyNodeId);
                }
              }}
              nodes={proxyNodes}
              strictIsolation={strictIsolation}
              disabled={qrBusy || smsSending || smsLoggingIn}
              compact
              title="登录出口与风控锁定"
            />

            {doubaoTab === "webview" ? (
              <WebviewLoginPanel
                platform="doubao"
                platformLabel="豆包"
                accountName={qrName}
                onAccountNameChange={setQrName}
                hideAccountName
                hideRiskRow
                risk={poolRisk}
                autoLaunchNonce={doubaoAutoLaunchNonce}
                description="在内置无痕隔离窗口打开豆包官方登录页（走上方所选代理节点 + 独立 Cookie，彻底避免 2046 风控）；直接扫码、手机验证码或完成滑块验证后自动捕获凭证并入池。"
                onSuccess={handleDoubaoWebviewSuccess}
              />
            ) : doubaoTab === "qr" ? (
              <div className="prov-doubao-qr">
                <div className="prov-doubao-qr-box">
                  {qrBusy ? (
                    <div className="prov-doubao-qr-placeholder">
                      <Spinner />
                    </div>
                  ) : qrSession?.qrImageDataUrl ? (
                    <img
                      src={qrSession.qrImageDataUrl}
                      alt="豆包扫码登录二维码"
                      className="prov-doubao-qr-img"
                    />
                  ) : (
                    <div className="prov-doubao-qr-placeholder">
                      <Icon name="qr" size={28} />
                    </div>
                  )}
                </div>
                <div className="prov-doubao-qr-body">
                  <div className="prov-doubao-title">
                    <span
                      className={`chn-dot ${
                        qrStatus === "confirmed" || qrStatus === "scanned"
                          ? "is-ok"
                          : qrStatus === "error" || qrStatus === "expired" || qrStatus === "risk_blocked"
                            ? "is-bad"
                            : ""
                      }`}
                      aria-hidden
                    />
                    <span>豆包 / 抖音 App 直连扫码（遇 2046 风控请改用官方隔离窗口）</span>
                  </div>
                  {qrStatus === "risk_blocked" || qrMessage.includes("2046") ? (
                    <div className="prov-doubao-sms-warn">
                      <Icon name="alert" size={13} />
                      <span>
                        {qrMessage || "触发字节 2046 安全风控，直连扫码被拦截；请改用官方隔离窗口登录。"}
                      </span>
                      <button
                        type="button"
                        className="ti-key is-sm is-ink"
                        onClick={switchDoubaoToWebviewAndLaunch}
                      >
                        <Icon name="external" size={12} />
                        <span>改用官方隔离窗口登录（彻底免 2046）</span>
                      </button>
                    </div>
                  ) : (
                    <p className="prov-quick-hint">
                      {qrMessage ||
                        (strictIsolation && !poolRisk.proxyNodeId
                          ? "已开启强隔离守卫：请先在上方选好专属代理节点（或「自动分配均衡节点」），再点击「获取二维码」。"
                          : "先在上方选好出口代理节点，点击「获取二维码」后使用手机「豆包」或「抖音」App 扫码确认。")}
                    </p>
                  )}
                  <div className="prov-doubao-qr-row">
                    <button
                      type="button"
                      className="ti-key is-sm is-ink"
                      disabled={qrBusy}
                      onClick={() => void startDoubaoQr(qrName, poolRisk.proxyNodeId)}
                    >
                      {qrBusy ? <Spinner /> : <Icon name={qrSession ? "refresh" : "qr"} size={12} />}
                      <span>{qrSession ? "刷新二维码" : "获取二维码"}</span>
                    </button>
                    {qrSession ? (
                      <button
                        type="button"
                        className="ti-key is-sm is-quiet"
                        disabled={qrBusy}
                        onClick={() => {
                          cancelActiveQr();
                          setQrMessage("已取消当前扫码会话。");
                        }}
                      >
                        <span>取消本次扫码</span>
                      </button>
                    ) : null}
                  </div>
                </div>
              </div>
            ) : (
              <div className="prov-doubao-sms">
                <div className="prov-doubao-sms-row">
                  <input
                    type="text"
                    className="input mono prov-doubao-sms-cc"
                    value={smsCountryCode}
                    onChange={(e) => setSmsCountryCode(e.target.value)}
                    placeholder="+86"
                    aria-label="国家区号"
                    disabled={smsSending || smsLoggingIn}
                    spellCheck={false}
                  />
                  <input
                    type="tel"
                    className="input mono prov-doubao-sms-phone"
                    value={smsPhone}
                    onChange={(e) => setSmsPhone(e.target.value)}
                    placeholder="输入手机号（如 13800138000）"
                    disabled={smsSending || smsLoggingIn}
                    spellCheck={false}
                  />
                  <button
                    type="button"
                    className="ti-key is-sm"
                    disabled={smsSending || smsLoggingIn || smsCooldown > 0 || !smsPhone.trim()}
                    onClick={() => void sendDoubaoSms()}
                  >
                    {smsSending ? <Spinner /> : null}
                    <span>
                      {smsSending
                        ? "发送中…"
                        : smsCooldown > 0
                          ? `${smsCooldown}s 后重发`
                          : smsSessionId
                            ? "重新发送"
                            : "发送验证码"}
                    </span>
                  </button>
                </div>

                <div className="prov-doubao-sms-row">
                  <input
                    type="text"
                    className="input mono prov-doubao-sms-code"
                    value={smsCode}
                    onChange={(e) => setSmsCode(e.target.value)}
                    onKeyDown={(e) => {
                      if (e.key === "Enter" && smsSessionId && smsCode.trim() && !smsLoggingIn) {
                        e.preventDefault();
                        void submitDoubaoSmsLogin();
                      }
                    }}
                    placeholder="输入 6 位短信验证码"
                    disabled={!smsSessionId || smsLoggingIn}
                    spellCheck={false}
                  />
                  <button
                    type="button"
                    className="ti-key is-sm is-ink"
                    disabled={!smsSessionId || !smsCode.trim() || smsLoggingIn}
                    onClick={() => void submitDoubaoSmsLogin()}
                  >
                    {smsLoggingIn ? <Spinner /> : <Icon name="check" size={12} />}
                    <span>{smsLoggingIn ? "登录中…" : "验证码登录"}</span>
                  </button>
                </div>

                {smsCaptchaWarn ? (
                  <div className="prov-doubao-sms-warn">
                    <Icon name="alert" size={13} />
                    <span>
                      {smsMessage || "豆包服务端触发图形/滑块风控验证，建议改用官方隔离窗口完成滑块并自动入库。"}
                    </span>
                    <button
                      type="button"
                      className="ti-key is-sm is-ink"
                      onClick={switchDoubaoToWebviewAndLaunch}
                    >
                      <Icon name="external" size={12} />
                      <span>改用官方隔离窗口登录（彻底免 2046）</span>
                    </button>
                  </div>
                ) : smsMessage ? (
                  <p className="prov-quick-hint">{smsMessage}</p>
                ) : (
                  <p className="prov-quick-hint">
                    使用预选代理节点向豆包发送短信验证码；登录成功后自动入池、绑定该节点并锁定独立机器码。
                  </p>
                )}
              </div>
            )}
          </div>
        ) : null}

        {isDeviceOauthPool && deviceOpen ? (
          <div className="prov-doubao-login" aria-label={`${deviceOauthLabel} 设备码登录`}>
            <div className="prov-doubao-login-head">
              {regionOptions ? (
                <Segmented<string>
                  size="sm"
                  label={`${deviceOauthLabel} 站点版本`}
                  value={regionKey}
                  onChange={(next) => {
                    cancelActiveDeviceOauth();
                    setRegionKey(next);
                  }}
                  items={regionOptions.map((opt) => ({
                    value: opt.value,
                    label: opt.label,
                    disabled: deviceBusy,
                  }))}
                />
              ) : null}
              <input
                type="text"
                className="input prov-doubao-name-input"
                value={deviceName}
                onChange={(e) => setDeviceName(e.target.value)}
                placeholder="可选：账号备注名（留空自动命名）"
                disabled={deviceBusy}
                spellCheck={false}
              />
              <button
                type="button"
                className="ti-key is-sm is-icon is-quiet"
                style={{ marginLeft: "auto" }}
                aria-label={`关闭 ${deviceOauthLabel} 设备码登录面板`}
                title="关闭"
                onClick={() => {
                  cancelActiveDeviceOauth();
                  setDeviceOpen(false);
                }}
              >
                <Icon name="close" size={12} />
              </button>
            </div>

            <RiskPreselectRow
              value={poolRisk}
              onChange={setPoolRisk}
              nodes={proxyNodes}
              strictIsolation={strictIsolation}
              disabled={deviceBusy || Boolean(deviceSession)}
              compact
              title="登录出口与风控锁定"
            />

            {deviceSession && deviceStatus === "pending" ? (
              <div className="prov-doubao-qr">
                <div className="prov-doubao-qr-box">
                  <QrVisual
                    url={deviceSession.verificationUriComplete}
                    alt={`${deviceOauthLabel} 设备码授权二维码`}
                  />
                </div>
                <div className="prov-doubao-qr-body">
                  <div style={{ display: "flex", flexWrap: "wrap", alignItems: "center", gap: 10 }}>
                    <Spinner />
                    <span className="faint tiny">设备授权码：</span>
                    <code
                      className="mono selectable"
                      style={{
                        fontSize: 18,
                        fontWeight: 600,
                        letterSpacing: "0.14em",
                        color: "var(--color-ink)",
                      }}
                    >
                      {deviceSession.userCode}
                    </code>
                    <CopyButton value={deviceSession.userCode} label="复制设备码" />
                  </div>
                  <p className="prov-quick-hint" style={{ margin: 0 }}>
                    {deviceMessage || "正在等待手机扫码或浏览器确认授权，通过后自动入库并绑定所选代理节点。"}
                  </p>
                  <div style={{ display: "flex", flexWrap: "wrap", alignItems: "center", gap: 8 }}>
                    <button
                      type="button"
                      className="ti-key is-sm is-ink"
                      onClick={() => void openDeviceInWebview()}
                    >
                      <Icon name="external" size={12} />
                      <span>在隔离窗口打开授权页</span>
                    </button>
                    <button
                      type="button"
                      className="ti-key is-sm"
                      onClick={() =>
                        void accountsApi
                          .openUrlIncognito(deviceSession.verificationUriComplete)
                          .catch((err) => toast.error("打开无痕浏览器失败", { detail: errorText(err) }))
                      }
                    >
                      <Icon name="external" size={12} />
                      <span>在无痕浏览器打开</span>
                    </button>
                    <CopyButton value={deviceSession.verificationUriComplete} label="复制授权链接" />
                    <button
                      type="button"
                      className="ti-key is-sm is-quiet"
                      onClick={() => {
                        cancelActiveDeviceOauth();
                        setDeviceMessage("已取消本次设备码授权。");
                      }}
                    >
                      <span>取消授权</span>
                    </button>
                  </div>
                </div>
              </div>
            ) : (
              <div className="prov-doubao-sms" style={{ gap: 10 }}>
                <p className="prov-quick-hint" style={{ margin: 0 }}>
                  {deviceMessage ||
                    (isQwenCode
                      ? "无需安装 Qwen Code CLI：直接向通义官方申请 RFC 8628 设备码，手机扫码或在隔离代理窗口确认后自动轮询入池并支持多号隔离。"
                      : "无需安装 Kimi CLI：直接向 Kimi Code 官方申请 RFC 8628 设备码，在隔离代理窗口或无痕浏览器确认后自动轮询入池并支持多号隔离。")}
                </p>
                <div style={{ display: "flex", flexWrap: "wrap", alignItems: "center", gap: 8 }}>
                  <button
                    type="button"
                    className="ti-key is-sm is-ink"
                    disabled={deviceBusy}
                    onClick={() => void startDeviceOauth()}
                  >
                    {deviceBusy ? <Spinner /> : <Icon name="qr" size={12} />}
                    <span>{deviceBusy ? "正在申请设备码…" : "获取设备授权码"}</span>
                  </button>
                </div>
              </div>
            )}
          </div>
        ) : null}

        {hasWebviewPool && webviewOpen ? (
          category === "loomy" ? (
            <div className="prov-doubao-login" aria-label="Loomy 原生登录面板">
              <div className="prov-doubao-login-head">
                <Segmented<LoomyLoginTab>
                  size="sm"
                  label="Loomy 登录方式"
                  value={loomyTab}
                  onChange={(next) => {
                    if (next !== "wechat_qr") {
                      resetLoomyQrState();
                    }
                    setLoomyTab(next);
                  }}
                  items={[
                    { value: "wechat_qr", label: "微信扫码登录" },
                    { value: "sms", label: "手机验证码登录" },
                    { value: "webview", label: "官方隔离窗口" },
                  ]}
                />
                <input
                  type="text"
                  className="input prov-doubao-name-input"
                  value={loomyName}
                  onChange={(e) => setLoomyName(e.target.value)}
                  placeholder="可选：Loomy 账号备注名（留空自动命名）"
                  spellCheck={false}
                />
                <button
                  type="button"
                  className="ti-key is-sm is-icon is-quiet"
                  style={{ marginLeft: "auto" }}
                  aria-label="关闭 Loomy 登录面板"
                  title="关闭"
                  onClick={() => {
                    resetLoomyQrState();
                    setWebviewOpen(false);
                  }}
                >
                  <Icon name="close" size={12} />
                </button>
              </div>

              <RiskPreselectRow
                value={poolRisk}
                onChange={(next) => {
                  const nodeChanged = next.proxyNodeId !== poolRisk.proxyNodeId;
                  setPoolRisk(next);
                  if (nodeChanged) {
                    setLoomyMsgId(null);
                    loomySmsProxyRef.current = null;
                    if (loomyTab === "wechat_qr" && loomyQrSession) {
                      void startLoomyWechatQr(next.proxyNodeId);
                    }
                  }
                }}
                nodes={proxyNodes}
                strictIsolation={strictIsolation}
                disabled={loomyQrBusy || loomySmsSending || loomySmsVerifying || loomyBindSending || loomyBindVerifying}
                compact
                title="登录出口与风控锁定"
              />

              {loomyTab === "wechat_qr" ? (
                loomyBindRcode ? (
                  <div className="prov-doubao-sms" aria-label="Loomy 微信首次绑定手机号">
                    <div className="prov-doubao-title">
                      <span className="chn-dot is-ok" aria-hidden />
                      <span>
                        {loomyBindNickname
                          ? `微信「${loomyBindNickname}」已确认，请绑定手机号完成入池`
                          : "微信扫码已确认，请绑定手机号完成首次入池"}
                      </span>
                    </div>
                    <div className="prov-doubao-sms-row">
                      <input
                        type="tel"
                        className="input mono prov-doubao-sms-phone"
                        value={loomyBindPhone}
                        onChange={(e) => setLoomyBindPhone(e.target.value)}
                        placeholder="输入手机号（如 13800138000）"
                        disabled={loomyBindSending || loomyBindVerifying}
                        spellCheck={false}
                      />
                      <button
                        type="button"
                        className="ti-key is-sm"
                        disabled={
                          loomyBindSending ||
                          loomyBindVerifying ||
                          loomyBindCooldown > 0 ||
                          !loomyBindPhone.trim()
                        }
                        onClick={() => void sendLoomyWechatBindSms()}
                      >
                        {loomyBindSending ? <Spinner /> : null}
                        <span>
                          {loomyBindSending
                            ? "发送中…"
                            : loomyBindCooldown > 0
                              ? `${loomyBindCooldown}s 后重发`
                              : loomyBindMsgId
                                ? "重新发送"
                                : "发送绑定验证码"}
                        </span>
                      </button>
                    </div>
                    <div className="prov-doubao-sms-row">
                      <input
                        type="text"
                        className="input mono prov-doubao-sms-code"
                        value={loomyBindCode}
                        onChange={(e) => setLoomyBindCode(e.target.value)}
                        onKeyDown={(e) => {
                          if (
                            e.key === "Enter" &&
                            loomyBindMsgId &&
                            loomyBindCode.trim() &&
                            !loomyBindVerifying
                          ) {
                            e.preventDefault();
                            void submitLoomyWechatBindVerify();
                          }
                        }}
                        placeholder="输入绑定短信验证码"
                        disabled={!loomyBindMsgId || loomyBindVerifying}
                        spellCheck={false}
                      />
                      <button
                        type="button"
                        className="ti-key is-sm is-ink"
                        disabled={!loomyBindMsgId || !loomyBindCode.trim() || loomyBindVerifying}
                        onClick={() => void submitLoomyWechatBindVerify()}
                      >
                        {loomyBindVerifying ? <Spinner /> : <Icon name="check" size={12} />}
                        <span>{loomyBindVerifying ? "绑定中…" : "完成微信绑定入池"}</span>
                      </button>
                      <button
                        type="button"
                        className="ti-key is-sm is-quiet"
                        disabled={loomyBindSending || loomyBindVerifying}
                        onClick={() => {
                          resetLoomyQrState();
                          void startLoomyWechatQr(poolRisk.proxyNodeId);
                        }}
                      >
                        <span>重新扫码</span>
                      </button>
                    </div>
                    <p className="prov-quick-hint">
                      {loomyBindMessage ||
                        loomyQrMessage ||
                        "绑定请求将沿用本次微信扫码出口代理节点；验证通过后自动绑定手机号并写入 Loomy 号池。"}
                    </p>
                  </div>
                ) : (
                  <div className="prov-doubao-qr">
                    <div className="prov-doubao-qr-box">
                      {loomyQrBusy ? (
                        <div className="prov-doubao-qr-placeholder">
                          <Spinner />
                        </div>
                      ) : loomyQrSession?.qrUrl ? (
                        <QrVisual url={loomyQrSession.qrUrl} alt="Loomy 微信扫码登录二维码" />
                      ) : (
                        <div className="prov-doubao-qr-placeholder">
                          <Icon name="qr" size={28} />
                        </div>
                      )}
                    </div>
                    <div className="prov-doubao-qr-body">
                      <div className="prov-doubao-title">
                        <span
                          className={`chn-dot ${
                            loomyQrStatus === "confirmed" || loomyQrStatus === "completed" || loomyQrStatus === "scanned"
                              ? "is-ok"
                              : loomyQrStatus === "error" ||
                                  loomyQrStatus === "expired" ||
                                  loomyQrStatus === "need_phone" ||
                                  loomyQrStatus === "cancelled" ||
                                  loomyQrStatus === "canceled"
                                ? "is-bad"
                                : ""
                          }`}
                          aria-hidden
                        />
                        <span>Loomy 原生微信扫码登录</span>
                      </div>
                      <p className="prov-quick-hint">
                        {loomyQrMessage ||
                          "先在上方选好出口代理节点与机码锁定，点击「获取微信二维码」后用手机微信扫码确认，成功后自动入池。"}
                      </p>
                      <div className="prov-doubao-qr-row">
                        <button
                          type="button"
                          className="ti-key is-sm is-ink"
                          disabled={loomyQrBusy}
                          onClick={() => void startLoomyWechatQr(poolRisk.proxyNodeId)}
                        >
                          {loomyQrBusy ? <Spinner /> : <Icon name={loomyQrSession ? "refresh" : "qr"} size={12} />}
                          <span>{loomyQrSession ? "刷新二维码" : "获取微信二维码"}</span>
                        </button>
                        {loomyQrSession ? (
                          <button
                            type="button"
                            className="ti-key is-sm is-quiet"
                            disabled={loomyQrBusy}
                            onClick={() => {
                              resetLoomyQrState({ keepMessage: true });
                              setLoomyQrMessage("已取消当前微信扫码会话。");
                            }}
                          >
                            <span>取消本次扫码</span>
                          </button>
                        ) : null}
                      </div>
                    </div>
                  </div>
                )
              ) : loomyTab === "sms" ? (
                <div className="prov-doubao-sms">
                  <div className="prov-doubao-sms-row">
                    <input
                      type="tel"
                      className="input mono prov-doubao-sms-phone"
                      value={loomyPhone}
                      onChange={(e) => setLoomyPhone(e.target.value)}
                      placeholder="输入手机号（如 13800138000）"
                      disabled={loomySmsSending || loomySmsVerifying}
                      spellCheck={false}
                    />
                    <button
                      type="button"
                      className="ti-key is-sm"
                      disabled={loomySmsSending || loomySmsVerifying || loomySmsCooldown > 0 || !loomyPhone.trim()}
                      onClick={() => void sendLoomySms()}
                    >
                      {loomySmsSending ? <Spinner /> : null}
                      <span>
                        {loomySmsSending
                          ? "发送中…"
                          : loomySmsCooldown > 0
                            ? `${loomySmsCooldown}s 后重发`
                            : loomyMsgId
                              ? "重新发送"
                              : "发送验证码"}
                      </span>
                    </button>
                  </div>
                  <div className="prov-doubao-sms-row">
                    <input
                      type="text"
                      className="input mono prov-doubao-sms-code"
                      value={loomyCode}
                      onChange={(e) => setLoomyCode(e.target.value)}
                      onKeyDown={(e) => {
                        if (e.key === "Enter" && loomyMsgId && loomyCode.trim() && !loomySmsVerifying) {
                          e.preventDefault();
                          void submitLoomySmsVerify();
                        }
                      }}
                      placeholder="输入短信验证码"
                      disabled={!loomyMsgId || loomySmsVerifying}
                      spellCheck={false}
                    />
                    <button
                      type="button"
                      className="ti-key is-sm is-ink"
                      disabled={!loomyMsgId || !loomyCode.trim() || loomySmsVerifying}
                      onClick={() => void submitLoomySmsVerify()}
                    >
                      {loomySmsVerifying ? <Spinner /> : <Icon name="check" size={12} />}
                      <span>{loomySmsVerifying ? "登录中…" : "验证码登录"}</span>
                    </button>
                  </div>
                  <p className="prov-quick-hint">
                    {loomySmsMessage ||
                      "通过预选代理节点向 Loomy 官方发送手机短信验证码，校验成功后自动入池并应用独立代理与机码锁定。"}
                  </p>
                </div>
              ) : (
                <WebviewLoginPanel
                  platform="loomy"
                  platformLabel="Loomy"
                  accountName={loomyName}
                  onAccountNameChange={setLoomyName}
                  hideAccountName
                  hideRiskRow
                  risk={poolRisk}
                  onSuccess={handlePoolWebviewSuccess}
                />
              )}
            </div>
          ) : category === "raccoon" ? (
            <div className="prov-doubao-login" aria-label="商汤小浣熊登录面板">
              <div className="prov-doubao-login-head">
                <Segmented<RaccoonLoginTab>
                  size="sm"
                  label="商汤小浣熊登录方式"
                  value={raccoonTab}
                  onChange={(next) => {
                    if (next !== "wechat_qr") {
                      resetRaccoonQrState();
                    }
                    setRaccoonTab(next);
                  }}
                  items={[
                    { value: "webview", label: "官方桌面回环授权窗口" },
                    { value: "wechat_qr", label: "微信扫码登录" },
                  ]}
                />
                <input
                  type="text"
                  className="input prov-doubao-name-input"
                  value={raccoonName}
                  onChange={(e) => setRaccoonName(e.target.value)}
                  placeholder="可选：小浣熊账号备注名（留空自动命名）"
                  spellCheck={false}
                />
                <button
                  type="button"
                  className="ti-key is-sm is-icon is-quiet"
                  style={{ marginLeft: "auto" }}
                  aria-label="关闭商汤小浣熊登录面板"
                  title="关闭"
                  onClick={() => {
                    resetRaccoonQrState();
                    setWebviewOpen(false);
                  }}
                >
                  <Icon name="close" size={12} />
                </button>
              </div>

              <RiskPreselectRow
                value={poolRisk}
                onChange={(next) => {
                  const nodeChanged = next.proxyNodeId !== poolRisk.proxyNodeId;
                  setPoolRisk(next);
                  if (nodeChanged && raccoonTab === "wechat_qr" && raccoonQrSession) {
                    void startRaccoonQr(next.proxyNodeId);
                  }
                }}
                nodes={proxyNodes}
                strictIsolation={strictIsolation}
                disabled={raccoonQrBusy}
                compact
                title="登录出口与风控锁定"
              />

              {raccoonTab === "webview" ? (
                <WebviewLoginPanel
                  platform="raccoon"
                  platformLabel="商汤小浣熊"
                  accountName={raccoonName}
                  onAccountNameChange={setRaccoonName}
                  hideAccountName
                  hideRiskRow
                  risk={poolRisk}
                  buttonLabel="打开官方桌面回环授权窗口"
                  onSuccess={handlePoolWebviewSuccess}
                />
              ) : (
                <div className="prov-doubao-qr">
                  <div className="prov-doubao-qr-box">
                    {raccoonQrBusy ? (
                      <div className="prov-doubao-qr-placeholder">
                        <Spinner />
                      </div>
                    ) : raccoonQrSession?.qrUrl ? (
                      <QrVisual url={raccoonQrSession.qrUrl} alt="商汤小浣熊微信扫码登录二维码" />
                    ) : (
                      <div className="prov-doubao-qr-placeholder">
                        <Icon name="qr" size={28} />
                      </div>
                    )}
                  </div>
                  <div className="prov-doubao-qr-body">
                    <div className="prov-doubao-title">
                      <span
                        className={`chn-dot ${
                          raccoonQrStatus === "success" ||
                          raccoonQrStatus === "confirmed" ||
                          raccoonQrStatus === "completed" ||
                          raccoonQrStatus === "logging" ||
                          raccoonQrStatus === "scanned"
                            ? "is-ok"
                            : raccoonQrStatus === "error" ||
                                raccoonQrStatus === "expired" ||
                                raccoonQrStatus === "canceled" ||
                                raccoonQrStatus === "cancelled"
                              ? "is-bad"
                              : ""
                        }`}
                        aria-hidden
                      />
                      <span>商汤小浣熊原生微信扫码登录</span>
                    </div>
                    <p className="prov-quick-hint">
                      {raccoonQrMessage ||
                        "先在上方选好出口代理节点与机码锁定，点击「获取微信二维码」后用手机微信扫码确认，成功后自动入池。"}
                    </p>
                    <div className="prov-doubao-qr-row">
                      <button
                        type="button"
                        className="ti-key is-sm is-ink"
                        disabled={raccoonQrBusy}
                        onClick={() => void startRaccoonQr(poolRisk.proxyNodeId)}
                      >
                        {raccoonQrBusy ? <Spinner /> : <Icon name={raccoonQrSession ? "refresh" : "qr"} size={12} />}
                        <span>{raccoonQrSession ? "刷新二维码" : "获取微信二维码"}</span>
                      </button>
                      {raccoonQrSession ? (
                        <button
                          type="button"
                          className="ti-key is-sm is-quiet"
                          disabled={raccoonQrBusy}
                          onClick={() => {
                            resetRaccoonQrState({ keepMessage: true });
                            setRaccoonQrMessage("已取消当前微信扫码会话。");
                          }}
                        >
                          <span>取消本次扫码</span>
                        </button>
                      ) : null}
                    </div>
                  </div>
                </div>
              )}
            </div>
          ) : (
            <div className="prov-doubao-login">
              <WebviewLoginPanel
                platform={category}
                platformLabel={brandLabel}
                realm={regionOptions ? regionKey : undefined}
                onRealmChange={regionOptions ? setRegionKey : undefined}
                risk={poolRisk}
                onRiskChange={setPoolRisk}
                proxyNodes={proxyNodes}
                strictIsolation={strictIsolation}
                onSuccess={handlePoolWebviewSuccess}
                onClose={() => setWebviewOpen(false)}
              />
            </div>
          )
        ) : null}

        {quickOpen ? (
          <BatchPastePanel
            header={
              isBuiltinPool ? (
                regionOptions ? (
                  <Segmented<string>
                    label={`${brandLabel} 站点版本`}
                    size="sm"
                    value={regionKey}
                    onChange={setRegionKey}
                    items={regionOptions.map((opt) => ({
                      value: opt.value,
                      label: opt.label,
                    }))}
                  />
                ) : null
              ) : (
                <Select<string>
                  value={presetId}
                  onChange={setPresetId}
                  label="选择 API 渠道预设"
                  size="sm"
                  className="prov-quick-preset"
                  options={BATCH_API_PRESETS.map((p) => ({
                    value: p.id,
                    label: p.batch.label ?? p.label,
                    hint: p.batch.hint,
                  }))}
                />
              )
            }
            hint={
              isBuiltinPool && brandPasteMeta
                ? brandPasteMeta.pasteHint
                : `${currentPresetLabel}：${currentPreset.batch.hint}。每行一把 Key（支持 备注----Key），导完即可在「接入 → 网关选号」勾选参战。`
            }
            placeholder={
              isBuiltinPool && brandPasteMeta
                ? brandPasteMeta.pastePlaceholder
                : `每行一把 ${currentPresetLabel} Key，例如：\n主号----${currentPreset.batch.placeholder}\n${currentPreset.batch.placeholder}`
            }
            value={quickLines}
            onChange={setQuickLines}
            risk={poolRisk}
            onRiskChange={setPoolRisk}
            proxyNodes={proxyNodes}
            strictIsolation={strictIsolation}
            busy={quickBusy}
            submitLabel={isBuiltinPool ? "批量导入号池" : "一键批量导入"}
            onSubmit={() => void submitQuickImport()}
            extraAction={
              canLocalHarvest ? (
                <button
                  type="button"
                  className="ti-key is-sm is-quiet"
                  onClick={() => setModal(null)}
                >
                  手动单个配置
                </button>
              ) : undefined
            }
          />
        ) : null}
      </section>

      {showBar ? (
        <AccountsToolbar<View>
          status={loaded ? { value: view, items: statusItems, onChange: setView } : undefined}
          search={{ value: query, onChange: setQuery, placeholder: `搜索${brandLabel}名称、地址、模型` }}
          filter={
            formats.length > 1 || format !== "all"
              ? {
                  label: "筛选",
                  active: format !== "all" ? 1 : 0,
                  onClear: () => setFormat("all"),
                  children: (
                    <FilterRow label="格式">
                      <Select<FormatFilter>
                        value={format}
                        options={formatOptions}
                        onChange={setFormat}
                        label="接口格式"
                        size="sm"
                      />
                    </FilterRow>
                  ),
                }
              : undefined
          }
          more={loaded ? more : []}
        />
      ) : null}

      <ErrorNote error={error} onRetry={() => void load()} />

      {!loaded ? (
        <SkeletonCards height={CARD_HEIGHT} count={2} />
      ) : inCategory.length === 0 ? (
        error ? null : isBuiltinPool ? (
          <div className="prov-pool-empty">
            <div className="prov-pool-empty-copy">
              <strong className="prov-pool-empty-title">还没有 {brandLabel} 账号</strong>
              <p className="prov-quick-hint" style={{ margin: 0 }}>
                {hasDoubaoQr
                  ? "推荐使用官方隔离窗口完成扫码或手机验证码登录（独立代理防 2046），也可一键同步本机豆包客户端。"
                  : isQwenCode
                    ? "推荐使用免装 CLI 设备码扫码授权登录（支持二维码与实时额度同步），也可一键同步本机 ~/.qwen 凭证或批量粘贴。"
                    : isDeviceOauthPool
                      ? "推荐使用免装 CLI 设备码授权登录（兼容国内/国际站与额度同步），也可一键同步本机凭证或批量粘贴。"
                      : category === "iflow"
                        ? "推荐使用官方隔离窗口自动捕获 BXAuth 会话换取 API Key，也可一键同步本机 ~/.iflow 凭证或批量粘贴。"
                        : category === "opencode-zen"
                          ? "无需注册，直接点击「启用 Zen 免费公共池」即可激活免费编程模型；也可一键同步本机 OpenCode 凭证或批量粘贴 oc_sk_* Key。"
                          : category === "bailian-coding"
                            ? "支持阿里云百炼 Coding Plan 国内版与国际版（sk-sp-* Key + Coding UA），可一键同步本机配置或批量粘贴。"
                            : category === "amazon-quick"
                          ? `推荐优先使用「一键同步本机客户端 / Outpost」自动导入本机 ${brandLabel} 登录态，亦支持官方隔离窗口或批量粘贴凭证。`
                          : category === "quwork"
                            ? "推荐优先使用「一键同步本机客户端」自动导入本机微服 QuWork 桌面端会话，亦支持官方隔离窗口或批量粘贴凭证。"
                            : category === "loomy"
                              ? "推荐使用原生微信扫码或手机验证码登录入池，也可一键同步本机 Loomy 客户端或批量粘贴凭证。"
                              : category === "raccoon"
                                ? "推荐使用官方桌面回环授权窗口或原生微信扫码登录入池，也可一键同步本机客户端或批量粘贴。"
                                : "推荐使用官方隔离窗口登录直捕凭证入池，也可一键同步本机客户端或批量粘贴多号凭证。"}
              </p>
            </div>
            <div className="prov-pool-empty-acts">
              {isOpencodeZen ? (
                <button
                  type="button"
                  className="ti-key is-sm is-ink"
                  disabled={enablingZenFree || syncingLocal}
                  onClick={() => void enableZenFreePool()}
                >
                  {enablingZenFree ? <Spinner /> : <Icon name="globe" size={13} />}
                  <span>{enablingZenFree ? "启用中…" : "启用 Zen 免费公共池"}</span>
                </button>
              ) : null}
              {preferLocalSyncPrimary && canLocalHarvest ? (
                <button
                  type="button"
                  className="ti-key is-sm is-ink"
                  disabled={syncingLocal}
                  onClick={() => void syncLocalClient()}
                >
                  {syncingLocal ? <Spinner /> : <Icon name="download" size={13} />}
                  <span>{syncingLocal ? "同步中…" : localSyncButtonLabel}</span>
                </button>
              ) : null}
              {hasDoubaoQr ? (
                <button
                  type="button"
                  className="ti-key is-sm is-ink"
                  onClick={() => {
                    setQuickOpen(false);
                    setQrOpen(true);
                  }}
                >
                  <Icon name="external" size={13} />
                  <span>隔离窗口 / 扫码登录</span>
                </button>
              ) : isDeviceOauthPool ? (
                <button
                  type="button"
                  className="ti-key is-sm is-ink"
                  onClick={() => {
                    setQuickOpen(false);
                    setDeviceOpen(true);
                  }}
                >
                  <Icon name="qr" size={13} />
                  <span>设备码登录（免装 CLI）</span>
                </button>
              ) : hasWebviewPool ? (
                <button
                  type="button"
                  className={`ti-key is-sm${preferLocalSyncPrimary ? "" : " is-ink"}`}
                  onClick={() => {
                    setQuickOpen(false);
                    setWebviewOpen(true);
                  }}
                >
                  <Icon name={category === "loomy" ? "qr" : "external"} size={13} />
                  <span>{webviewButtonLabel}</span>
                </button>
              ) : null}
              {!preferLocalSyncPrimary && canLocalHarvest ? (
                <button
                  type="button"
                  className="ti-key is-sm"
                  disabled={syncingLocal || enablingZenFree || (category === "doubao" && probingDoubao)}
                  onClick={() => void syncLocalClient()}
                >
                  {syncingLocal ? <Spinner /> : <Icon name="download" size={13} />}
                  <span>{syncingLocal ? "同步中…" : localSyncButtonLabel}</span>
                </button>
              ) : null}
            </div>
          </div>
        ) : (
          <Empty
            icon="key"
            title="还没有 API 渠道"
            action={
              <div style={{ display: "flex", gap: 8, flexWrap: "wrap", justifyContent: "center" }}>
                <button type="button" className="btn btn-primary" onClick={() => setQuickOpen(true)}>
                  <Icon name="plus" size={14} />
                  {`预设批量导入（${BATCH_API_PRESETS.length} 个预设）`}
                </button>
                <button type="button" className="btn btn-soft" onClick={() => setModal(null)}>
                  手动添加单个 API 渠道
                </button>
              </div>
            }
          >
            {`支持 DeepSeek / Google AI Studio / 火山方舟 Coding Plan / 硅基流动 / OpenRouter / NVIDIA NIM / Groq / 魔搭 / 本地 Ollama 等 ${BATCH_API_PRESETS.length} 个高性价比预设。`}
          </Empty>
        )
      ) : shown.length === 0 ? (
        <Empty
          icon={null}
          title={`没有对得上的${brandLabel}`}
          action={
            <div style={{ display: "flex", gap: 8, flexWrap: "wrap", justifyContent: "center" }}>
              <button
                type="button"
                className="btn btn-sm"
                onClick={() => {
                  setQuery("");
                  setFormat("all");
                  setView("all");
                }}
              >
                清除筛选
              </button>
            </div>
          }
        >
          换个关键词或清除筛选条件试试。
        </Empty>
      ) : (
        <div className="accts">
          {shown.map((p) => {
            const pCat = categoryOf(p);
            const plat = pCat === "presets" ? "provider" : pCat;
            const info = riskMap.getRiskInfo(plat, p.id, p.name);
            const daily = dailyFor(p);
            return (
              <ProviderCard
                key={p.id}
                p={p}
                poolCategory={pCat}
                status={status}
                state={stateOf(p)}
                ping={pings[p.id]}
                pinging={pinging.has(p.id)}
                highlighted={p.id === selectedId}
                boundProxyName={info.boundProxyName}
                machinePinned={info.machinePinned}
                strictIsolation={info.strictIsolation}
                clientSurface={clientSurfaces[p.id] ?? null}
                isDailyCapable={isQuotaCapable}
                dailyEntries={daily.todayEntries}
                latestBalance={daily.latestBalance}
                latestSummary={daily.latestSummary}
                quotaSyncing={syncingCardQuota.has(p.id)}
                onSyncQuota={isQuotaCapable ? () => void syncCardQuota(p) : undefined}
                onOpen={() => setSelectedId(p.id)}
                onPing={() => void ping(p)}
                onChanged={reloadStatus}
              />
            );
          })}
        </div>
      )}

      {selected ? (
        <ProviderDrawer
          provider={selected}
          status={status}
          state={stateOf(selected)}
          ping={pings[selected.id]}
          pinging={pinging.has(selected.id)}
          syncingModels={syncingModels.has(selected.id)}
          dailyCapable={isQuotaCapable}
          dailyEntries={selectedDaily.recentEntries}
          latestBalance={selectedDaily.latestBalance}
          clientSurface={clientSurfaces[selected.id] ?? null}
          onClientSurfaceChanged={(id, nextSurface) => {
            setClientSurfaces((prev) => {
              const next = { ...prev, [id]: nextSurface };
              cachedClientSurfaces = next;
              return next;
            });
          }}
          onDailyRefreshed={reloadDailyLedger}
          onClose={() => setSelectedId(null)}
          onPing={() => void ping(selected)}
          onSyncModels={() => void syncProviderModels(selected)}
          onEdit={() => setModal(selected)}
          onChanged={load}
          onStatusChanged={statusChanged}
          onConnect={() => {
            const selCat = categoryOf(selected);
            const ch = selCat === "presets" ? "provider" : selCat;
            onGo(
              go("connect", {
                channel: ch,
                model: primaryModel(selected) ? `${ch}/${primaryModel(selected)}` : undefined,
              }),
            );
          }}
        />
      ) : null}

      {modal !== "closed" ? (
        <KeyProviderModal
          initial={modal}
          defaultCategory={category}
          status={status}
          onClose={() => setModal("closed")}
          onSaved={(p, pick) => void saved(p, pick, modal === null)}
        />
      ) : null}
    </>
  );
}

function BatchPastePanel({
  header,
  hint,
  placeholder,
  value,
  onChange,
  risk,
  onRiskChange,
  proxyNodes,
  strictIsolation,
  busy,
  submitLabel,
  onSubmit,
  extraAction,
}: {
  header?: ReactNode;
  hint: string;
  placeholder: string;
  value: string;
  onChange: (next: string) => void;
  risk: RiskPreselectValue;
  onRiskChange: (next: RiskPreselectValue) => void;
  proxyNodes: import("../../ipc/types").ProxyNode[];
  strictIsolation: boolean;
  busy: boolean;
  submitLabel: string;
  onSubmit: () => void;
  extraAction?: ReactNode;
}) {
  return (
    <div className="prov-brand-drawer">
      {header ? <div className="prov-quick-head">{header}</div> : null}
      <p className="prov-quick-hint">{hint}</p>
      <textarea
        className="input mono prov-quick-area"
        rows={3}
        spellCheck={false}
        value={value}
        onChange={(e) => onChange(e.target.value)}
        placeholder={placeholder}
      />
      <RiskPreselectRow
        value={risk}
        onChange={onRiskChange}
        nodes={proxyNodes}
        strictIsolation={strictIsolation}
        disabled={busy}
        compact
      />
      <div className="prov-quick-foot">
        <span className="prov-quick-note">
          含复杂/脏 JSON 或需要防封号预检？请使用顶栏「导入 / 导出」。
        </span>
        <div className="prov-brand-drawer-acts">
          {extraAction}
          <button
            type="button"
            className="ti-key is-sm is-ink"
            disabled={busy || !value.trim()}
            onClick={onSubmit}
          >
            {busy ? <Spinner /> : <Icon name="plus" size={13} />}
            <span>{busy ? "导入中…" : submitLabel}</span>
          </button>
        </div>
      </div>
    </div>
  );
}

function ProviderCard({
  p,
  poolCategory,
  status,
  state,
  ping,
  pinging,
  highlighted,
  boundProxyName,
  machinePinned,
  strictIsolation,
  clientSurface = null,
  isDailyCapable = false,
  dailyEntries = [],
  latestBalance = null,
  latestSummary = null,
  quotaSyncing = false,
  onSyncQuota,
  onOpen,
  onPing,
  onChanged,
}: {
  p: KeyProvider;
  poolCategory: ProviderCategory;
  status: GatewayStatus | null;
  state: GatewayCandidateState | null;
  ping: ProviderPingResult | undefined;
  pinging: boolean;
  highlighted: boolean;
  boundProxyName: string | null;
  machinePinned: boolean;
  strictIsolation: boolean;
  clientSurface?: string | null;
  isDailyCapable?: boolean;
  dailyEntries?: DailyActionLedgerEntry[];
  latestBalance?: string | null;
  latestSummary?: string | null;
  quotaSyncing?: boolean;
  onSyncQuota?: () => void;
  onOpen: () => void;
  onPing: () => void;
  onChanged: () => Promise<void>;
}) {
  const health = p.enabled ? providerHealth(state) : null;
  const failed = ping && !ping.ok ? ping : null;
  const tone = !p.enabled ? "none" : failed || health?.tone === "bad" ? "bad" : health?.tone === "warn" ? "warn" : "ok";
  const isBuiltinPool = isBuiltinPoolCategory(poolCategory);
  const poolTitle = isBuiltinPool ? brandTitleOf(poolCategory) : null;
  const checkedInToday = dailyEntries.some(
    (e) =>
      e.actionId !== "credits_sync" &&
      e.actionId !== "quota_sync" &&
      (e.status === "done" || e.status === "already_done"),
  );
  const quotaSyncedToday = dailyEntries.some(
    (e) =>
      (e.actionId === "credits_sync" || e.actionId === "quota_sync") &&
      (e.status === "done" || e.status === "already_done"),
  );
  const todayFailEntry = dailyEntries.find(
    (e) => e.status === "error" || e.status === "auth_expired",
  );
  const rewardDelta = dailyEntries.find((e) => e.rewardDelta?.trim())?.rewardDelta?.trim() ?? null;
  const balanceText = dailyEntries.map(entryBalanceOf).find((v): v is string => Boolean(v)) ?? latestBalance;
  const dailyTooltip =
    dailyEntries.map((e) => `${e.actionLabel}: ${e.summary || e.status}`).join(" · ") ||
    latestSummary ||
    "";

  const kv = (
    <>
      {isDailyCapable ? (
        <div>
          <span>额度</span>
          <b
            className={balanceText ? "mono" : undefined}
            style={{
              color: balanceText ? "var(--ok)" : "var(--color-faint)",
              fontWeight: balanceText ? 600 : 400,
            }}
            title={dailyTooltip || "点击右侧「查额度」只读检测实时余额"}
          >
            {balanceText || (latestSummary ? latestSummary : "未检测（点右侧刷新）")}
          </b>
        </div>
      ) : null}
      <div>
        <span>连通</span>
        <b title={ping?.ok ? `${ping.r.model} · ${fmtMs(ping.r.durationMs)}` : "还没测过"}>
          {ping?.ok ? fmtMs(ping.r.durationMs) : "—"}
        </b>
      </div>
      <div>
        <span>模型 · {p.models.length}</span>
        <div className="chip-row">
          {p.models.slice(0, 3).map((m) => (
            <span key={m} className="chip" title={m}>
              {m.length > 18 ? `${m.slice(0, 16)}…` : m}
            </span>
          ))}
          {p.models.length > 3 ? (
            <span className="chip" title={p.models.slice(3).join("、")}>
              +{p.models.length - 3}
            </span>
          ) : null}
        </div>
      </div>
    </>
  );

  const riskChips = (
    <AccountRiskBadges
      boundProxyName={boundProxyName}
      machinePinned={machinePinned}
      strictIsolation={strictIsolation}
    />
  );
  const surfaceBadge = clientSurfaceBadge(p.apiFormat, clientSurface);

  return (
    <GatewayCard
      logo={<ChannelLogo id={isBuiltinPool ? poolCategory : "provider"} size={14} />}
      title={p.name}
      plan={formatLabel(p.apiFormat)}
      planClass="plan"
      current={state?.kind === "current"}
      currentLabel="当前主用"
      badges={!p.enabled ? <span className="pill pill-quiet">已暂停</span> : undefined}
      dimmed={!p.enabled}
      highlighted={highlighted}
      tone={tone}
      compact
      kv={failed ? undefined : kv}
      emptyState={failed ? { title: "连不上", hint: failed.error, tone: "bad" } : undefined}
      spend={
        <span className="qf-meta">
          <span className="mono">{hostOf(p.baseUrl)}</span>
          {p.keyTail ? (
            <>
              <i className="qf-sep">·</i>
              <span className="mono">••••{p.keyTail}</span>
            </>
          ) : null}
        </span>
      }
      problem={health && health.tone !== "ok" ? health.text : null}
      refreshing={pinging}
      refreshLabel="测连通"
      extraActions={
        isDailyCapable && onSyncQuota ? (
          <button
            type="button"
            className="ti-key is-sm"
            style={{ height: 24, padding: "0 7px", fontSize: 11, gap: 4 }}
            disabled={quotaSyncing || !p.enabled}
            title={p.enabled ? "只读查询此账号的实时额度/积分余额" : "账号已暂停，启用后可查询额度"}
            onClick={(e) => {
              e.stopPropagation();
              onSyncQuota();
            }}
          >
            <Icon name="refresh" size={11} className={quotaSyncing ? "is-spinning" : undefined} />
            <span>{quotaSyncing ? "查询中" : "查额度"}</span>
          </button>
        ) : undefined
      }
      chips={
        <span className="prov-card-chips">
          {isBuiltinPool ? (
            <span className={`pill${p.enabled ? " pill-ok" : " pill-quiet"}`}>
              {poolTitle}号池 · {p.enabled ? "已参战" : "未参战"}
            </span>
          ) : (
            <ChannelChips
              status={status}
              platform="provider"
              platformLabel="供应商"
              accountId={p.id}
              addable={p.enabled}
              unit="家"
              onChanged={onChanged}
            />
          )}
          {checkedInToday ? (
            <span className="pill pill-ok" title={dailyTooltip || "今日已完成签到"}>
              今日已签{rewardDelta ? ` ${rewardDelta}` : ""}
            </span>
          ) : quotaSyncedToday ? (
            <span className="pill pill-ok" title={dailyTooltip || "今日已刷新活跃与额度"}>
              已刷新活跃
            </span>
          ) : todayFailEntry ? (
            <span
              className="prov-risk-chip is-warn"
              title={todayFailEntry.summary || todayFailEntry.status}
            >
              {todayFailEntry.status === "auth_expired" ? "凭证过期" : "同步异常"}
            </span>
          ) : null}
          {isDailyCapable ? (
            <span
              className={`prov-risk-chip${balanceText ? " is-daily" : ""}`}
              title={dailyTooltip || (balanceText ? `最新积分/额度：${balanceText}` : "点击右侧「查额度」检测余额")}
            >
              {balanceText ? `额度：${balanceText}` : "额度：未检测"}
            </span>
          ) : null}
          {surfaceBadge ? (
            <span className="prov-risk-chip is-bound" title={surfaceBadge.title}>
              {surfaceBadge.label}
            </span>
          ) : null}
          {riskChips}
        </span>
      }
      onOpen={onOpen}
      onRefresh={onPing}
    />
  );
}
