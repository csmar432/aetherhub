/**
 * 统一隔离 WebView 登录面板（跨平台 macOS WKWebView + Windows WebView2）。
 *
 * - 独立无痕 Cookie + 窗口级代理直通，登录成功后由 Rust 自动捕获 Cookie/Token 并入库；
 * - 同时监听 `webview-login://update` 实时推送与 2s `webviewLoginStatus` 兜底轮询，防止事件丢包；
 * - 支持由父组件托管 `risk` / `accountName` / `realm`（避免重复渲染两行风控预选控件）。
 */
import { useCallback, useEffect, useRef, useState } from "react";
import { errorText, gateway, onWebviewLoginUpdate } from "../../ipc/api";
import type { ProxyNode, WebviewLoginStatusView } from "../../ipc/types";
import { gatewayChanged } from "../../relay/gatewayBus";
import { Icon, Spinner } from "../../ui/primitives";
import { Segmented } from "../../ui/Segmented";
import { toast } from "../../ui/toast";
import {
  DEFAULT_RISK_PRESELECT,
  RiskPreselectRow,
  type RiskPreselectValue,
} from "./RiskPreselectRow";

const REALM_PLATFORMS = new Set(["workbuddy", "trae", "zcode", "qoder"]);

/** 支持登录成功后静默触发一次只读额度同步的内置号池。 */
const DAILY_QUOTA_PLATFORMS = new Set([
  "doubao",
  "workbuddy",
  "trae",
  "loomy",
  "raccoon",
  "codearts",
  "quwork",
  "kimicode",
  "qwen-code",
  "iflow",
  "bailian-coding",
  "opencode-zen",
]);

function isActiveWebviewStatus(status?: string | null): boolean {
  return status === "open" || status === "waiting" || status === "capturing";
}

const REALM_ITEMS: Array<{ value: string; label: string }> = [
  { value: "cn", label: "国内版 CN" },
  { value: "intl", label: "国际版 INTL" },
];

export const WORKBUDDY_SURFACE_ITEMS: Array<{ value: string; label: string }> = [
  { value: "codebuddy-cli", label: "CodeBuddy CLI（推荐默认）" },
  { value: "workbuddy", label: "WorkBuddy 桌面端" },
  { value: "codebuddy-ide", label: "CodeBuddy IDE" },
];

export const TRAE_SURFACE_ITEMS: Array<{ value: string; label: string }> = [
  { value: "trae-ide", label: "Trae IDE" },
  { value: "trae-solo", label: "Trae SOLO" },
];

function defaultPlatformDescription(platform: string): string {
  switch (platform) {
    case "amazon-quick":
      return "将在独立无痕窗口打开 quick.aws.com 控制台用于手动查看与检查（暂不自动捕获会话凭证），推荐优先使用上方「一键同步本机客户端 / Outpost」自动导入本机登录态，或复制凭证后批量粘贴。";
    case "workbuddy":
      return "通过官方 OAuth / 桌面回环授权流程在独立无痕窗口登录（走所选节点与独立 Cookie），授权完成后自动换取凭证并按所选出口身份入池，不触碰本机客户端登录态。";
    case "trae":
      return "通过字节 Trae 官方回环 OAuth 授权流程在独立无痕窗口登录（兼容国内版 / 国际版与 Trae IDE / SOLO 出口），授权完成后自动换取凭证并入池。";
    case "codearts":
      return "通过华为云 CodeArts 官方 OAuth 授权流程在独立无痕窗口登录，授权回调后自动捕获凭证并入池（无需手动复制 AK/SK 或 API Key）。";
    case "raccoon":
      return "通过商汤小浣熊官方桌面回环授权窗口在独立无痕环境中完成登录（走所选代理节点），授权回调后自动捕获凭证并入池。";
    case "qwen-code":
      return "可通过「设备码登录（免装 CLI）」完成 RFC 8628 OAuth 授权，或在独立无痕窗口登录 Qwen 账号后自动捕获凭证入池。";
    case "iflow":
      return "将在独立无痕窗口打开心流 iFlow 官方登录页（走所选代理节点与独立 Cookie），登录成功后自动捕获 BXAuth 会话并换取 API Key 入池，不触碰本机客户端登录态。";
    default:
      return "独立无痕 Cookie + 窗口级代理直通，不触碰本机客户端登录态。支持扫码、手机验证码、密码与人机滑块，登录成功后自动抓取并入库。";
  }
}

function normalizeRealm(raw?: string): "cn" | "intl" {
  const v = (raw ?? "").trim().toLowerCase();
  if (v === "intl" || v === "global" || v === "zai" || v === "en") return "intl";
  return "cn";
}

