/**
 * 接入 —— 把客户端接到本地网关上，并决定它走哪条通道、哪个模型。
 *
 * 先挑客户端，再给它配路由。客户端配置只写一次：地址是网关上它自己的口（`/client/claude`），
 * 模型按这里配的路由走——之后换通道、换模型点一下就生效，不用重写配置、不用重启客户端。
 * Claude Code 的四档（Sonnet / Opus / Haiku / Fable）可以分开配，比如后台标题、摘要走的 Haiku
 * 那档换成便宜的模型；档与档之间可以跨通道。
 *
 * 顶上一条客户端选择条同时是状态总览：每项一颗状态点，谁接好了、谁指着别处、谁的口令 / 端口
 * 已经和网关对不上。状态词和详情放在悬停提示与下面面板的头部，条本身不写字。
 * 「其他客户端」给 Cline、SDK 这类没有配置文件的：地址、口令、模型名手抄。
 *
 * 访问口令不常驻在界面上：配置里先摆占位，点「显示口令」或「复制」才去取（取过记活动日志，
 * 和账号凭证同一套规矩）；一键接入时口令根本不经过前端。
 */
import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { channelOfModel, defaultChannelId, isChannelId, localChannels, modelsOf, splitModelId, type LocalChannel, type LocalChannelId } from "../gateway/channels";
import { connect as connectApi, errorText, gateway as gatewayApi, meshGetStatus, crsr as crsrApi, type ConnectTool } from "../ipc/api";
import type { LocalModel, ModelVendor } from "../ipc/models";
import type { ClientRoute, ClientState, ConnectTest, CrsrStatus, DirectTakeoverStatus, GatewayStatus, MeshPeer, MeshStatus } from "../ipc/types";
import { ChannelSelect, routeBlockReason } from "../relay/ChannelPicker";
import { gatewayChanged, setGatewayRunning } from "../relay/gatewayBus";
import { Highlight } from "../relay/Highlight";
import { ModelPicker, type PickerOption } from "../relay/ModelPicker";
import {
  aiderConfigYaml,
  claudeSettings,
  clientEndpoint,
  clientModelId,
  clineFields,
  codexToml,
  continueYaml,
  droidSettingsJson,
  dshCredentialsYaml,
  dshPatchYaml,
  endpointOf,
  geminiEnv,
  geminiSettingsJson,
  gooseConfigYaml,
  gooseEnv,
  grokToml,
  KEY_PLACEHOLDER,
  LANG_LABEL,
  opencodeJson,
  piModelsJson,
  piSettingsJson,
  PROTOCOL_INFO,
  protocolBase,
  qwencodeEnv,
  qwencodeSettingsJson,
  sdkSnippet,
  shellLabel,
  type Endpoint,
  type Lang,
  type Protocol,
} from "../relay/snippets";
import { useRelay } from "../relay/useRelay";
import { VendorLogo } from "../relay/VendorLogo";
import { CLIENT_IDS, go, type ClientId, type ConnectTab, type Route } from "../shell/nav";
import { GatewayInspectorModal } from "../shell/GatewayPod";
import { ShellIcon } from "../shell/ShellIcon";
import { confirm } from "../ui/confirm";
import { homePath, IS_WEB_ADMIN } from "../ui/platform";
import { Banner, Icon, Modal, Spinner } from "../ui/primitives";
import { QrCodeSvg } from "../ui/QrCode";
import { Segmented, Tabs } from "../ui/Segmented";
import { Select, type SelectOption } from "../ui/Select";
import { T } from "../ui/terms";
import { toast } from "../ui/toast";
import { fmtMs } from "../ui/traffic";
import { ChannelsPage } from "./ChannelsPage";
import { RoutingPriorityPanel } from "./channels/RoutingPriorityPanel";
import { UnifiedPoolPanel } from "./channels/UnifiedPoolPanel";
import "./connect/connect.css";

type Pane = ClientId | "other";

interface ClientMeta {
  id: ClientId;
  label: string;
  /** 它对网关讲哪种方言。 */
  dialect: string;
  file: string;
  vendor?: ModelVendor;
  glyph: string;
}

const CLIENTS: Record<ClientId, ClientMeta> = {
  cursor: { id: "cursor", label: "Cursor IDE", dialect: "Connect-RPC", file: "cursor-agent-host/dist/main.js", vendor: "cursor", glyph: "⌘" },
  claude: { id: "claude", label: "Claude Code", dialect: "Anthropic", file: ".claude/settings.json", vendor: "anthropic", glyph: "C" },
  codex: { id: "codex", label: "Codex CLI", dialect: "Responses", file: ".codex/config.toml", vendor: "openai", glyph: "≥" },
  opencode: { id: "opencode", label: "OpenCode", dialect: "OpenAI", file: ".config/opencode/opencode.json", glyph: "○" },
  grok: { id: "grok", label: "Grok CLI", dialect: "Responses", file: ".grok/config.toml", vendor: "xai", glyph: "G" },
  pi: { id: "pi", label: "Pi", dialect: "OpenAI", file: ".pi/agent/models.json", glyph: "π" },
  dsh: { id: "dsh", label: "DeepSeek Harness", dialect: "OpenAI", file: ".dsh/profiles/web/cordis.patch.yml", glyph: "D" },
  gemini: { id: "gemini", label: "Gemini CLI", dialect: "Gemini v1beta", file: ".gemini/settings.json", vendor: "google", glyph: "✦" },
  qwencode: { id: "qwencode", label: "Qwen Code", dialect: "OpenAI", file: ".qwen/settings.json", vendor: "qwen-code", glyph: "Q" },
  droid: { id: "droid", label: "Factory Droid", dialect: "Anthropic", file: ".factory/settings.json", glyph: "F" },
  aider: { id: "aider", label: "Aider", dialect: "OpenAI", file: ".aider.conf.yml", glyph: "A" },
  goose: { id: "goose", label: "Goose", dialect: "OpenAI", file: ".config/goose/config.yaml", glyph: "g" },
};

/**
 * 每个客户端第一次配时的默认模型：Claude Code 优先 Claude 旗舰，Codex 系优先 GPT。
 * 按名字（去掉通道前缀）在所选通道的目录里找，找不到就取目录第一个。
 */
const PREFERRED: Record<ClientId, string[]> = {
  cursor: ["claude-sonnet-5", "claude-opus-5", "gpt-5.6-sol", "gpt-5.6-terra", "grok-4.7"],
  claude: [
    "claude-sonnet-5",
    "claude-opus-5-5",
    "claude-opus-5",
    "claude-fable-5-1",
    "claude-haiku-4-5",
    "gemini-4-argon",
    "gemini-3.8-flash-high",
  ],
  codex: ["gpt-6.2-sol", "gpt-6.2-astra", "gpt-6.1-sol", "gpt-6-astra", "gpt-6-sol", "gpt-5.6-sol"],
  opencode: ["gpt-6.2-sol", "gpt-6.1-sol", "gpt-6-astra", "claude-sonnet-5", "gemini-4-argon", "grok-4.7"],
  grok: ["grok-4.7", "grok-4.6", "grok-4.5", "grok-4-fast"],
  pi: ["claude-sonnet-5", "gpt-6.2-sol", "gpt-6.1-sol", "gpt-6-astra", "gemini-4-argon", "grok-4.7"],
  dsh: ["deepseek-v4-pro", "deepseek-v4-flash", "claude-sonnet-5", "gpt-6.2-sol", "gpt-6.1-sol", "gemini-4-argon"],
  gemini: ["gemini-2.5-pro", "gemini-2.5-flash", "gemini-3.8-flash", "gemini-4-argon"],
  qwencode: ["qwen3-coder-plus", "qwen3.8-coder-plus", "qwen3.8-max", "qwen3.8-flash", "coder-model"],
  droid: ["claude-sonnet-5", "claude-opus-5-5", "claude-opus-5", "claude-sonnet-4-6", "deepseek-v4-pro"],
  aider: ["claude-sonnet-5", "deepseek-v4-pro", "gpt-5.6-sol", "qwen3-coder-plus", "gemini-2.5-pro"],
  goose: ["claude-sonnet-5", "gpt-5.6-sol", "deepseek-v4-pro", "qwen3-coder-plus", "gemini-2.5-pro"],
};

/**
 * 第一次配时先看哪个平台的通道：Codex 天然配 ChatGPT 的号；有号才轮得到它。
 * 通道是用户建的，同一个平台可能有好几条，取这个平台排在最前、此刻能接的那条。
 */
const HOME_PLATFORM: Partial<Record<ClientId, string>> = {
  cursor: "cursor",
  codex: "chatgpt",
  qwencode: "qwen-code",
};

function pickDefault(client: ClientId, ids: string[], channels?: LocalChannel[]): string {
  const hit = PREFERRED[client].map((want) => ids.find((id) => splitModelId(id, channels).name === want)).find(Boolean);
  return hit ?? ids[0] ?? "";
}

/** 按名字给 Claude Code 另外三档挑个像样的：同一条通道里名字带 opus / haiku、flash、mini… 的。 */
function suggestRoles(ids: string[], main: string, channels?: LocalChannel[]): Pick<ClientRoute, "opus" | "haiku" | "fable"> {
  const find = (words: string[]) => ids.find((id) => id !== main && words.some((w) => splitModelId(id, channels).name.toLowerCase().includes(w))) ?? null;
  // 反重力等通道防 429 核心：后台辅助高频任务 (Haiku) 必须错开主力模型，绑定独立配额的轻量模型 (Flash-Low / Flash-Lite / Mini)
  const fastCandidate = ids.find((id) => {
    if (id === main) return false;
    const n = splitModelId(id, channels).name.toLowerCase();
    return (n.includes("flash-low") || n.includes("flash-lite") || n.includes("lite") || n.includes("haiku") || n.includes("mini") || n.includes("2.5-flash")) && !n.includes("thinking") && !n.includes("pro") && !n.includes("flash-high");
  }) ?? ids.find((id) => {
    if (id === main) return false;
    const n = splitModelId(id, channels).name.toLowerCase();
    return (n.includes("flash") || n.includes("lite") || n.includes("haiku") || n.includes("mini") || n.includes("air")) && !n.includes("thinking") && !n.includes("pro");
  });
  return {
    opus: find(["opus", "max", "pro", "thinking"]),
    haiku: fastCandidate ?? find(["haiku", "flash", "mini", "lite", "air", "fast"]),
    fable: find(["fable"]),
  };
}

/** 写进路由的模型一律带通道前缀；用户在框里手输了一个裸名，就归到当前选的通道。 */
function qualify(model: string, channel: LocalChannelId, channels?: LocalChannel[]): string {
  const m = model.trim();
  if (!m) return "";
  return splitModelId(m, channels).channel ? m : `${channel}/${m}`;
}

function cleanRoute(r: ClientRoute): ClientRoute {
  const opt = (v?: string | null) => (v?.trim() ? v.trim() : null);
  return { model: r.model.trim(), opus: opt(r.opus), haiku: opt(r.haiku), fable: opt(r.fable), context1m: Boolean(r.context1m) };
}

function sameRoute(a: ClientRoute | null | undefined, b: ClientRoute | null | undefined): boolean {
  if (!a || !b) return false;
  const x = cleanRoute(a);
  const y = cleanRoute(b);
  return x.model === y.model && x.opus === y.opus && x.haiku === y.haiku && x.fable === y.fable && x.context1m === y.context1m;
}

type Health = "live" | "stale" | "legacy" | "other" | "none";

/** 一个客户端此刻的样子。「接好了」要四件事同时成立：指本机、指自己的口、口令对、端口对。 */
function healthOf(s: ClientState | undefined): Health {
  if (!s || s.pointsTo === "none") return "none";
  if (s.pointsTo === "other") return "other";
  if (!s.scoped) return "legacy";
  if (s.keyOk === false || s.portOk === false) return "stale";
  return "live";
}

type Tone = "ok" | "warn" | "bad" | "flat";

const HEALTH_TEXT: Record<Health, { label: string; tone: Tone }> = {
  live: { label: "已接入", tone: "ok" },
  stale: { label: "需要修复", tone: "bad" },
  legacy: { label: "旧版接入", tone: "warn" },
  other: { label: "指向别处", tone: "flat" },
  none: { label: "未配置", tone: "flat" },
};

function hostOf(url: string | null | undefined): string {
  if (!url) return "";
  return url.replace(/^https?:\/\//, "").split("/")[0] ?? url;
}

/** 按 id 找通道（大小写不敏感）。 */
function channelById(channels: LocalChannel[], id: string | null | undefined): LocalChannel | null {
  if (!id) return null;
  const lower = id.toLowerCase();
  return channels.find((c) => c.id.toLowerCase() === lower) ?? null;
}

let cachedConnectStates: ClientState[] | null = null;
let cachedConnectMesh: MeshStatus | null = null;
let cachedCursorStatus: CrsrStatus | null = null;
let cachedDirectStatus: DirectTakeoverStatus | null = null;
let cachedConnectCustomModels: string[] = [];

function resolveConnectTab(route: Route): ConnectTab {
  if (route.connectTab) return route.connectTab;
  if (route.section === "channels") {
    if (route.sub === "priority") return "routing";
    if (route.sub === "pool" && !route.channel) return "pool";
    return "channels";
  }
  return "clients";
}

export function ConnectPage({ route, onGo }: { route: Route; onGo: (r: Route) => void }) {
  const relay = useRelay({ catalogs: true });
  const [meshStatus, setMeshStatus] = useState<MeshStatus | null>(() => cachedConnectMesh);
  const [states, setStates] = useState<ClientState[] | null>(() => cachedConnectStates);
  const [stateError, setStateError] = useState<string | null>(null);
  const [activeTab, setActiveTab] = useState<ConnectTab>(() => resolveConnectTab(route));
  const [pane, setPane] = useState<Pane>(route.client ?? "claude");
  const [gwModalOpen, setGwModalOpen] = useState(false);
  const [subReloadSignal, setSubReloadSignal] = useState(0);

  useEffect(() => {
    setActiveTab(resolveConnectTab(route));
  }, [route.section, route.connectTab, route.sub, route.channel]);

  useEffect(() => {
    if (route.client) setPane(route.client);
  }, [route.client]);

  useEffect(() => {
    const syncMesh = () =>
      void meshGetStatus()
        .then((m) => {
          cachedConnectMesh = m;
          setMeshStatus(m);
        })
        .catch(() => {});
    syncMesh();
    const timer = setInterval(syncMesh, 5000);
    return () => clearInterval(timer);
  }, []);

  const peers: MeshPeer[] = useMemo(() => meshStatus?.peers ?? [], [meshStatus?.peers]);

  const [cursorStatus, setCursorStatus] = useState<CrsrStatus | null>(() => cachedCursorStatus);
  const [directStatus, setDirectStatus] = useState<DirectTakeoverStatus | null>(() => cachedDirectStatus);
  const [qrOpen, setQrOpen] = useState(false);

  const loadStates = useCallback(async () => {
    try {
      const [cStates, cStatus, dStatus] = await Promise.all([
        connectApi.inspectAll(),
        crsrApi.status().catch(() => null),
        crsrApi.directStatus().catch(() => null),
      ]);
      cachedConnectStates = cStates;
      cachedCursorStatus = cStatus;
      cachedDirectStatus = dStatus;
      setStates(cStates);
      setCursorStatus(cStatus);
      setDirectStatus(dStatus);
      setStateError(null);
    } catch (e) {
      setStateError(errorText(e));
    }
  }, []);

  useEffect(() => {
    void loadStates();
  }, [loadStates]);

  const reloadAll = useCallback(async () => {
    await Promise.all([relay.reload(), loadStates()]);
  }, [relay, loadStates]);

  const byTool = useMemo(() => new Map((states ?? []).map((s) => [s.tool, s])), [states]);
  const channels = useMemo(
    () => localChannels(relay.gateway, relay.local, peers),
    [relay.gateway, relay.local, peers],
  );
  const running = Boolean(relay.gateway?.running);

  const switchConnectTab = (next: ConnectTab) => {
    setActiveTab(next);
    if (next === "clients") {
      onGo(go("connect", pane === "other" ? {} : { client: pane }));
    } else {
      onGo(go("connect", { connectTab: next }));
    }
  };

  const choose = (p: Pane) => {
    setPane(p);
    onGo(go("connect", p === "other" ? {} : { client: p }));
  };

  const loading = states == null;
  const gw = relay.gateway;
  const gwAddr = running
    ? gw?.running?.addr ?? `127.0.0.1:${gw?.settings?.port ?? 8787}`
    : `${gw?.settings?.bindHost ?? "127.0.0.1"}:${gw?.settings?.port ?? 8787}`;

  const visibleClientIds = useMemo(
    () => (IS_WEB_ADMIN ? CLIENT_IDS.filter((id) => id !== "cursor") : CLIENT_IDS),
    [],
  );
  const connectedClientCount = useMemo(() => {
    let n = 0;
    for (const id of visibleClientIds) {
      const saved = relay.gateway?.routes?.[id] ?? null;
      const look =
        id === "cursor"
          ? cursorLook(cursorStatus, directStatus, saved)
          : clientLook(byTool.get(id), saved);
      if (look.tone === "ok") n += 1;
    }
    return n;
  }, [visibleClientIds, relay.gateway?.routes, cursorStatus, directStatus, byTool]);

  return (
    <div className="connect">
      {/* 顶部轻量兼容网关状态条 + 一级子模块页签（启停统一归口至左侧栏网关底座） */}
      <div className="connect-hub-top">
        <Tabs<ConnectTab>
          label="接入与兼容网关模块"
          value={activeTab}
          onChange={switchConnectTab}
          items={[
            { value: "clients", label: "本地客户端", count: loading ? null : connectedClientCount > 0 ? connectedClientCount : null },
            { value: "routing", label: "模型分配", count: null },
            { value: "pool", label: "网关选号", count: null },
            { value: "channels", label: "通道与分发", count: null },
          ]}
        />
        <div className="connect-gw-acts">
          <span
            className={`connect-gw-id${running ? " is-live" : ""}`}
            title={gw ? `${running ? T.gatewayRunning : T.gatewayStopped} · ${gwAddr}` : "读取网关状态中…"}
          >
            <span className={`upool-dot${running ? " is-on" : ""}`} aria-hidden />
            <span className="connect-gw-addr mono">{gw ? gwAddr : "读取中…"}</span>
          </span>
          {activeTab === "clients" ? (
            <button
              type="button"
              className="ti-key is-sm is-quiet"
              onClick={() => setQrOpen(true)}
              title="手机或平板扫码接入"
            >
              <Icon name="device" size={13} />
              <span>扫码接入</span>
            </button>
          ) : null}
          <button
            type="button"
            className="ti-key is-sm is-quiet"
            disabled={!gw}
            onClick={() => setGwModalOpen(true)}
          >
            <Icon name="settings" size={13} />
            <span>网关设置</span>
          </button>
          {activeTab !== "channels" ? (
            <button
              type="button"
              className="ti-key is-sm is-icon tip-end"
              onClick={() => {
                if (activeTab === "clients") {
                  void reloadAll();
                } else {
                  setSubReloadSignal((n) => n + 1);
                  void relay.reload();
                }
              }}
              disabled={relay.loading}
              aria-label="刷新"
              data-tip="刷新"
            >
              <Icon name="refresh" size={13} className={relay.loading ? "is-spinning" : undefined} />
            </button>
          ) : null}
        </div>
      </div>

      {activeTab === "routing" ? (
        <RoutingPriorityPanel reloadSignal={subReloadSignal} />
      ) : activeTab === "pool" ? (
        <UnifiedPoolPanel reloadSignal={subReloadSignal} onGo={onGo} />
      ) : activeTab === "channels" ? (
        <ChannelsPage route={route} onGo={onGo} embedded />
      ) : (
        <>
          {stateError ? <Banner tone="bad" title="读不出客户端配置" hint={stateError} /> : null}

          {/* 客户端选择矩阵槽：12 款本地工具 + 其他客户端 / SDK 规整排布，← → 方向键切换。 */}
          <div className="cstrip-dock">
            <div className="cstrip" role="tablist" aria-label="客户端">
              {visibleClientIds.map((id) => {
                const meta = CLIENTS[id];
                const saved = relay.gateway?.routes?.[id] ?? null;
                const look = id === "cursor" ? cursorLook(cursorStatus, directStatus, saved) : clientLook(byTool.get(id), saved);
                return (
                  <ClientTab
                    key={id}
                    label={meta.label}
                    glyph={meta.vendor ? <VendorLogo vendor={meta.vendor} size={14} mono={pane !== id} /> : <span className="mono">{meta.glyph}</span>}
                    look={look}
                    loading={loading}
                    active={pane === id}
                    onPick={() => choose(id)}
                  />
                );
              })}
              <ClientTab
                label="其他客户端 / SDK"
                glyph={<span className="mono">{"{}"}</span>}
                hint="Cline、Continue、cURL、OpenAI / Anthropic / Gemini v1beta SDK"
                active={pane === "other"}
                onPick={() => choose("other")}
              />
            </div>
          </div>

          {pane === "other" ? (
            <OtherClients gateway={relay.gateway} local={relay.local} channels={channels} peers={peers} onGo={onGo} />
          ) : pane === "cursor" ? (
            <CursorClientPanel
              status={cursorStatus}
              direct={directStatus}
              gateway={relay.gateway}
              local={relay.local}
              channels={channels}
              peers={peers}
              savedRoute={relay.gateway?.routes?.cursor ?? null}
              onChanged={reloadAll}
              onGo={onGo}
            />
          ) : !relay.gateway || loading ? (
            <div className="skeleton" style={{ height: 320 }} />
          ) : (
            <ClientPanel
              key={pane}
              meta={CLIENTS[pane]}
              state={byTool.get(pane)}
              gateway={relay.gateway}
              local={relay.local}
              channels={channels}
              peers={peers}
              preset={route.client === pane || !route.client ? { channel: route.channel, model: route.model } : {}}
              onChanged={reloadAll}
              onGo={onGo}
            />
          )}
        </>
      )}

      {qrOpen ? (
        <MobileQrModal
          gateway={relay.gateway}
          onChanged={reloadAll}
          onClose={() => setQrOpen(false)}
        />
      ) : null}

      {gwModalOpen ? (
        <GatewayInspectorModal
          status={relay.gateway}
          onClose={() => setGwModalOpen(false)}
          onReload={reloadAll}
          onGo={onGo}
        />
      ) : null}
    </div>
  );
}

/* ── 客户端选择条 ─────────────────────────────────────────────────────────── */

/** 选择条上一项的状态：条上只画一颗点，状态词和详情进悬停提示。 */
interface TabLook {
  tone: Tone;
  label: string;
  detail?: string;
  /** 有会架空配置的环境变量。 */
  env?: boolean;
}

/** Cursor 优先识别零补丁原生中继模式（`--test-backend-url`），也兼容旧版 CRSR 补丁。 */
function cursorLook(
  status: CrsrStatus | null,
  direct: DirectTakeoverStatus | null,
  saved: ClientRoute | null,
): TabLook {
  const directLive = Boolean(direct?.attachedToGateway);
  const patchLive = Boolean(status?.installed && status?.complete);
  if (directLive || patchLive) {
    const detail = saved?.model
      ? saved.model.startsWith("cursor:mesh:")
        ? "Mesh 原生中继"
        : `扩展模型 ${splitModelId(saved.model).name}`
      : "原生直通";
    return { tone: "ok", label: "已接入", detail };
  }
  if (status?.sandConflict) return { tone: "warn", label: "有旧补丁冲突", detail: status.sandConflict };
  return { tone: "flat", label: "未接管", detail: "官方直连" };
}

function clientLook(state: ClientState | undefined, saved: ClientRoute | null): TabLook {
  const health = healthOf(state);
  const h = HEALTH_TEXT[health];
  // 「未配置」本身就说完了；别的状态后面跟一句它现在指着哪儿。
  const detail =
    health === "live" || health === "stale"
      ? (saved?.model ?? state?.model ?? undefined)
      : health === "legacy"
        ? (state?.model ?? undefined)
        : health === "other"
          ? hostOf(state?.baseUrl)
          : undefined;
  return { tone: h.tone, label: h.label, detail: detail || undefined, env: Boolean(state?.env.length) };
}

function ClientTab({
  label,
  glyph,
  look,
  hint,
  loading,
  active,
  onPick,
}: {
  label: string;
  glyph: ReactNode;
  look?: TabLook;
  /** 没有状态的那一项（其他客户端）悬停时说什么。 */
  hint?: string;
  loading?: boolean;
  active: boolean;
  onPick: () => void;
}) {
  const title = loading ? `${label} · 读取中…` : [label, look?.label ?? hint, look?.detail].filter(Boolean).join(" · ");
  return (
    <button
      type="button"
      role="tab"
      aria-selected={active}
      aria-label={title}
      tabIndex={active ? 0 : -1}
      title={title}
      className={`cstrip-tab${active ? " is-active" : ""}`}
      onClick={onPick}
    >
      <span className="cstrip-glyph" aria-hidden>
        {glyph}
      </span>
      <span className="cstrip-name">{label}</span>
      {look?.env && !loading ? <span className="cstrip-env" title="有环境变量会架空这份配置" aria-hidden /> : null}
      {look ? <span className={`cstrip-dot is-${loading ? "flat" : look.tone}`} aria-hidden /> : null}
    </button>
  );
}

/* ── 一个客户端的路由与接入 ───────────────────────────────────────────────── */

function isPhantomMeshModel(m: LocalModel, channels: LocalChannel[]): boolean {
  const hasMeshPeer = channels.some((c) => c.kind === "mesh");
  return !hasMeshPeer && (m.vendor === "aetherhub-mesh" || m.id.toLowerCase() === "auto/smart");
}

function channelModels(local: LocalModel[] | null, channels: LocalChannel[], id: LocalChannelId): string[] {
  const ch = channelById(channels, id);
  if (ch && ch.vendor === "aetherhub-mesh") {
    return modelsOf(ch);
  }
  return (local ?? [])
    .filter((m) => (m.modality ?? "chat") === "chat" && !isPhantomMeshModel(m, channels) && channelOfModel(channels, m.id) === id)
    .map((m) => m.id);
}

/** 能接对话的通道里先给哪条：默认通道、有号的、有模型的。没有一条能用时为 `null`。 */
function fallbackChannel(gateway: GatewayStatus, local: LocalModel[] | null, channels: LocalChannel[]): LocalChannel | null {
  const usable = channels.filter((c) => !routeBlockReason(c));
  const withModels = usable.filter((c) => channelModels(local, channels, c.id).length > 0);
  const def = defaultChannelId(gateway, usable);
  return withModels.find((c) => c.id === def) ?? withModels.find((c) => c.ready) ?? withModels[0] ?? usable[0] ?? null;
}

function initialRoute(
  client: ClientId,
  saved: ClientRoute | null,
  preset: { channel?: string; model?: string },
  gateway: GatewayStatus,
  local: LocalModel[] | null,
  channels: LocalChannel[],
): { route: ClientRoute; channel: LocalChannelId } {
  // 新路由只往能接对话的通道上落（Cursor 的标准对话中转在平台层停着，见 routeBlockReason）。
  const usable = channels.filter((c) => !routeBlockReason(c));
  const fallback = defaultChannelId(gateway, usable);
  /**
   * 已有的路由按它自己的前缀认通道——那条通道现在不可用也照认，不悄悄换成别的：网关同样
   * 不会把已有路由改投别家，界面得如实摆出「它在一条不可用的通道上」，让用户自己决定换到哪。
   * 平台前缀（`claude/…`）落到这个平台排在最前的那条通道，和网关选路一致。
   */
  const routeChannel = (model: string): LocalChannelId | null => {
    const head = splitModelId(model, channels).channel;
    if (!head) return null;
    return (channelById(channels, head) ?? channels.find((c) => c.platform === head))?.id ?? head;
  };

  if (preset.model) {
    const ch = routeChannel(preset.model) ?? (isChannelId(preset.channel, usable) ? preset.channel : fallback);
    return { route: { ...(saved ?? { model: "" }), model: qualify(preset.model, ch, channels) }, channel: ch };
  }
  if (saved?.model) {
    const ch = routeChannel(saved.model) ?? fallback;
    if (!isChannelId(preset.channel, usable) || preset.channel === ch) return { route: saved, channel: ch };
  }
  // 没配过：优先地址里带来的通道，其次这个客户端的「本家」平台的通道（有号时），再其次默认通道、第一条有模型的可用通道
  const homePlatform = HOME_PLATFORM[client];
  const homes = homePlatform ? usable.filter((c) => c.platform === homePlatform) : [];
  const order: LocalChannelId[] = [
    ...(isChannelId(preset.channel, usable) ? [preset.channel] : []),
    ...homes.filter((c) => c.ready).map((c) => c.id),
    ...homes.map((c) => c.id),
    fallback,
    ...usable.filter((c) => c.ready).map((c) => c.id),
    ...usable.map((c) => c.id),
  ];
  const ch = order.find((id) => channelModels(local, channels, id).length > 0) ?? order[0] ?? fallback;
  const inCh = channelModels(local, channels, ch);
  const defModel = pickDefault(client, inCh, channels);
  const roles = client === "claude" ? suggestRoles(inCh, defModel, channels) : {};
  return {
    route: {
      model: defModel,
      ...roles,
    },
    channel: ch,
  };
}

function ClientPanel({
  meta,
  state,
  gateway,
  local,
  channels,
  peers,
  preset,
  onChanged,
  onGo,
}: {
  meta: ClientMeta;
  state: ClientState | undefined;
  gateway: GatewayStatus;
  local: LocalModel[] | null;
  channels: LocalChannel[];
  peers?: MeshPeer[];
  preset: { channel?: string; model?: string };
  onChanged: () => Promise<void>;
  onGo: (r: Route) => void;
}) {
  const client = meta.id;
  const saved = gateway.routes?.[client] ?? null;
  // 只在打开这个客户端时算一次：之后是用户手里的草稿，别被后台刷新的状态冲掉。
  const [init] = useState(() => initialRoute(client, saved, preset, gateway, local, channels));
  const [draft, setDraft] = useState<ClientRoute>(init.route);
  const [channel, setChannel] = useState<LocalChannelId>(init.channel);
  /** Claude Code 的分档是「分别配置」还是「同主模型」。换通道时要看它：同主模型时不往三档里写值。 */
  const [tiersOpen, setTiersOpen] = useState(() => Boolean(init.route.opus || init.route.haiku || init.route.fable || init.route.context1m));
  const [busy, setBusy] = useState(false);
  const [test, setTest] = useState<ConnectTest | null>(null);
  const [testing, setTesting] = useState(false);

  const hydratedFromCatalog = useRef(Boolean(local?.length));

  // 目录晚到（第一次渲染时还没拉回来）：未保存过路由且主模型还空着，按新目录重选一次默认通道、模型与分档。
  useEffect(() => {
    if (!local?.length || draft.model) return;
    if (!saved?.model && !hydratedFromCatalog.current) {
      hydratedFromCatalog.current = true;
      const next = initialRoute(client, saved, preset, gateway, local, channels);
      setChannel(next.channel);
      setDraft(next.route);
      if (client === "claude") {
        setTiersOpen(Boolean(next.route.opus || next.route.haiku || next.route.fable || next.route.context1m));
      }
      return;
    }
    if (saved?.model) return;
    const ids = channelModels(local, channels, channel);
    if (ids.length) setDraft((d) => ({ ...d, model: pickDefault(client, ids, channels) }));
  }, [local, channels, channel, client, draft.model, saved, preset, gateway]);

  const health = healthOf(state);
  const live = health === "live";
  const dirty = !sameRoute(draft, saved);
  const inChannel = useMemo(() => channelModels(local, channels, channel), [local, channels, channel]);
  /** 一条能接标准推理的通道都没有（全新安装、或都删了）：路由没处落脚，先去建一条。 */
  const noChannels = !channels.some((c) => !routeBlockReason(c));
  const channelLabel = (id: string | null) => channelById(channels, id)?.label ?? id ?? "";
  const currentCh = channelById(channels, channel);
  const fallback = useMemo(() => fallbackChannel(gateway, local, channels), [gateway, local, channels]);

  /** 某个模型落在哪条通道上、那条通道为什么接不了；能接时为 null。认不出的前缀交给网关，不在这里拦。 */
  const blockOfModel = (v: string | null | undefined): string | null => {
    if (!v?.trim()) return null;
    const target = channelById(channels, splitModelId(v, channels).channel ?? channel);
    return target ? routeBlockReason(target) : null;
  };
  /** 路由的主通道本身接不了（不可用，或者已经被删了）。 */
  const mainBlock = noChannels ? null : currentCh ? routeBlockReason(currentCh) : `通道「${channel}」已不存在，路由里的模型会被网关拒掉。`;
  const tierFields: Array<[string, string | null | undefined]> =
    client === "claude"
      ? [
          ["Opus", draft.opus],
          ["Haiku", draft.haiku],
          ["Fable", draft.fable],
        ]
      : [];
  const blockedTiers = tierFields.filter(([, v]) => blockOfModel(v));
  const tierBlock = blockedTiers.length ? blockOfModel(blockedTiers[0]![1]) : null;
  const routeBlocked = Boolean(mainBlock || blockOfModel(draft.model) || tierBlock);

  const options: PickerOption[] = useMemo(() => inChannel.map((id) => ({ id })), [inChannel]);
  /** Claude 的分档可以跨通道：全部对话模型，右边标上通道；不可用通道里的压暗。 */
  const allOptions: PickerOption[] = useMemo(
    () =>
      (local ?? [])
        .filter((m) => (m.modality ?? "chat") === "chat" && !isPhantomMeshModel(m, channels))
        .map((m) => {
          const ch = channelById(channels, channelOfModel(channels, m.id));
          const blocked = ch ? Boolean(routeBlockReason(ch)) : false;
          return { id: m.id, meta: `${ch?.label ?? channelOfModel(channels, m.id)}${blocked ? " · 不可用" : ""}`, dim: blocked };
        }),
    [local, channels],
  );

  function pickChannel(id: string | null) {
    const next = isChannelId(id, channels) ? id : (fallback?.id ?? defaultChannelId(gateway, channels));
    setChannel(next);
    const ids = channelModels(local, channels, next);
    setDraft((d) => {
      const model = ids.includes(d.model) ? d.model : pickDefault(client, ids, channels);
      // 「同主模型」时另外三档本来就空着、跟主模型走，换通道不替用户往里写值；
      // 只有「分别配置」展开着，才按新通道给一组建议。
      if (client === "claude" && tiersOpen) return { ...d, model, ...suggestRoles(ids, model, channels) };
      return { ...d, model };
    });
  }

  function suggestTiers() {
    setDraft((d) => ({ ...d, ...suggestRoles(inChannel, qualify(d.model, channel, channels), channels) }));
  }

  const routeToSave = (): ClientRoute => {
    const r = cleanRoute({ ...draft, model: qualify(draft.model, channel, channels) });
    const q = (v: string | null | undefined) => (v ? qualify(v, channel, channels) : null);
    return { ...r, opus: q(r.opus), haiku: q(r.haiku), fable: q(r.fable) };
  };

  const primary =
    health === "stale"
      ? "修复接入"
      : health === "legacy"
        ? "升级接入"
        : live
          ? (dirty ? "保存" : null)
          : health === "other"
            ? "改接到 AetherHub"
            : "一键接入";

  async function apply() {
    const next = routeToSave();
    if (!next.model) {
      toast.error("先选一个模型");
      return;
    }
    const verb = primary ?? "保存";
    setBusy(true);
    setTest(null);
    try {
      // 网关关着时 connect_apply 自己会开；开了就广播一声，侧栏底座和别的页立即看到。
      const r = await connectApi.apply(client as ConnectTool, next);
      if (r.gatewayStarted) gatewayChanged();
      setDraft(next);
      if (live) {
        toast.ok("路由已保存，下一条请求就按新的走");
      } else {
        toast.ok(`已接入 ${meta.label}`, {
          detail: `${r.gatewayStarted ? "网关已顺带开启；" : ""}重开 ${meta.label} 后生效，之后改路由不用再重开。`,
        });
      }
      await onChanged();
    } catch (e) {
      toast.error(`${verb}失败`, { detail: e });
    } finally {
      setBusy(false);
    }
  }

  async function revert() {
    const ok = await confirm(`${meta.label} 的配置恢复成接入前的样子，AetherHub 新建的文件会删掉；之后它不再经过本地网关。`, {
      title: `断开 ${meta.label} 的接入？`,
      okLabel: T.disconnect,
      danger: true,
    });
    if (!ok) return;
    setBusy(true);
    try {
      await connectApi.revert(client as ConnectTool);
      setTest(null);
      toast.ok(`已断开 ${meta.label} 的接入`);
      await onChanged();
    } catch (e) {
      toast.error("断开接入失败", { detail: e });
    } finally {
      setBusy(false);
    }
  }

  async function runTest() {
    setTesting(true);
    setTest(null);
    try {
      setTest(await connectApi.test(client as ConnectTool));
    } catch (e) {
      setTest({ ok: false, text: "", requested: "", target: null, channel: null, account: null, durationMs: 0, error: errorText(e) });
    } finally {
      setTesting(false);
    }
  }

  const gatewayPort = gateway.running ? Number(gateway.running.addr.split(":").pop()) : gateway.settings.port;
  /** 头部那一句：此刻最该知道的一件事。操作的结果走 toast，不在这里留。 */
  const hint: { text: string; bad?: boolean } | null = noChannels
    ? { text: "先建一条能接对话的通道" }
    : routeBlocked
      ? { text: "路由里有不可用的通道，改好才能保存", bad: true }
      : health === "stale"
        ? state?.portOk === false
          ? { text: `配置里的端口和网关的（${gatewayPort}）对不上，点「修复接入」重写`, bad: true }
          : state?.keyOk === false
            ? { text: "配置里的口令和网关的不一致，请求会被拒，点「修复接入」重写", bad: true }
            : { text: "配置已过时，点「修复接入」重新写一遍", bad: true }
        : health === "legacy"
          ? { text: `旧版接入走全局默认通道（${channelLabel(defaultChannelId(gateway, channels))}），点「升级接入」改成按这里的路由走` }
          : health === "other"
            ? { text: `现在指向 ${hostOf(state?.baseUrl)}；接入前会先备份原文件，断开接入时恢复` }
            : health === "none"
              ? { text: `一键接入会写入 ${homePath(meta.file)}` }
              : dirty
                ? { text: "有未保存的改动，保存后下一条请求就按新的走" }
                : { text: "换通道、换模型即时生效，不用重启客户端" };

  /** 通道下面那一条：为什么不行、下一步按哪个。同一处最多一条。 */
  const routeNote = noChannels ? (
    <Banner
      tone="warn"
      title="还没有能接对话的通道"
      hint="先到「通道」页新建一条，挑几个号放进去。"
      action={
        <button type="button" className="btn btn-sm" onClick={() => onGo(go("channels", { sub: "new" }))}>
          新建通道
        </button>
      }
    />
  ) : mainBlock ? (
    <Banner
      tone="warn"
      title={currentCh ? `${currentCh.label} 通道现在接不了这条路由` : "路由所在的通道已不存在"}
      hint={mainBlock}
      action={
        fallback ? (
          <button type="button" className="btn btn-sm" onClick={() => pickChannel(fallback.id)}>
            改用 {fallback.label}
          </button>
        ) : undefined
      }
    />
  ) : tierBlock ? (
    <Banner
      tone="warn"
      title={`${blockedTiers.map(([label]) => label).join("、")} 指向不可用的通道`}
      hint={tierBlock}
      action={
        <button type="button" className="btn btn-sm" onClick={suggestTiers}>
          按当前通道重配
        </button>
      }
    />
  ) : null;

  return (
    <section className="connect-section">
      <div className="cfg">
        <header className="cfg-head">
          <div className="cfg-identity">
            <strong className="cfg-client">{meta.label}</strong>
            <span className="cfg-state">
              <span className={`ctile-dot is-${HEALTH_TEXT[health].tone}`} aria-hidden />
              {HEALTH_TEXT[health].label}
            </span>
            {hint ? (
              <span className={`cfg-hint truncate${hint.bad ? " is-bad" : ""}`} title={hint.text}>
                {hint.text}
              </span>
            ) : null}
          </div>
          <div className="cfg-acts">
            {state?.revertible || live ? (
              <button type="button" className="ti-key is-sm is-quiet is-danger" disabled={busy} onClick={() => void revert()} data-tip="按接入前的备份恢复；AetherHub 建的文件会删掉">
                {T.disconnect}
              </button>
            ) : null}
            {live ? (
              <button type="button" className="ti-key is-sm" disabled={testing || busy} onClick={() => void runTest()}>
                {testing ? <Spinner /> : <ShellIcon name="play" size={12} />}
                测一下
              </button>
            ) : null}
            {primary ? (
              <button
                type="button"
                className="ti-key is-sm is-ink"
                disabled={busy || !draft.model.trim() || routeBlocked}
                onClick={() => void apply()}
              >
                {busy ? <Spinner /> : null}
                {primary}
              </button>
            ) : (
              <span className="cfg-synced-pill">
                <Icon name="check" size={12} />
                已同步
              </span>
            )}
          </div>
        </header>

        <div className="cpanel-workbench">
          {/* 左栏：路由 */}
          <div className="cpanel-editor">
            <div className="cpanel-section-title">
              <span>路由</span>
            </div>

            <div className="croute-v-flow">
              <div className="croute-v-item">
                <div className="croute-v-head">
                  <span className="croute-v-title">通道</span>
                </div>
                <div className="croute-v-control">
                  <ChannelSelect
                    channel={channel}
                    onChange={pickChannel}
                    gateway={gateway}
                    local={local}
                    peers={peers}
                    filterUnavailable
                  />
                </div>
                {routeNote}
              </div>

              <div className="croute-v-item">
                <div className="croute-v-head">
                  <span className="croute-v-title">{client === "claude" ? "主模型" : "模型"}</span>
                </div>
                <div className="croute-v-control">
                  <ModelPicker
                    value={draft.model}
                    options={options}
                    placeholder={inChannel.length ? "选一个模型，或直接输入 id" : "这条通道还没有可用的模型，先去添加号"}
                    onChange={(v) => setDraft((d) => ({ ...d, model: v }))}
                  />
                </div>
              </div>

              {client === "claude" ? (
                <ClaudeRoles
                  draft={draft}
                  options={allOptions}
                  open={tiersOpen}
                  onOpenChange={setTiersOpen}
                  onChange={(patch) => setDraft((d) => ({ ...d, ...patch }))}
                  onSuggest={suggestTiers}
                />
              ) : null}
            </div>
          </div>

          {/* 右栏：写进去的配置，测一下的结果也落在这里（只此一处）。 */}
          <div className="cpanel-inspector">
            <div className="cpanel-section-title">
              <span>配置</span>
            </div>

            {test ? <TestResult test={test} channelLabel={channelLabel} /> : null}

            {state?.env.length ? <EnvWarnings env={state.env} /> : null}

            <ConfigLiveBlock meta={meta} gateway={gateway} route={routeToSave()} channels={channels} />
          </div>
        </div>
      </div>
    </section>
  );
}

/** Claude Code 另外三档：同主模型 / 分别配置。展开状态在外面管，换通道时要看它。 */
function ClaudeRoles({
  draft,
  options,
  open,
  onOpenChange,
  onChange,
  onSuggest,
}: {
  draft: ClientRoute;
  options: PickerOption[];
  open: boolean;
  onOpenChange: (open: boolean) => void;
  onChange: (patch: Partial<ClientRoute>) => void;
  onSuggest: () => void;
}) {
  return (
    <div className="croute-tier-section">
      <div className="croute-tier-header">
        <div className="croute-tier-label">
          <span className="croute-v-title">分档</span>
        </div>
        <Segmented
          size="sm"
          label="分档"
          value={open ? "split" : "same"}
          items={[
            { value: "same", label: "同主模型" },
            { value: "split", label: "分别配置" },
          ]}
          onChange={(v) => {
            if (v === "same") onChange({ opus: null, haiku: null, fable: null, context1m: false });
            onOpenChange(v === "split");
          }}
        />
      </div>

      <div className={`fold${open ? " is-open" : ""}`}>
        <div className="fold-in">
          <div className="croute-tiers-grid">
            <div className="crole-grid-item">
              <span className="crole-title">Opus</span>
              <ModelPicker value={draft.opus ?? ""} options={options} placeholder="留空则跟主模型" onChange={(v) => onChange({ opus: v || null })} />
            </div>

            <div className="crole-grid-item">
              <span className="crole-title">Haiku</span>
              <ModelPicker value={draft.haiku ?? ""} options={options} placeholder="留空则跟主模型" onChange={(v) => onChange({ haiku: v || null })} />
            </div>

            <div className="crole-grid-item">
              <span className="crole-title">Fable</span>
              <ModelPicker value={draft.fable ?? ""} options={options} placeholder="留空则跟随 Opus" onChange={(v) => onChange({ fable: v || null })} />
            </div>

            <div className="crole-extra-item">
              <label className="crole-check-label">
                <input type="checkbox" className="tick" checked={Boolean(draft.context1m)} onChange={(e) => onChange({ context1m: e.target.checked })} />
                <span>1M 上下文</span>
              </label>
              <button type="button" className="btn btn-xs btn-quiet" onClick={onSuggest}>
                自动分配
              </button>
            </div>
          </div>
        </div>
      </div>
    </div>
  );
}

/** 越小越该先说。换配置目录会让整份接入作废，比盖住一个模型名严重。 */
function envRank(name: string): number {
  if (
    name === "CLAUDE_CONFIG_DIR" ||
    name === "CODEX_HOME" ||
    name === "OPENCODE_CONFIG" ||
    name === "OPENCODE_CONFIG_DIR" ||
    name === "GROK_HOME" ||
    name === "PI_CODING_AGENT_DIR" ||
    name === "DSH_HOME" ||
    name === "GEMINI_CLI_HOME" ||
    name === "QWEN_HOME"
  ) {
    return 0;
  }
  if (name === "CLAUDE_CODE_USE_BEDROCK" || name === "CLAUDE_CODE_USE_VERTEX") return 1;
  if (
    name === "ANTHROPIC_BASE_URL" ||
    name === "GOOGLE_GEMINI_BASE_URL" ||
    name === "OPENAI_BASE_URL" ||
    name === "OPENAI_API_BASE" ||
    name === "OPENAI_HOST"
  ) {
    return 2;
  }
  if (
    name === "ANTHROPIC_API_KEY" ||
    name === "ANTHROPIC_AUTH_TOKEN" ||
    name === "FACTORY_API_KEY" ||
    name === "GEMINI_API_KEY" ||
    name === "GOOGLE_API_KEY" ||
    name === "OPENAI_API_KEY" ||
    name === "XAI_API_KEY" ||
    name === "GROK_CODE_XAI_API_KEY"
  ) {
    return 3;
  }
  return 4;
}

/** 一句话说清最要紧的那个变量会怎样。整句里「可能」最多出现一次。 */
function envHeadline(name: string): string {
  switch (name) {
    case "CLAUDE_CONFIG_DIR":
    case "CODEX_HOME":
    case "OPENCODE_CONFIG":
    case "OPENCODE_CONFIG_DIR":
    case "GROK_HOME":
    case "PI_CODING_AGENT_DIR":
    case "DSH_HOME":
    case "GEMINI_CLI_HOME":
    case "QWEN_HOME":
      return `${name} 会让写入的配置不生效`;
    case "CLAUDE_CODE_USE_BEDROCK":
      return "CLAUDE_CODE_USE_BEDROCK 会改走 Bedrock";
    case "CLAUDE_CODE_USE_VERTEX":
      return "CLAUDE_CODE_USE_VERTEX 会改走 Vertex";
    case "ANTHROPIC_BASE_URL":
    case "GOOGLE_GEMINI_BASE_URL":
    case "OPENAI_BASE_URL":
    case "OPENAI_API_BASE":
    case "OPENAI_HOST":
      return `${name} 会改走另一个地址`;
    case "GOOSE_PROVIDER":
      return "GOOSE_PROVIDER 会覆盖 provider 设置";
    case "GOOSE_MODEL":
      return "GOOSE_MODEL 会覆盖默认模型";
    case "ANTHROPIC_API_KEY":
    case "ANTHROPIC_AUTH_TOKEN":
    case "FACTORY_API_KEY":
    case "GEMINI_API_KEY":
    case "GOOGLE_API_KEY":
    case "OPENAI_API_KEY":
    case "XAI_API_KEY":
    case "GROK_CODE_XAI_API_KEY":
      return `${name} 可能盖住访问口令`;
    default:
      return `${name} 可能盖住模型名`;
  }
}

function EnvWarnings({ env }: { env: ClientState["env"] }) {
  const [open, setOpen] = useState(false);
  const lead = [...env].sort((a, b) => envRank(a.name) - envRank(b.name) || a.name.localeCompare(b.name))[0];
  if (!lead) return null;
  const rest = env.length - 1;
  const summary = `${envHeadline(lead.name)}${rest > 0 ? `；另有 ${rest} 个环境变量` : ""}`;
  return (
    <div className="cenv">
      <button type="button" className="cenv-head" aria-expanded={open} onClick={() => setOpen((v) => !v)}>
        <span className="cenv-dot" aria-hidden />
        <span className="cenv-summary">{summary}</span>
        <span className="cenv-more">{open ? "收起" : "详情"}</span>
        <Icon name="chevron" size={12} className={`opt-chev${open ? " is-open" : ""}`} />
      </button>
      <div className={`fold${open ? " is-open" : ""}`}>
        <div className="fold-in">
          <div className="cenv-list">
            {env.map((e) => (
              <div key={`${e.name}@${e.source}`} className="cenv-row">
                <code className="mono">
                  {e.name}={e.value}
                </code>
                <span className="faint tiny mono">{e.source}</span>
                <span className="cenv-effect">{e.effect}</span>
              </div>
            ))}
          </div>
        </div>
      </div>
    </div>
  );
}

/** 测一下的结果卡：通道写名字，耗时按全局规则（<1s 用 ms）。 */
function TestResult({ test, channelLabel }: { test: ConnectTest; channelLabel: (id: string | null) => string }) {
  const model = test.target ?? test.requested;
  return (
    <div className={`ctest ${test.ok ? "is-ok" : "is-bad"}`} role="status">
      <div className="ctest-head">
        <span className={`ctile-dot is-${test.ok ? "ok" : "bad"}`} aria-hidden />
        <span>{test.ok ? "通了" : "没通"}</span>
        {model ? <code className="mono truncate">{model}</code> : null}
        {test.channel ? <span className="faint tiny">{channelLabel(test.channel)}</span> : null}
        {test.account ? <span className="faint tiny truncate mono">{test.account}</span> : null}
        {test.durationMs ? <span className="faint tiny mono">{fmtMs(test.durationMs)}</span> : null}
      </div>
      {test.ok ? (
        <p className="ctest-text selectable">{test.text || "模型没有返回文字"}</p>
      ) : (
        <p className="ctest-text is-bad selectable">{test.error || "请求没能经过本地网关"}</p>
      )}
    </div>
  );
}

/* ── 配置正文预览（复制用）───────────────────────────────────────────────── */

/** 访问口令：点「显示口令」或「复制」时才去取，取到就记着；取不到用 toast 说原因。 */
function useRevealedKey() {
  const [key, setKey] = useState<string | undefined>(undefined);
  const [visible, setVisible] = useState(false);
  const ensure = useCallback(async (): Promise<string | null> => {
    try {
      if (key) return key;
      const k = await gatewayApi.revealKey();
      setKey(k);
      return k;
    } catch (e) {
      toast.error("取访问口令失败", { detail: e });
      return null;
    }
  }, [key]);
  const toggle = useCallback(() => {
    if (visible) setVisible(false);
    else void ensure().then((v) => v && setVisible(true));
  }, [visible, ensure]);
  return { key, visible, ensure, toggle };
}

function useCopied() {
  const [copied, setCopied] = useState("");
  const timer = useRef<number | undefined>(undefined);
  useEffect(() => () => window.clearTimeout(timer.current), []);
  const mark = useCallback((id: string) => {
    setCopied(id);
    window.clearTimeout(timer.current);
    timer.current = window.setTimeout(() => setCopied(""), 1400);
  }, []);
  return { copied, mark };
}

/** 复制一段带真口令的文本：先取口令，复制成功在键上打勾，失败 toast。 */
function useCopyWithKey() {
  const k = useRevealedKey();
  const { copied, mark } = useCopied();
  const copyPlain = (id: string, value: string) =>
    void navigator.clipboard
      .writeText(value)
      .then(() => mark(id))
      .catch((e) => {
        toast.error("复制失败", { detail: e });
      });
  const copyWith = (id: string, build: (key: string) => string) =>
    void k.ensure().then(async (key) => {
      if (!key) return;
      try {
        await navigator.clipboard.writeText(build(key));
        mark(id);
      } catch (e) {
        toast.error("复制失败", { detail: e });
      }
    });
  return { k, copied, copyPlain, copyWith };
}

function gatewayEndpoint(gateway: GatewayStatus | null): Endpoint {
  const publicUrl = gateway?.settings.publicUrl?.trim();
  if (publicUrl) {
    return endpointOf(publicUrl);
  }
  const port = gateway?.running
    ? Number(gateway.running.addr.split(":").pop()) || gateway.settings.port
    : (gateway?.settings.port ?? 8787);
  const bindHost = gateway?.settings.bindHost ?? "127.0.0.1";
  if (IS_WEB_ADMIN && bindHost !== "127.0.0.1" && bindHost !== "::1" && typeof window !== "undefined") {
    const browserHost = window.location.hostname;
    if (bindHost === "0.0.0.0" || bindHost === "::") {
      if (browserHost && browserHost !== "localhost" && browserHost !== "127.0.0.1" && browserHost !== "[::1]") {
        const formatted = browserHost.includes(":") && !browserHost.startsWith("[") ? `[${browserHost}]` : browserHost;
        return endpointOf(`http://${formatted}:${port}`);
      }
    } else {
      const formatted = bindHost.includes(":") && !bindHost.startsWith("[") ? `[${bindHost}]` : bindHost;
      return endpointOf(`http://${formatted}:${port}`);
    }
  }
  if (gateway?.running) return endpointOf(gateway.running.baseUrl);
  return endpointOf(`http://127.0.0.1:${port}`);
}

/** 预览里的一份文件。一键接入改几份文件就摆几块：Pi、DeepSeek Harness 的口令 / 默认模型在第二份里。 */
interface PreviewFile {
  id: string;
  /** 相对家目录。 */
  file: string;
  build: (key: string) => string;
}

function previewFiles(meta: ClientMeta, ep: Endpoint, route: ClientRoute, channels: LocalChannel[]): PreviewFile[] {
  const written = clientModelId(route.model, channels);
  const main = (build: (key: string) => string): PreviewFile => ({ id: "cfg", file: meta.file, build });
  switch (meta.id) {
    case "claude":
      return [main((key) => claudeSettings(ep, key, route))];
    case "codex":
      return [main((key) => codexToml(clientEndpoint(ep, "codex"), key, written))];
    case "opencode":
      return [main((key) => opencodeJson(clientEndpoint(ep, "opencode"), key, written))];
    case "grok":
      return [main((key) => grokToml(clientEndpoint(ep, "grok"), key, written))];
    case "pi":
      return [
        main((key) => piModelsJson(clientEndpoint(ep, "pi"), key, written)),
        { id: "cfg-settings", file: ".pi/agent/settings.json", build: () => piSettingsJson(written) },
      ];
    case "dsh":
      return [
        main(() => dshPatchYaml(clientEndpoint(ep, "dsh"), written)),
        { id: "cfg-credentials", file: ".dsh/.credentials.yaml", build: (key) => dshCredentialsYaml(key) },
      ];
    case "gemini":
      return [
        main(() => geminiSettingsJson()),
        { id: "cfg-env", file: ".gemini/.env", build: (key) => geminiEnv(ep, key, written) },
      ];
    case "qwencode":
      return [
        main(() => qwencodeSettingsJson(clientEndpoint(ep, "qwencode"), written)),
        { id: "cfg-env", file: ".qwen/.env", build: (key) => qwencodeEnv(ep, key, written) },
      ];
    case "droid":
      return [main((key) => droidSettingsJson(clientEndpoint(ep, "droid"), key, written))];
    case "aider":
      return [main((key) => aiderConfigYaml(clientEndpoint(ep, "aider"), key, written))];
    case "goose":
      return [
        main(() => gooseConfigYaml(clientEndpoint(ep, "goose"), written)),
        { id: "cfg-env", file: ".config/goose/.env", build: (key) => gooseEnv(key) },
      ];
    case "cursor":
    default:
      return [];
  }
}

function formatOf(file: string): string {
  if (file.endsWith(".toml")) return "TOML";
  if (file.endsWith(".yml") || file.endsWith(".yaml")) return "YAML";
  if (file.endsWith(".env")) return "ENV";
  return "JSON";
}

function KeyToggle({ visible, onToggle }: { visible: boolean; onToggle: () => void }) {
  return (
    <button type="button" className="btn btn-xs btn-quiet cfg-keybtn" onClick={onToggle}>
      <Icon name={visible ? "eyeOff" : "eye"} size={12} />
      {visible ? T.hideKey : T.showKey}
    </button>
  );
}

function ConfigLiveBlock({ meta, gateway, route, channels }: { meta: ClientMeta; gateway: GatewayStatus; route: ClientRoute; channels: LocalChannel[] }) {
  const { k, copied, copyWith } = useCopyWithKey();
  const ep = gatewayEndpoint(gateway);
  const files = previewFiles(meta, ep, route, channels);
  const shown = k.visible && k.key ? k.key : KEY_PLACEHOLDER;
  return (
    <div className="cpreview-live">
      {files.map((f, i) => (
        <ConfigBlock
          key={f.id}
          title={homePath(f.file)}
          format={formatOf(f.file)}
          code={f.build(shown)}
          copied={copied === f.id}
          onCopy={() => copyWith(f.id, f.build)}
          extraAction={i === 0 ? <KeyToggle visible={k.visible} onToggle={k.toggle} /> : undefined}
        />
      ))}
    </div>
  );
}

/* ── Cursor IDE ──────────────────────────────────────────────────────────── */

function CursorClientPanel({
  status,
  direct,
  gateway,
  local,
  channels,
  peers,
  savedRoute,
  onChanged,
  onGo,
}: {
  status: CrsrStatus | null;
  direct: DirectTakeoverStatus | null;
  gateway: GatewayStatus | null;
  local: LocalModel[] | null;
  channels: LocalChannel[];
  peers: MeshPeer[];
  savedRoute: ClientRoute | null;
  onChanged: () => Promise<void>;
  onGo: (r: Route) => void;
}) {
  const [busy, setBusy] = useState(false);
  const [testing, setTesting] = useState(false);
  const [copiedModel, setCopiedModel] = useState(false);
  const [customModels, setCustomModels] = useState<string[]>(() => cachedConnectCustomModels);
  const [syncingModel, setSyncingModel] = useState(false);
  const [testResult, setTestResult] = useState<{
    ok: boolean;
    durationMs: number;
    target: string;
    error?: string;
  } | null>(null);

  const refreshCustomModels = useCallback(async () => {
    try {
      const list = await crsrApi.getCustomModels();
      cachedConnectCustomModels = list;
      setCustomModels(list);
    } catch {}
  }, []);

  useEffect(() => {
    void refreshCustomModels();
  }, [refreshCustomModels]);

  const directLive = Boolean(direct?.attachedToGateway);
  const patchLive = Boolean(status?.installed && status?.complete);
  const isLive = directLive || patchLive;
  const gatewayPort = gateway?.running
    ? Number(gateway.running.addr.split(":").pop())
    : (gateway?.settings?.port ?? 8787);

  // 初始算力来源推导：同时支持 cursor:local、cursor:mesh:<node_id> 以及扩展模型 mock:<channel>/<model>
  const initialSource = useMemo(() => {
    const saved = savedRoute?.model?.trim();
    if (saved) {
      if (saved.startsWith("cursor:mesh:")) return saved;
      return `mock:${saved}`;
    }
    return "cursor:local";
  }, [savedRoute?.model]);

  const [selectedSource, setSelectedSource] = useState<string>(initialSource);

  useEffect(() => {
    setSelectedSource(initialSource);
  }, [initialSource]);

  const isSelectedMock = selectedSource.startsWith("mock:");
  const isSelectedMeshCursor = selectedSource.startsWith("cursor:mesh:");
  const targetModel = isSelectedMock ? selectedSource.slice(5) : null;
  const wantedSavedModel = isSelectedMock ? targetModel : isSelectedMeshCursor ? selectedSource : null;
  const bareModel = useMemo(() => {
    if (!targetModel) return null;
    return targetModel.includes("/") ? targetModel.split("/").pop()! : targetModel;
  }, [targetModel]);

  const cursorDisplayName = useMemo(() => {
    if (!bareModel) return null;
    return `${bareModel} (AetherHub)`;
  }, [bareModel]);

  const isModelSynced = useMemo(() => {
    if (!cursorDisplayName) return false;
    return customModels.some((m) => {
      const ml = m.toLowerCase();
      return (
        ml === cursorDisplayName.toLowerCase() ||
        (bareModel && ml === bareModel.toLowerCase())
      );
    });
  }, [bareModel, cursorDisplayName, customModels]);

  const targetGatewayUrl = `http://127.0.0.1:${gatewayPort}/cursor/route`;
  const savedModelClean = savedRoute?.model?.trim() || null;
  const routeDirty = wantedSavedModel !== savedModelClean;
  const dirty = isLive && routeDirty;

  const meshCursorPeers = useMemo(() => {
    return peers.filter(
      (p) =>
        p.shared_channels?.includes("cursor") ||
        p.remote_models?.some((m) => m.toLowerCase().includes("cursor")),
    );
  }, [peers]);

  /**
   * 模型下拉的三组：Cursor 原生直通、各条本地通道、Mesh 共享。
   * Mesh 节点的模型只从 Mesh 那一组出：节点本身也是一条通道，按通道再列一遍就成了两份。
   */
  const sourceOptions: SelectOption[] = useMemo(() => {
    const native = "Cursor 原生直通";
    const opts: SelectOption[] = [
      { value: "cursor:local", label: "本机 Cursor 号池", group: native },
      ...meshCursorPeers.map((p) => ({
        value: `cursor:mesh:${p.node_id}`,
        label: `Mesh · ${p.device_name}`,
        meta: p.latency_ms > 0 ? <span className="mono">{p.latency_ms}ms</span> : undefined,
        group: native,
      })),
    ];
    for (const ch of channels) {
      if (ch.vendor === "aetherhub-mesh" || routeBlockReason(ch)) continue;
      for (const m of channelModels(local, channels, ch.id)) {
        const name = splitModelId(m, channels).name;
        opts.push({ value: `mock:${m}`, label: <span className="mono">{name}</span>, text: `${name} ${ch.label}`, group: ch.label });
      }
    }
    for (const ch of channels) {
      if (ch.vendor !== "aetherhub-mesh") continue;
      const where = `${ch.label}${ch.latencyMs ? ` · ${ch.latencyMs}ms` : ""}`;
      for (const m of modelsOf(ch)) {
        const name = splitModelId(m, channels).name;
        opts.push({ value: `mock:${m}`, label: <span className="mono">{name}</span>, text: `${name} ${ch.label}`, meta: where, group: "Mesh 共享" });
      }
    }
    // 存着的路由不在上面任何一组里（通道删了、停了）：照样列出来并选中，不悄悄换成第一项。
    if (!opts.some((o) => o.value === selectedSource)) {
      const raw = selectedSource.startsWith("mock:") ? selectedSource.slice(5) : selectedSource;
      opts.unshift({ value: selectedSource, label: <span className="mono">{raw}</span>, text: raw, meta: "当前路由 · 不可用", group: "当前" });
    }
    return opts;
  }, [channels, local, meshCursorPeers, selectedSource]);

  /** 扩展模型走哪条通道：写名字，不写 id。 */
  const targetChannelLabel = targetModel ? (channelById(channels, channelOfModel(channels, targetModel))?.label ?? null) : null;

  async function handleSyncCustomModel() {
    if (!cursorDisplayName) return;
    setSyncingModel(true);
    try {
      await crsrApi.syncCustomModel(cursorDisplayName);
      if (bareModel && bareModel !== cursorDisplayName) {
        // 裸名是给旧版 Cursor 的别名，加不上不影响主名。
        try {
          await crsrApi.syncCustomModel(bareModel);
        } catch {}
      }
      await refreshCustomModels();
      toast.ok(`已把「${cursorDisplayName}」加入 Cursor`, { detail: "在 Cursor 里 Reload Window 后就能在模型列表里选。" });
    } catch (e) {
      toast.error("加入 Cursor 失败", { detail: e });
    } finally {
      setSyncingModel(false);
    }
  }

  async function handleApply() {
    const verb = isLive ? "保存" : "接管并启动 Cursor";
    setBusy(true);
    setTestResult(null);
    try {
      if (gateway && !gateway.running) await setGatewayRunning(true);
      let syncError: unknown = null;
      if (wantedSavedModel) {
        await gatewayApi.setRoute("cursor", { model: wantedSavedModel });
        if (isSelectedMock && cursorDisplayName) {
          try {
            await crsrApi.syncCustomModel(cursorDisplayName);
            if (bareModel && bareModel !== cursorDisplayName) {
              try {
                await crsrApi.syncCustomModel(bareModel);
              } catch {}
            }
            await refreshCustomModels();
          } catch (e) {
            syncError = e;
          }
        }
      } else {
        await gatewayApi.setRoute("cursor", null);
      }

      if (patchLive) {
        await crsrApi.setGatewayUrl(targetGatewayUrl);
      } else if (!directLive) {
        // 零二进制补丁模式：不改 Cursor.app 任何字节，直接以 `--test-backend-url` 接管拉起
        await crsrApi.directLaunch();
      }
      gatewayChanged();
      toast.ok(isLive ? "路由已更新，下一轮对话立即生效" : "已以零补丁模式接管 Cursor");
      if (syncError) {
        toast.error(`「${cursorDisplayName}」没能加入 Cursor 的模型列表`, {
          detail: syncError,
          action: { label: "重试", onClick: () => void handleSyncCustomModel() },
        });
      }
      await onChanged();
    } catch (e) {
      toast.error(`${verb}失败`, { detail: e });
    } finally {
      setBusy(false);
    }
  }

  async function handleRevert() {
    const ok = await confirm("Cursor 将恢复官方直连，请求不再经过本地网关。", {
      title: "断开 Cursor IDE 的接入？",
      okLabel: T.disconnect,
      danger: true,
    });
    if (!ok) return;
    setBusy(true);
    setTestResult(null);
    try {
      if (directLive) {
        await crsrApi.directDetach(true);
      }
      if (patchLive) {
        await crsrApi.setGatewayUrl(null);
        await crsrApi.uninstall(false);
      }
      await gatewayApi.setRoute("cursor", null);
      gatewayChanged();
      toast.ok("已断开 Cursor IDE 的接入", { detail: "Cursor 已恢复官方直连。" });
      await onChanged();
    } catch (e) {
      toast.error("断开接入失败", { detail: e });
    } finally {
      setBusy(false);
    }
  }

  async function copyModelName() {
    if (!cursorDisplayName) return;
    try {
      await navigator.clipboard.writeText(cursorDisplayName);
      setCopiedModel(true);
      window.setTimeout(() => setCopiedModel(false), 2000);
    } catch (e) {
      toast.error("复制失败", { detail: e });
    }
  }

  async function runTest() {
    setTesting(true);
    setTestResult(null);
    const start = performance.now();
    const target = isSelectedMock ? `扩展模型 ${bareModel} · 官方模型直通` : "Cursor 原生号池";
    try {
      if (!gateway?.running) {
        setTestResult({ ok: false, target, durationMs: Math.round(performance.now() - start), error: "本地兼容网关尚未开启，请先点击顶部开关启动网关。" });
        return;
      }
      const key = await gatewayApi.revealKey();
      const res = await fetch(`http://127.0.0.1:${gatewayPort}/v1/models`, {
        method: "GET",
        headers: {
          Authorization: `Bearer ${key}`,
        },
      });
      const ok = res.ok;
      setTestResult({
        ok,
        target,
        durationMs: Math.round(performance.now() - start),
        error: ok ? undefined : `网关健康探测失败（HTTP ${res.status}）`,
      });
    } catch (err) {
      setTestResult({ ok: false, target, durationMs: Math.round(performance.now() - start), error: errorText(err) });
    } finally {
      setTesting(false);
    }
  }

  const primaryBtn = !isLive ? "接管并启动 Cursor" : dirty ? "保存路由" : null;

  const stateLook = cursorLook(status, direct, savedRoute);
  const hint = !isLive
    ? "免修改安装包，升级 Cursor 不失效；点击右侧即可拉起并接管"
    : dirty
      ? "有未保存的路由改动，保存后下一轮对话立即生效"
      : isSelectedMock
        ? `官方模型照常直通；选「${cursorDisplayName}」时由 AetherHub 转给${targetChannelLabel ? ` ${targetChannelLabel}` : "对应通道"}`
        : isSelectedMeshCursor
          ? "算力来自远端共享设备的 Cursor 号池（端到端加密）"
          : "请求经本机 Cursor 号池自动调度与接力";

  return (
    <section className="connect-section">
      <div className="cfg">
        {/* 与其他客户端同一副头部 */}
        <header className="cfg-head">
          <div className="cfg-identity">
            <strong className="cfg-client">Cursor IDE</strong>
            <span className="cfg-state">
              <span className={`ctile-dot is-${stateLook.tone}`} aria-hidden />
              {stateLook.label}
            </span>
            <span className="cfg-hint truncate" title={hint}>
              {hint}
            </span>
          </div>

          <div className="cfg-acts">
            {isLive ? (
              <button type="button" className="ti-key is-sm is-quiet is-danger" disabled={busy} onClick={() => void handleRevert()} data-tip="恢复官方直连">
                {T.disconnect}
              </button>
            ) : null}
            {isLive ? (
              <button type="button" className="ti-key is-sm" disabled={testing || busy} onClick={() => void runTest()}>
                {testing ? <Spinner /> : <ShellIcon name="play" size={12} />}
                测一下
              </button>
            ) : null}
            {primaryBtn ? (
              <button type="button" className="ti-key is-sm is-ink" disabled={busy} onClick={() => void handleApply()}>
                {busy ? <Spinner /> : null}
                {primaryBtn}
              </button>
            ) : (
              <span className="cfg-synced-pill">
                <Icon name="check" size={12} />
                已同步
              </span>
            )}
          </div>
        </header>

        <div className="ccur-body">
          {direct?.http2DisabledInSettings ? (
            <Banner
              tone="warn"
              title="检测到 Cursor 设置里关闭了 HTTP/2"
              hint="点「零补丁接管 Cursor」时会自动把 cursor.general.disableHttp2 恢复为 false，确保原生双向流正常。"
            />
          ) : null}

          <div className="croute-v-item">
            <div className="croute-v-head">
              <span className="croute-v-title">模型</span>
            </div>
            <div className="croute-v-control">
              <Select
                value={selectedSource}
                options={sourceOptions}
                onChange={setSelectedSource}
                label="Cursor 模型"
                searchable
                searchPlaceholder="搜索模型或通道"
                className="is-block"
              />
              {isSelectedMock && cursorDisplayName ? (
                <div className="ccur-pickline">
                  <span>
                    在 Cursor 里选 <code className="mono">{cursorDisplayName}</code>
                  </span>
                  <button type="button" className="btn btn-xs btn-quiet" onClick={() => void copyModelName()}>
                    {copiedModel ? <Icon name="check" size={12} /> : <Icon name="copy" size={12} />}
                    {copiedModel ? "已复制" : "复制模型名"}
                  </button>
                  {isModelSynced ? (
                    <span className="ccur-synced">
                      <span className="ctile-dot is-ok" aria-hidden />
                      已在 Cursor 模型列表
                    </span>
                  ) : (
                    <button type="button" className="btn btn-xs" disabled={syncingModel || busy} onClick={() => void handleSyncCustomModel()}>
                      {syncingModel ? <Spinner /> : null}
                      加入 Cursor
                    </button>
                  )}
                </div>
              ) : null}
            </div>
          </div>

          <div className="croute-v-item">
            <div className="croute-v-head">
              <span className="croute-v-title">账号级工具</span>
            </div>
            <div className="croute-v-control">
              <p className="cfg-empty-line">
                Cursor IDE 切号、CRSR API 注入与底座账号切换已收归至「账号 → Cursor」。
                <button
                  type="button"
                  className="linkish"
                  onClick={() => onGo(go("accounts", { platform: "cursor", accountTab: "panel", mode: "crsr" }))}
                >
                  前往 API 注入
                </button>
              </p>
            </div>
          </div>

          {testResult ? (
            <div className={`ctest ${testResult.ok ? "is-ok" : "is-bad"}`} role="status">
              <div className="ctest-head">
                <span className={`ctile-dot is-${testResult.ok ? "ok" : "bad"}`} aria-hidden />
                <span>{testResult.ok ? "通了" : "没通"}</span>
                <span className="faint tiny truncate">{testResult.target}</span>
                <span className="faint tiny mono">{fmtMs(testResult.durationMs)}</span>
              </div>
              {!testResult.ok ? <p className="ctest-text is-bad selectable">{testResult.error || "请求没能经过本地网关"}</p> : null}
            </div>
          ) : null}
        </div>
      </div>
    </section>
  );
}

/* ── 其他客户端（没有配置文件，手抄）─────────────────────────────────────── */

function OtherClients({ gateway, local, channels, peers, onGo }: { gateway: GatewayStatus | null; local: LocalModel[] | null; channels: LocalChannel[]; peers?: MeshPeer[]; onGo: (r: Route) => void }) {
  const [channel, setChannel] = useState<LocalChannelId | null>(null);
  const [model, setModel] = useState("");
  const [kind, setKind] = useState<"cline" | "continue" | "sdk">("cline");
  const [protocol, setProtocol] = useState<Protocol>("openai");
  const [lang, setLang] = useState<Lang>("curl");
  const { k, copied, copyPlain, copyWith } = useCopyWithKey();
  const ep = gatewayEndpoint(gateway);
  const usableFallback = useMemo(
    () => (gateway ? fallbackChannel(gateway, local, channels)?.id : channels.find((c) => !routeBlockReason(c))?.id) ?? null,
    [gateway, local, channels],
  );
  const ch = channel ?? usableFallback ?? defaultChannelId(gateway, channels);
  const ids = useMemo(() => channelModels(local, channels, ch), [local, channels, ch]);
  const defaultLocal = channels.find((c) => c.isDefault);

  useEffect(() => {
    setModel((m) => (ids.includes(m) ? m : (ids[0] ?? "")));
  }, [ids]);

  const keyText = k.visible && k.key ? k.key : KEY_PLACEHOLDER;

  return (
    <section className="connect-section">
      <div className="cfg">
        <header className="cfg-head">
          <div className="cfg-identity">
            <strong className="cfg-client">其他客户端 / SDK</strong>
            <span className="cfg-proto">OpenAI / Anthropic / Gemini v1beta 兼容</span>
            <span className="cfg-hint truncate">
              不带通道前缀的模型名走默认通道
              <button type="button" className="linkish" onClick={() => onGo(go("channels"))}>
                {defaultLocal?.label ?? "未设置"}
              </button>
              {defaultLocal?.unavailableReason ? "，它现在不可用" : ""}
            </span>
          </div>
        </header>
        <div className="cpanel-workbench">
          {/* 左栏：通道、模型与协议选择 */}
          <div className="cpanel-editor">
            <div className="cpanel-section-title">
              <span>路由</span>
            </div>
            <div className="croute-v-flow">
              <div className="croute-v-item">
                <div className="croute-v-head">
                  <span className="croute-v-title">通道</span>
                </div>
                <div className="croute-v-control">
                  <ChannelSelect channel={ch} onChange={(id) => setChannel(isChannelId(id, channels) ? id : null)} gateway={gateway} local={local} peers={peers} filterUnavailable />
                </div>
              </div>
              <div className="croute-v-item">
                <div className="croute-v-head">
                  <span className="croute-v-title">模型</span>
                </div>
                <div className="croute-v-control">
                  <ModelPicker value={model} options={ids.map((id) => ({ id }))} onChange={setModel} />
                </div>
              </div>

              <div className="croute-v-item">
                <div className="croute-v-head">
                  <span className="croute-v-title">客户端</span>
                </div>
                <Segmented
                  size="sm"
                  label="客户端"
                  value={kind}
                  items={[
                    { value: "cline", label: "Cline / 兼容客户端" },
                    { value: "continue", label: "Continue IDE" },
                    { value: "sdk", label: "SDK / cURL" },
                  ]}
                  onChange={setKind}
                />
              </div>

              {kind === "sdk" ? (
                <>
                  <div className="croute-v-item">
                    <div className="croute-v-head">
                      <span className="croute-v-title">协议</span>
                    </div>
                    <Segmented
                      size="sm"
                      label="协议"
                      value={protocol}
                      items={(Object.keys(PROTOCOL_INFO) as Protocol[]).map((p) => ({ value: p, label: PROTOCOL_INFO[p].label }))}
                      onChange={setProtocol}
                    />
                  </div>

                  <div className="croute-v-item">
                    <div className="croute-v-head">
                      <span className="croute-v-title">语言 / 工具</span>
                    </div>
                    <Segmented
                      size="sm"
                      label="语言 / 工具"
                      value={lang}
                      items={(Object.keys(LANG_LABEL) as Lang[]).map((l) => ({ value: l, label: LANG_LABEL[l] }))}
                      onChange={setLang}
                    />
                  </div>
                </>
              ) : null}
            </div>
          </div>

          {/* 右栏：生成的配置与代码 */}
          <div className="cpanel-inspector">
            <div className="cpanel-section-title">
              <span>配置</span>
              <KeyToggle visible={k.visible} onToggle={k.toggle} />
            </div>

            {kind === "cline" ? (
              <div className="stack-tight stack" style={{ gap: 10 }}>
                {clineFields(ep, keyText, model).map((f, i) => {
                  const isSecret = f.label === "API Key";
                  return (
                    <FieldRow
                      key={f.label}
                      label={f.label}
                      value={f.value}
                      secret={isSecret}
                      copied={copied === `cline-${i}`}
                      onCopy={() =>
                        isSecret
                          ? copyWith(`cline-${i}`, (key) => clineFields(ep, key, model)[i]!.value)
                          : copyPlain(`cline-${i}`, f.value)
                      }
                    />
                  );
                })}
              </div>
            ) : kind === "continue" ? (
              <div className="stack-tight stack" style={{ gap: 12 }}>
                <ConfigBlock
                  title={homePath(".continue/config.yaml")}
                  format="YAML"
                  code={continueYaml(ep, keyText, model)}
                  copied={copied === "continue"}
                  onCopy={() => copyWith("continue", (key) => continueYaml(ep, key, model))}
                />
              </div>
            ) : (
              <div className="stack-tight stack" style={{ gap: 12 }}>
                <FieldRow label="Base URL" value={protocolBase(protocol, ep)} secret={false} copied={copied === "sdk-base"} onCopy={() => copyPlain("sdk-base", protocolBase(protocol, ep))} />
                <ConfigBlock
                  title={lang === "curl" ? shellLabel() : lang === "python" ? "python" : "javascript"}
                  format={LANG_LABEL[lang]}
                  code={sdkSnippet(lang, protocol, ep, keyText, model)}
                  copied={copied === "sdk"}
                  onCopy={() => copyWith("sdk", (key) => sdkSnippet(lang, protocol, ep, key, model))}
                />
              </div>
            )}
          </div>
        </div>
      </div>
    </section>
  );
}

/* ── 小件 ─────────────────────────────────────────────────────────────────── */

function ConfigBlock({
  title,
  format,
  code,
  copied,
  onCopy,
  extraAction,
}: {
  title: string;
  format: string;
  code: string;
  copied: boolean;
  onCopy: () => void;
  extraAction?: ReactNode;
}) {
  const separatorIndex = Math.max(title.lastIndexOf("/"), title.lastIndexOf("\\"));
  const directory = separatorIndex >= 0 ? title.slice(0, separatorIndex + 1) : "";
  const name = separatorIndex >= 0 ? title.slice(separatorIndex + 1) : title;
  return (
    <div className="codeblock">
      <div className="codeblock-head">
        <span className="codeblock-file" aria-hidden />
        <span className="codeblock-path truncate" title={`${title}（写入时只改网关相关的键，其余配置不动）`}>
          {directory ? <span className="codeblock-directory">{directory}</span> : null}
          <span className="codeblock-name">{name}</span>
        </span>
        <span className="codeblock-format">{format}</span>
        {extraAction}
        <button type="button" className={`btn btn-sm btn-quiet codeblock-copy${copied ? " is-done" : ""}`} onClick={onCopy} title="复制时带上真实的访问口令">
          <Icon name={copied ? "check" : "copy"} size={13} />
          {copied ? "已复制" : "复制"}
        </button>
      </div>
      <pre className="codeblock-pre selectable">
        <Highlight code={code} />
      </pre>
    </div>
  );
}

function FieldRow({ label, value, copied, onCopy, secret = true }: { label: string; value: string; copied: boolean; onCopy: () => void; secret?: boolean }) {
  return (
    <div className="frow">
      <span className="frow-k">{label}</span>
      <code className="frow-v selectable truncate" title={value}>
        {value}
      </code>
      <button type="button" className={`btn btn-sm btn-icon btn-quiet${copied ? " is-done" : ""}`} onClick={onCopy} aria-label="复制" title={secret ? "复制时带上真实的访问口令" : "复制"}>
        <Icon name={copied ? "check" : "copy"} size={13} />
      </button>
    </div>
  );
}

function MobileQrModal({
  gateway,
  onChanged,
  onClose,
}: {
  gateway: GatewayStatus | null;
  onChanged: () => Promise<void>;
  onClose: () => void;
}) {
  const [lanIps, setLanIps] = useState<string[]>([]);
  const [enablingLan, setEnablingLan] = useState(false);
  const { copied, mark } = useCopied();

  useEffect(() => {
    void gatewayApi
      .localIps()
      .then((ips) => setLanIps(Array.isArray(ips) ? ips : []))
      .catch(() => setLanIps([]));
  }, []);

  const publicUrl = gateway?.settings.publicUrl?.trim();
  const primaryLanIp = lanIps[0] ?? null;
  const runningPort = gateway?.running?.addr ? Number(gateway.running.addr.split(":").pop()) : NaN;
  const gwPort = Number.isFinite(runningPort) && runningPort > 0 ? runningPort : (gateway?.settings.port ?? 8695);
  const bindHost = gateway?.settings.bindHost?.trim() || "127.0.0.1";
  const isLoopbackOnly =
    !publicUrl && (bindHost === "127.0.0.1" || bindHost === "localhost" || bindHost === "::1");
  const isRunning = Boolean(gateway?.running);

  let targetUrl: string;
  if (publicUrl) {
    targetUrl = IS_WEB_ADMIN ? publicUrl : `${publicUrl.replace(/\/+$/, "")}/v1`;
  } else if (IS_WEB_ADMIN && typeof window !== "undefined") {
    const proto = window.location.protocol === "https:" ? "https:" : "http:";
    const hostName = window.location.hostname;
    const portPart = window.location.port ? `:${window.location.port}` : "";
    const resolvedHost =
      (hostName === "127.0.0.1" || hostName === "localhost") && primaryLanIp
        ? primaryLanIp
        : hostName || primaryLanIp || "127.0.0.1";
    targetUrl = `${proto}//${resolvedHost}${portPart}`;
  } else {
    const host = primaryLanIp || "127.0.0.1";
    targetUrl = `http://${host}:${gwPort}/v1`;
  }

  async function enableLanAccess() {
    setEnablingLan(true);
    try {
      await gatewayApi.updateSettings({ bindHost: "0.0.0.0" });
      if (isRunning) {
        await gatewayApi.stop();
      }
      const next = await gatewayApi.start();
      gatewayChanged(next);
      await onChanged();
      toast.ok("已开启局域网访问 (0.0.0.0)，手机在同一 Wi-Fi 下即可直连");
    } catch (err) {
      toast.error("开启局域网访问失败", { detail: err });
    } finally {
      setEnablingLan(false);
    }
  }

  async function copyApiKey() {
    try {
      const key = await gatewayApi.revealKey();
      await navigator.clipboard.writeText(key);
      mark("qr-key");
      toast.ok("网关 API Key 已复制");
    } catch (err) {
      toast.error("复制 API Key 失败", { detail: err });
    }
  }

  return (
    <Modal
      compact
      title="扫码接入"
      subtitle={
        IS_WEB_ADMIN
          ? "手机或平板连入同一网络后扫码，即可在移动端浏览器打开工作台与管理台。"
          : "手机或平板连入同一 Wi-Fi 后扫码获取 OpenAI / Anthropic 兼容局域网接口地址。"
      }
      onClose={onClose}
      footer={
        <>
          {!IS_WEB_ADMIN ? (
            <button type="button" className="ti-key" onClick={() => void copyApiKey()}>
              <Icon name={copied === "qr-key" ? "check" : "copy"} size={13} />
              <span>{copied === "qr-key" ? "Key 已复制" : "复制 API Key"}</span>
            </button>
          ) : null}
          <button
            type="button"
            className="ti-key"
            onClick={() =>
              void (async () => {
                try {
                  await navigator.clipboard.writeText(targetUrl);
                  mark("qr");
                  toast.ok("接入地址已复制");
                } catch (err) {
                  toast.error("复制接入地址失败", { detail: err });
                }
              })()
            }
          >
            <Icon name={copied === "qr" ? "check" : "copy"} size={13} />
            <span>{copied === "qr" ? "已复制" : "复制地址"}</span>
          </button>
          <button type="button" className="ti-key is-ink" onClick={onClose}>
            完成
          </button>
        </>
      }
    >
      <div className="cqr">
        {!IS_WEB_ADMIN && (!isRunning || isLoopbackOnly) ? (
          <div className="cqr-notice">
            <span>
              {!isRunning
                ? "本地网关尚未启动，手机暂时无法连接。"
                : "当前仅允许本机 (127.0.0.1) 访问，局域网手机连入需放开监听。"}
            </span>
            <button
              type="button"
              className="ti-key is-ink"
              disabled={enablingLan}
              onClick={() => void enableLanAccess()}
            >
              {enablingLan ? <Spinner /> : null}
              <span>{enablingLan ? "开启中…" : "一键开启局域网访问"}</span>
            </button>
          </div>
        ) : null}
        <div className="cqr-frame">
          <QrCodeSvg text={targetUrl} size={184} />
        </div>
        <code className="cqr-url mono selectable truncate" title={targetUrl}>
          {targetUrl}
        </code>
      </div>
    </Modal>
  );
}