export interface WebviewLoginPanelProps {
  /** 平台标识（如 `doubao` / `catpaw` / `raccoon` / `loomy` / `quwork` / `workbuddy` / `trae` / `iflow` / `qwen-code` / `zcode` / `qoder`）。 */
  platform: string;
  /** 界面展示名（用于提示文案）。 */
  platformLabel?: string;
  /** 外部托管的备注名；不传则由组件内部维护。 */
  accountName?: string;
  onAccountNameChange?: (next: string) => void;
  /** 父容器已渲染备注名输入框时设为 true，避免重复。 */
  hideAccountName?: boolean;
  /** 外部托管的站点版本（`cn` / `intl`）。 */
  realm?: string;
  onRealmChange?: (next: string) => void;
  /** 显式隐藏站点版本切换。 */
  hideRealm?: boolean;
  /** 外部托管的协议出口身份（WorkBuddy / Trae）。 */
  clientSurface?: string;
  onClientSurfaceChange?: (next: string) => void;
  /** 外部托管的风控预选状态；不传则组件内部维护。 */
  risk?: RiskPreselectValue;
  onRiskChange?: (next: RiskPreselectValue) => void;
  /** 父容器已渲染 `<RiskPreselectRow />` 时设为 true，保证零重复行。 */
  hideRiskRow?: boolean;
  proxyNodes?: ProxyNode[];
  strictIsolation?: boolean;
  /** 可选自定义授权链接（OAuth 隔离模式）。 */
  authorizeUrl?: string | null;
  oauthSessionId?: string | null;
  /** 递增此值可由外部一键立即拉起隔离登录窗口（如豆包 2046 一键切换）。 */
  autoLaunchNonce?: number;
  /** 自定义引导文案。 */
  description?: string;
  /** 主按钮文案，默认「打开官方隔离登录窗口」。 */
  buttonLabel?: string;
  /** 登录捕获完成并入库后的回调。 */
  onSuccess?: (status: WebviewLoginStatusView) => void | Promise<void>;
  /** 可选关闭按钮回调（渲染在顶部右侧）。 */
  onClose?: () => void;
}

export function WebviewLoginPanel({
  platform,
  platformLabel,
  accountName: accountNameProp,
  onAccountNameChange,
  hideAccountName = false,
  realm: realmProp,
  onRealmChange,
  hideRealm = false,
  clientSurface: clientSurfaceProp,
  onClientSurfaceChange,
  risk: riskProp,
  onRiskChange,
  hideRiskRow = false,
  proxyNodes,
  strictIsolation,
  authorizeUrl,
  oauthSessionId,
  autoLaunchNonce = 0,
  description,
  buttonLabel = "打开官方隔离登录窗口",
  onSuccess,
  onClose,
}: WebviewLoginPanelProps) {
  const normalizedPlatform = platform.trim().toLowerCase();
  const supportsRealm = !hideRealm && REALM_PLATFORMS.has(normalizedPlatform);
  const surfaceItems =
    normalizedPlatform === "workbuddy"
      ? WORKBUDDY_SURFACE_ITEMS
      : normalizedPlatform === "trae"
        ? TRAE_SURFACE_ITEMS
        : null;
  const defaultSurface =
    normalizedPlatform === "workbuddy"
      ? "codebuddy-cli"
      : normalizedPlatform === "trae"
        ? "trae-ide"
        : "";
  const label = platformLabel || platform;

  const [localName, setLocalName] = useState("");
  const [localRealm, setLocalRealm] = useState<"cn" | "intl">("cn");
  const [localSurface, setLocalSurface] = useState<string>(defaultSurface);
  const [localRisk, setLocalRisk] = useState<RiskPreselectValue>(DEFAULT_RISK_PRESELECT);

  useEffect(() => {
    setLocalSurface(defaultSurface);
  }, [defaultSurface]);

  const accountName = accountNameProp !== undefined ? accountNameProp : localName;
  const setAccountName = onAccountNameChange ?? setLocalName;
  const realm = realmProp !== undefined ? normalizeRealm(realmProp) : localRealm;
  const setRealm = (next: string) => {
    const norm = normalizeRealm(next);
    if (onRealmChange) onRealmChange(norm);
    else setLocalRealm(norm);
  };
  const clientSurface = surfaceItems
    ? (clientSurfaceProp !== undefined && clientSurfaceProp.trim()
        ? clientSurfaceProp.trim()
        : localSurface || defaultSurface)
    : "";
  const setClientSurface = (next: string) => {
    if (onClientSurfaceChange) onClientSurfaceChange(next);
    else setLocalSurface(next);
  };
  const risk = riskProp ?? localRisk;
  const setRisk = onRiskChange ?? setLocalRisk;

  const [starting, setStarting] = useState(false);
  const [cancelling, setCancelling] = useState(false);
  const [session, setSession] = useState<WebviewLoginStatusView | null>(null);
  const [launchError, setLaunchError] = useState<string | null>(null);

  const sessionIdRef = useRef<string | null>(null);
  sessionIdRef.current = session?.sessionId ?? null;
  const sessionStatusRef = useRef<string | null>(null);
  sessionStatusRef.current = session?.status ?? null;
  const notifiedSessionRef = useRef<string | null>(null);
  const onSuccessRef = useRef(onSuccess);
  onSuccessRef.current = onSuccess;

  const isActive = isActiveWebviewStatus(session?.status);

  const triggerQuotaSyncAfterLogin = useCallback(
    (status: WebviewLoginStatusView) => {
      if (!DAILY_QUOTA_PLATFORMS.has(normalizedPlatform)) return;
      void gateway
        .keepaliveRunDailyNow(normalizedPlatform, "credits_sync", status.accountId ?? null)
        .then(() => {
          gatewayChanged();
        })
        .catch(() => {});
    },
    [normalizedPlatform],
  );

  const handleUpdate = useCallback(
    (next: WebviewLoginStatusView) => {
      if (!sessionIdRef.current || next.sessionId !== sessionIdRef.current) return;
      setSession(next);
      if (next.status === "completed" && notifiedSessionRef.current !== next.sessionId) {
        notifiedSessionRef.current = next.sessionId;
        triggerQuotaSyncAfterLogin(next);
        void onSuccessRef.current?.(next);
      }
    },
    [triggerQuotaSyncAfterLogin],
  );

  // 实时监听 Rust 推送事件
  useEffect(() => {
    let alive = true;
    let unlisten: (() => void) | null = null;
    void onWebviewLoginUpdate((st) => {
      if (!alive) return;
      handleUpdate(st);
    }).then((fn) => {
      if (alive) unlisten = fn;
      else fn();
    });
    return () => {
      alive = false;
      unlisten?.();
    };
  }, [handleUpdate]);

  // 2s 安全兜底轮询，防止极端情况下丢事件
  useEffect(() => {
    if (!session || !isActive) return;
    const sid = session.sessionId;
    let alive = true;
    const timer = window.setInterval(() => {
      void gateway
        .webviewLoginStatus(sid)
        .then((st) => {
          if (alive) handleUpdate(st);
        })
        .catch(() => {});
    }, 2000);
    return () => {
      alive = false;
      window.clearInterval(timer);
    };
  }, [session, isActive, handleUpdate]);

  const generationRef = useRef(0);

  // 组件卸载或切换平台时释放活跃窗口会话并重置视图态
  useEffect(() => {
    setStarting(false);
    setSession(null);
    setLaunchError(null);
    return () => {
      generationRef.current += 1;
      const sid = sessionIdRef.current;
      const st = sessionStatusRef.current;
      if (sid && isActiveWebviewStatus(st)) {
        void gateway.webviewLoginCancel(sid).catch(() => {});
      }
    };
  }, [normalizedPlatform]);

  const start = useCallback(
    async (overrideAccountName?: string) => {
      if (starting) return;
      const gen = ++generationRef.current;
      if (sessionIdRef.current && isActiveWebviewStatus(sessionStatusRef.current)) {
        const prevId = sessionIdRef.current;
        sessionIdRef.current = null;
        await gateway.webviewLoginCancel(prevId).catch(() => {});
        if (generationRef.current !== gen) return;
      }
      setStarting(true);
      setLaunchError(null);
      notifiedSessionRef.current = null;
      const effectiveName = (
        overrideAccountName !== undefined ? overrideAccountName : accountName
      ).trim();
      try {
        const view = await gateway.webviewLoginStart({
          platform: normalizedPlatform,
          accountName: effectiveName || null,
          realm: supportsRealm ? realm : null,
          clientSurface: surfaceItems ? clientSurface : null,
          proxyNodeId: risk.proxyNodeId.trim() || null,
          autoPinMachineId: risk.autoPinMachineId,
          authorizeUrl: authorizeUrl ?? null,
          oauthSessionId: oauthSessionId ?? null,
        });
        if (generationRef.current !== gen) {
          if (isActiveWebviewStatus(view.status)) {
            void gateway.webviewLoginCancel(view.sessionId).catch(() => {});
          }
          return;
        }
        sessionIdRef.current = view.sessionId;
        setSession(view);
        if (view.status === "completed" && notifiedSessionRef.current !== view.sessionId) {
          notifiedSessionRef.current = view.sessionId;
          triggerQuotaSyncAfterLogin(view);
          void onSuccessRef.current?.(view);
        }
      } catch (err) {
        if (generationRef.current !== gen) return;
        const msg = errorText(err);
        setLaunchError(msg);
        toast.error(`打开 ${label} 隔离登录窗口失败`, { detail: msg });
      } finally {
        if (generationRef.current === gen) {
          setStarting(false);
        }
      }
    },
    [
      starting,
      normalizedPlatform,
      accountName,
      supportsRealm,
      realm,
      surfaceItems,
      clientSurface,
      risk.proxyNodeId,
      risk.autoPinMachineId,
      authorizeUrl,
      oauthSessionId,
      label,
      triggerQuotaSyncAfterLogin,
    ],
  );

  const startRef = useRef(start);
  startRef.current = start;
  const lastAutoNonceRef = useRef(0);

  useEffect(() => {
    if (autoLaunchNonce === 0) {
      lastAutoNonceRef.current = 0;
      return;
    }
    if (autoLaunchNonce > 0 && autoLaunchNonce !== lastAutoNonceRef.current) {
      lastAutoNonceRef.current = autoLaunchNonce;
      void startRef.current();
    }
  }, [autoLaunchNonce]);

  async function cancel() {
    const sid = session?.sessionId;
    if (!sid) return;
    setCancelling(true);
    try {
      await gateway.webviewLoginCancel(sid);
      setSession((prev) =>
        prev && prev.sessionId === sid
          ? { ...prev, status: "cancelled", message: "已取消并关闭隔离登录窗口。" }
          : prev,
      );
    } catch (err) {
      toast.error("关闭隔离窗口失败", { detail: errorText(err) });
    } finally {
      setCancelling(false);
    }
  }

  const showControlsRow = !hideAccountName || supportsRealm || Boolean(surfaceItems) || Boolean(onClose);

  return (
    <div
      className="prov-doubao-sms"
      style={{ gap: 10 }}
      aria-label={`${label} 官方隔离登录面板`}
    >
      {showControlsRow ? (
        <div className="prov-doubao-login-head">
          {supportsRealm ? (
            <Segmented<string>
              size="sm"
              label={`${label} 站点版本`}
              value={realm}
              onChange={setRealm}
              items={REALM_ITEMS.map((item) => ({
                ...item,
                disabled: starting || isActive,
              }))}
            />
          ) : null}
          {surfaceItems ? (
            <Segmented<string>
              size="sm"
              label={`${label} 协议出口身份`}
              value={clientSurface}
              onChange={setClientSurface}
              items={surfaceItems.map((item) => ({
                ...item,
                disabled: starting || isActive,
              }))}
            />
          ) : null}
          {!hideAccountName ? (
            <input
              type="text"
              className="input prov-doubao-name-input"
              value={accountName}
              onChange={(e) => setAccountName(e.target.value)}
              placeholder={`可选：${label} 账号备注名（留空自动命名）`}
              disabled={starting || isActive}
              spellCheck={false}
            />
          ) : null}
          {onClose ? (
            <button
              type="button"
              className="ti-key is-sm is-icon is-quiet"
              style={{ marginLeft: "auto" }}
              aria-label="关闭隔离登录面板"
              title="关闭"
              onClick={() => {
                if (isActive && session?.sessionId) {
                  void gateway.webviewLoginCancel(session.sessionId).catch(() => {});
                }
                onClose();
              }}
            >
              <Icon name="close" size={12} />
            </button>
          ) : null}
        </div>
      ) : null}

      {normalizedPlatform === "workbuddy" ? (
        <p className="prov-quick-hint" style={{ margin: 0 }}>
          号池默认推荐 CodeBuddy CLI 出口（免本地设备令牌风控，兼容 WorkBuddy / CodeBuddy 账号），也支持随时切回桌面端或 IDE 出口。
        </p>
      ) : null}

      {!hideRiskRow ? (
        <RiskPreselectRow
          value={risk}
          onChange={setRisk}
          nodes={proxyNodes}
          strictIsolation={strictIsolation}
          disabled={starting || isActive}
          compact
          title="登录出口与风控锁定"
        />
      ) : null}

      {isActive && session ? (
        <div
          style={{
            display: "flex",
            flexDirection: "column",
            gap: 8,
            padding: "10px 12px",
            borderRadius: 8,
            border: "1px solid var(--accent-line)",
            background: "var(--accent-soft)",
          }}
        >
          <div style={{ display: "flex", alignItems: "center", gap: 8, fontSize: 12.5, color: "var(--color-ink)" }}>
            <Spinner />
            <span className="chn-dot is-ok" aria-hidden />
            <span style={{ fontWeight: 550 }}>
              {session.status === "capturing"
                ? "正在校验凭证并写入号池…"
                : session.mode === "assisted_console"
                  ? "隔离控制台窗口已打开"
                  : session.status === "waiting"
                    ? "正在等待登录态稳定与校验…"
                    : "等待在官方隔离窗口内完成登录…"}
            </span>
          </div>
          <p className="prov-quick-hint" style={{ margin: 0, color: "var(--color-ink-2)" }}>
            {session.message?.trim()
              ? session.message
              : session.status === "capturing"
                ? "已检测到登录凭证，正在校验并写入号池…"
                : session.mode === "assisted_console"
                  ? "已弹出官方独立无痕控制台窗口，请完成登录后创建并复制凭证返回粘贴。"
                  : "已弹出官方独立无痕窗口（已走所选节点与独立 Cookie）——请直接完成扫码、手机验证码或滑块验证，登录成功后自动抓取并入库。"}
          </p>
          <div style={{ display: "flex", alignItems: "center", gap: 8, flexWrap: "wrap" }}>
            <button
              type="button"
              className="ti-key is-sm"
              disabled={cancelling}
              onClick={() => void cancel()}
            >
              {cancelling ? <Spinner /> : <Icon name="close" size={12} />}
              <span>取消并关闭窗口</span>
            </button>
          </div>
        </div>
      ) : session?.status === "completed" ? (
        <div
          style={{
            display: "flex",
            flexWrap: "wrap",
            alignItems: "center",
            justifyContent: "space-between",
            gap: 8,
            padding: "9px 12px",
            borderRadius: 8,
            border: "1px solid color-mix(in srgb, var(--ok) 42%, var(--color-line))",
            background: "color-mix(in srgb, var(--ok) 10%, transparent)",
            fontSize: 12.5,
            color: "var(--color-ink)",
          }}
        >
          <span style={{ display: "inline-flex", alignItems: "center", gap: 7, minWidth: 0 }}>
            <span style={{ color: "var(--ok)", display: "inline-flex" }}>
              <Icon name="check" size={14} />
            </span>
            <span>
              {session.accountName
                ? `已导入「${session.accountName}」并完成风控隔离绑定`
                : session.message || "登录成功，凭证已自动入库"}
            </span>
          </span>
          <button
            type="button"
            className="ti-key is-sm"
            disabled={starting}
            onClick={() => {
              setAccountName("");
              void start("");
            }}
          >
            <Icon name="plus" size={12} />
            <span>继续添加下一个号</span>
          </button>
        </div>
      ) : (
        <div style={{ display: "flex", flexDirection: "column", gap: 8 }}>
          {session?.status === "failed" || launchError ? (
            <div className="prov-doubao-sms-warn">
              <Icon name="alert" size={13} />
              <span>{launchError || session?.message || "隔离窗口登录未完成，请重试。"}</span>
              <button
                type="button"
                className="ti-key is-sm is-ink"
                disabled={starting}
                onClick={() => void start()}
              >
                {starting ? <Spinner /> : <Icon name="refresh" size={12} />}
                <span>重试</span>
              </button>
            </div>
          ) : session?.status === "cancelled" ? (
            <div
              style={{
                display: "flex",
                flexWrap: "wrap",
                alignItems: "center",
                justifyContent: "space-between",
                gap: 8,
                fontSize: 12,
                color: "var(--color-muted)",
              }}
            >
              <span>{session.message || "已取消本次隔离窗口登录。"}</span>
              <button
                type="button"
                className="ti-key is-sm is-ink"
                disabled={starting}
                onClick={() => void start()}
              >
                {starting ? <Spinner /> : <Icon name="external" size={12} />}
                <span>重新打开窗口</span>
              </button>
            </div>
          ) : (
            <p className="prov-quick-hint" style={{ margin: 0 }}>
              {description || defaultPlatformDescription(normalizedPlatform)}
            </p>
          )}

          {session?.status !== "failed" && !launchError && session?.status !== "cancelled" ? (
            <div style={{ display: "flex", alignItems: "center", gap: 8, flexWrap: "wrap" }}>
              <button
                type="button"
                className="ti-key is-sm is-ink"
                disabled={starting}
                onClick={() => void start()}
              >
                {starting ? <Spinner /> : <Icon name="external" size={12} />}
                <span>{starting ? "正在启动隔离窗口…" : buttonLabel}</span>
              </button>
            </div>
          ) : null}
        </div>
      )}
    </div>
  );
}
