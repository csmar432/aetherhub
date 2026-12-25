import { useEffect, useMemo, useRef, useState } from "react";
import { channelNames } from "../gateway/channelForm";
import {
  channelOfModel,
  defaultChannelOf,
  localChannels,
  modelsOf,
  peerPrefix,
  usableCandidate,
  type LocalChannel,
} from "../gateway/channels";
import {
  cleanPairingInput,
  concurrencyChoices,
  countdownText,
  normalizePairingCode,
  pairingProgress,
  secondsLeft,
} from "../gateway/pairing";
import {
  errorText,
  gateway as gatewayApi,
  meshGeneratePairingCode,
  meshGetStatus,
  meshPairDevice,
  meshRevokeAuthorizedPeer,
  meshSetSharing,
  meshSyncPeer,
  meshUnpairDevice,
  meshUpdateAuthorizedPeerChannels,
  meshUpdateHostChannel,
} from "../ipc/api";
import type { AuthorizedPeerInfo, HostChannel, MeshPeer, MeshStatus, PairingCodeInfo } from "../ipc/types";
import { channelMeta, FORMAT_POOL_IDS, routeForChannel } from "../registry/channels";
import { ChannelLogo } from "../relay/ChannelPicker";
import { gatewayChanged } from "../relay/gatewayBus";
import { useRelay } from "../relay/useRelay";
import { go, type Route } from "../shell/nav";
import { confirm } from "../ui/confirm";
import { Banner, Icon, Modal } from "../ui/primitives";
import { Segmented } from "../ui/Segmented";
import { toast } from "../ui/toast";
import { ChannelEditor, platformLabel, type EditorTarget } from "./channels/ChannelEditor";
import { SubKeysSection, useSubKeysCount } from "./channels/SubKeysSection";
import "./channels/channels.css";

type AdvancedSub = "routes" | "subkeys";
type Filter = "all" | "local" | "remote" | "shared";

let cachedMeshStatus: MeshStatus | null = null;

export function ChannelsPage({
  route,
  onGo,
  embedded = false,
}: {
  route: Route;
  onGo: (r: Route) => void;
  embedded?: boolean;
}) {
  useEffect(() => {
    if (route.sub === "models") {
      onGo(go("models", { channel: route.channel || "cursor" }));
    }
  }, [route.sub, route.channel, onGo]);

  return <ChannelsMainView route={route} onGo={onGo} embedded={embedded} />;
}

function ChannelsMainView({
  route,
  onGo,
  embedded = false,
}: {
  route: Route;
  onGo: (r: Route) => void;
  embedded?: boolean;
}) {
  const relay = useRelay({ catalogs: true });
  const [meshStatus, setMeshStatus] = useState<MeshStatus | null>(() => cachedMeshStatus);
  /** Mesh 状态头一回读完了（成没成都算）。有缓存时直接视为就绪，切页零闪烁。 */
  const [meshReady, setMeshReady] = useState(() => cachedMeshStatus !== null);
  /** 用户手动点了刷新、还没回来。后台每 6 秒的轮询不碰它：刷新键不该自己转圈、变灰。 */
  const [refreshing, setRefreshing] = useState(false);
  const meshFailing = useRef(false);
  const [advSub, setAdvSub] = useState<AdvancedSub>(() => (route.sub === "subkeys" ? "subkeys" : "routes"));
  const [filter, setFilter] = useState<Filter>("all");
  const [search, setSearch] = useState<string>(route.sub ? "" : route.channel ?? "");
  const [subKeyCreateSignal, setSubKeyCreateSignal] = useState(0);
  const [subKeyReloadSignal, setSubKeyReloadSignal] = useState(0);
  const subKeysCount = useSubKeysCount();

  useEffect(() => {
    if (route.sub === "subkeys") {
      setAdvSub("subkeys");
    } else if (route.sub === "routes" || route.sub === "new" || route.sub === "edit" || route.sub === "pool" || route.channel) {
      setAdvSub("routes");
    }
  }, [route.sub, route.channel]);

  useEffect(() => {
    if (route.channel && !route.sub) {
      setSearch(route.channel);
    }
  }, [route.channel, route.sub]);

  const [connectModalOpen, setConnectModalOpen] = useState<boolean>(false);
  /** 正在出借（或管理出借）的那条通道。 */
  const [lending, setLending] = useState<LocalChannel | null>(null);
  /** 正在编辑可访问通道列表的已授权设备。 */
  const [editingPeer, setEditingPeer] = useState<AuthorizedPeerInfo | null>(null);
  const [syncingPeerId, setSyncingPeerId] = useState<string | null>(null);

  // 新建 / 编辑通道：选平台 → 起名字和前缀 → 挑号，一个弹窗里走完。同一个平台可以建好几条。
  const [editor, setEditor] = useState<EditorTarget | null>(null);

  // Pairing form
  const [pairCode, setPairCode] = useState<string>("");
  const [pairAlias, setPairAlias] = useState<string>("");
  const [pairingBusy, setPairingBusy] = useState<boolean>(false);
  const [pairingError, setPairingError] = useState<string | null>(null);

  /** 读一次 Mesh 状态。`manual` = 用户点的刷新：失败每次都说；轮询失败只在「由好变坏」那一下说一次。 */
  async function loadMesh(manual = false) {
    try {
      const next = await meshGetStatus();
      cachedMeshStatus = next;
      setMeshStatus(next);
      meshFailing.current = false;
    } catch (e) {
      if (manual || !meshFailing.current) toast.error("没读到 Mesh 状态", { detail: e });
      meshFailing.current = true;
    } finally {
      setMeshReady(true);
    }
  }

  useEffect(() => {
    void loadMesh();
    const timer = window.setInterval(() => void loadMesh(), 6000);
    return () => window.clearInterval(timer);
  }, []);

  async function refresh() {
    setRefreshing(true);
    try {
      const out = await gatewayApi.refreshAllCatalogs().catch(() => null);
      await Promise.all([relay.reload(), loadMesh(true)]);
      if (out && out.refreshedPools > 0) {
        toast.ok(`已同步 ${out.refreshedPools} 个活跃渠道的最新模型目录`);
      }
    } finally {
      setRefreshing(false);
    }
  }

  const peers: MeshPeer[] = useMemo(
    () => meshStatus?.peers ?? [],
    [meshStatus?.peers],
  );

  const locals = useMemo(
    () => localChannels(relay.gateway, relay.local, peers),
    [relay.gateway, relay.local, peers],
  );

  // 设置里写的默认通道。它可能已经被删了：那样谁都不标「默认」，页面顶上提示去另设一条。
  const defaultInfo = useMemo(() => defaultChannelOf(relay.gateway, locals), [relay.gateway, locals]);
  const defaultId = defaultInfo.id;

  /** 关掉编辑框；是从别的页面带着 `?sub=…` 打开的，顺手把地址收回来，刷新页面不会再弹。 */
  function closeEditor() {
    setEditor(null);
    if (route.sub === "new" || route.sub === "edit" || route.sub === "pool") {
      onGo(go("connect", { connectTab: "channels" }));
    }
  }

  const isBuiltinPool = (ch: Pick<LocalChannel, "id" | "platform">) =>
    channelMeta(ch.platform)?.group === "pools" ||
    channelMeta(ch.id)?.group === "pools" ||
    FORMAT_POOL_IDS.has(ch.platform) ||
    FORMAT_POOL_IDS.has(ch.id);

  // 从别的页面带着 `?sub=new&channel=<平台>` / `?sub=edit&channel=<通道>` 过来：直接打开编辑框。
  useEffect(() => {
    if (!relay.gateway) return;
    if (route.sub === "new") {
      setEditor({ mode: "create", platform: route.channel ?? null });
    } else if ((route.sub === "edit" || route.sub === "pool") && route.channel) {
      const ch = locals.find((c) => c.id === route.channel && c.kind !== "mesh");
      if (ch && isBuiltinPool(ch)) {
        onGo(routeForChannel(ch.platform, ch.id));
      } else if (ch && ch.id !== "cursor") {
        setEditor({ mode: "edit", channel: ch });
      } else if (route.sub === "pool") {
        onGo(routeForChannel(route.channel));
      }
    }
    // 只在地址变了时打开一次；之后关不关归用户。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [route.sub, route.channel, Boolean(relay.gateway)]);

  const sharedHostChannels = useMemo(
    () => (meshStatus?.host_channels ?? []).filter((h) => h.enabled),
    [meshStatus?.host_channels],
  );
  const authorized = meshStatus?.authorized_peers ?? [];

  async function handleSetDefault(ch: LocalChannel) {
    try {
      await gatewayApi.updateSettings({ defaultChannel: ch.id });
      toast.ok(`已把「${ch.label}」设为默认通道`);
    } catch (e) {
      toast.error("没能设为默认通道", { detail: e });
      return;
    }
    // 默认通道是网关设置：概览、接入页的 useRelay 跟着重读，这一页也在其中。
    gatewayChanged();
  }

  // 接入 Mesh：填对方给的配对码。码是用户填的，失败原因写在输入框下面，改了能直接再连。
  async function handlePairRemote() {
    const code = normalizePairingCode(pairCode);
    if (!code) {
      setPairingError("配对码应为 16 位，形如 NX-CFGH-JKMN-PQRT-VWXY");
      return;
    }
    setPairingBusy(true);
    setPairingError(null);
    try {
      const peer = await meshPairDevice(code, pairAlias.trim() || undefined);
      setConnectModalOpen(false);
      setPairCode("");
      setPairAlias("");
      toast.ok(`已接入「${peer?.device_name || pairAlias.trim() || "远端设备"}」`);
      void loadMesh();
      gatewayChanged();
    } catch (e) {
      setPairingError(errorText(e) || "连接失败：配对码可能已过期或已被使用");
    } finally {
      setPairingBusy(false);
    }
  }

  // 撤销一台使用方设备的授权（出借方）。对方正在用的话，它的下一个请求就会被拒，所以先问一句。
  async function handleRevokeAuthorized(ap: AuthorizedPeerInfo) {
    const name = ap.device_name || "未命名设备";
    const ok = await confirm("对方的下一个请求会被拒绝。要再用，得用新的配对码重新配对。", {
      title: `撤销「${name}」的授权？`,
      okLabel: "撤销授权",
      danger: true,
    });
    if (!ok) return;
    try {
      await meshRevokeAuthorizedPeer(ap.pubkey);
      toast.ok(`已撤销「${name}」的授权`);
    } catch (e) {
      toast.error("撤销授权失败", { detail: e });
      return;
    }
    void loadMesh();
  }

  // 断开一台远端设备（使用方）：它借来的模型立即不能用了，接在上面的客户端会开始报错。
  async function handleUnpairPeer(peer: MeshPeer) {
    const clients = poweringMap.get(peer.device_name.toLowerCase()) ?? poweringMap.get(peer.node_id) ?? [];
    const ok = await confirm(
      <>
        断开后这台设备的模型立即不可用，写着 <span className="mono">{peerPrefix(peer.device_name)}/…</span> 的请求会失败；要再用得重新配对。
        {clients.length > 0 ? `${clients.join("、")} 正接在它上面，断开后要到「接入」页给它们换一条通道。` : null}
      </>,
      { title: `断开「${peer.device_name}」？`, okLabel: "断开", danger: true },
    );
    if (!ok) return;
    try {
      await meshUnpairDevice(peer.node_id);
      toast.ok(`已断开「${peer.device_name}」`);
    } catch (e) {
      toast.error("断开失败", { detail: e });
      return;
    }
    void loadMesh();
    gatewayChanged();
  }

  async function handleSyncPeer(peer: MeshPeer) {
    setSyncingPeerId(peer.node_id);
    try {
      await meshSyncPeer(peer.node_id);
      toast.ok(`已同步「${peer.device_name}」的最新通道与模型`);
      await loadMesh();
      gatewayChanged();
    } catch (e) {
      toast.error("同步远端目录失败", { detail: e });
    } finally {
      setSyncingPeerId(null);
    }
  }

  // Filter channels
  const query = search.trim().toLowerCase();

  // 用户建的通道一律列出来——建了就在，删了才没。Cursor 不是建出来的：它的号池里放了号才露面
  // （对话中转已经停用，留着它只为生图和老路由）。它还是默认通道时，顶上会提示另设一条。
  const actualLocals = useMemo(
    () =>
      locals.filter((c) => {
        if (c.kind === "mesh") return false;
        if (c.id !== "cursor") return true;
        return c.lane.candidates.length + c.lane.missing.length > 0;
      }),
    [locals],
  );
  const userChannelCount = useMemo(() => actualLocals.filter((c) => c.id !== "cursor").length, [actualLocals]);
  /** 默认通道还是出厂的 Cursor：它的对话中转已经停用，裸名请求会被拒。有了自己的通道才提这一句。 */
  const defaultIsDeadCursor = Boolean(
    defaultInfo.channel?.id === "cursor" && defaultInfo.channel.unavailableReason && userChannelCount > 0,
  );

  const searchLocals = useMemo(() => {
    if (!query) return actualLocals;
    return actualLocals.filter((ch) => {
      const matchName = ch.label.toLowerCase().includes(query) || ch.id.toLowerCase().includes(query);
      const matchVendor =
        ch.vendor.toLowerCase().includes(query) ||
        ch.platform.toLowerCase().includes(query) ||
        platformLabel(ch.platform).toLowerCase().includes(query);
      const matchModels = modelsOf(ch).some((m) => m.toLowerCase().includes(query));
      return matchName || matchVendor || matchModels;
    });
  }, [actualLocals, query]);

  const searchPeers = useMemo(() => {
    if (!query) return peers;
    return peers.filter((p) => {
      const matchName =
        p.device_name.toLowerCase().includes(query) || peerPrefix(p.device_name).includes(query) || p.node_id.toLowerCase().includes(query);
      const matchModels = p.remote_models.some((m) => m.toLowerCase().includes(query));
      return matchName || matchModels;
    });
  }, [peers, query]);

  const filteredLocals = useMemo(() => {
    if (filter === "remote") return [];
    if (filter === "shared") {
      return searchLocals.filter((ch) => sharedHostChannels.some((h) => h.channel_id === ch.id));
    }
    return searchLocals;
  }, [searchLocals, filter, sharedHostChannels]);

  const filteredPeers = useMemo(() => {
    if (filter === "local" || filter === "shared") return [];
    return searchPeers;
  }, [searchPeers, filter]);

  const sharedMatchesCount = useMemo(() => {
    return searchLocals.filter((ch) => sharedHostChannels.some((h) => h.channel_id === ch.id)).length;
  }, [searchLocals, sharedHostChannels]);

  // 计算各通道实际供能的具体客户端软件
  const poweringMap = useMemo(() => {
    const map = new Map<string, string[]>();
    const routes = relay.gateway?.routes ?? {};
    const clientNames: Record<string, string> = {
      cursor: "Cursor IDE",
      claude: "Claude Code",
      codex: "Codex CLI",
      gemini: "Gemini CLI",
      qwencode: "Qwen Code",
      droid: "Factory Droid",
      aider: "Aider",
      goose: "Goose",
      opencode: "OpenCode",
      grok: "Grok CLI",
      pi: "Pi",
      dsh: "DeepSeek Harness",
    };
    for (const [tool, r] of Object.entries(routes)) {
      if (!r?.model) continue;
      const toolName = clientNames[tool] || tool;
      // 前缀按通道自己报的认：别名（codex/、xai/）落到这个平台排在最前的那条，Mesh 节点按设备名。
      if (r.model.startsWith("cursor:mesh:")) {
        const targetNode = r.model.slice("cursor:mesh:".length).trim();
        const pm = peers.find((p) => p.node_id === targetNode);
        const key = pm ? pm.device_name.toLowerCase() : targetNode;
        const list = map.get(key) ?? [];
        if (!list.includes(toolName)) list.push(toolName);
        map.set(key, list);
        continue;
      }
      const slash = r.model.indexOf("/");
      let chId = slash > 0 ? channelOfModel(locals, r.model) : defaultId;
      const peerMatch = peers.find((p) => p.device_name.toLowerCase() === chId.toLowerCase() || p.node_id === chId);
      if (peerMatch) chId = peerMatch.device_name.toLowerCase();
      const list = map.get(chId) ?? [];
      if (!list.includes(toolName)) list.push(toolName);
      map.set(chId, list);
    }
    return map;
  }, [relay.gateway?.routes, defaultId, peers, locals]);

  const shown = filteredPeers.length + filteredLocals.length;
  /** 两样都读完了才说「没有」：头一轮没回来时什么都不画，不先闪一下空态。 */
  const settled = !relay.loading && meshReady;
  const openCreate = () => setEditor({ mode: "create" });
  const openConnect = () => {
    setPairCode("");
    setPairAlias("");
    setPairingError(null);
    setConnectModalOpen(true);
  };

  function switchAdvSub(next: AdvancedSub) {
    setAdvSub(next);
    onGo(go("connect", { connectTab: "channels", sub: next === "subkeys" ? "subkeys" : "routes" }));
  }

  const totalChannels = actualLocals.length + peers.length;
  const showFilterBar = totalChannels > 0 || Boolean(query) || filter !== "all";
  void embedded;

  const advancedActions =
    advSub === "routes" ? (
      <>
        <button type="button" className="ti-key" onClick={openConnect}>
          <Icon name="mesh" size={14} />
          接入 Mesh
        </button>
        <button type="button" className="ti-key is-ink" onClick={openCreate}>
          <Icon name="plus" size={14} />
          新建通道
        </button>
        <button
          type="button"
          className="ti-key is-icon tip-end"
          disabled={refreshing}
          onClick={() => void refresh()}
          aria-label="刷新"
          data-tip="刷新"
        >
          <Icon name="refresh" size={14} className={refreshing ? "is-spinning" : undefined} />
        </button>
      </>
    ) : (
      <>
        <button type="button" className="ti-key is-ink" onClick={() => setSubKeyCreateSignal((n) => n + 1)}>
          <Icon name="plus" size={14} />
          新建子密钥
        </button>
        <button
          type="button"
          className="ti-key is-icon tip-end"
          onClick={() => setSubKeyReloadSignal((n) => n + 1)}
          aria-label="刷新"
          data-tip="刷新"
        >
          <Icon name="refresh" size={14} />
        </button>
      </>
    );

  return (
    <div className="chn">
      <div className="chn-adv-seg">
        <Segmented<AdvancedSub>
          label="多通道或分发子密钥"
          value={advSub}
          onChange={switchAdvSub}
          items={[
            { value: "routes", label: "自定义通道 & Mesh", count: settled ? totalChannels : null },
            { value: "subkeys", label: "分发子密钥", count: subKeysCount && subKeysCount > 0 ? subKeysCount : null },
          ]}
        />
        <div className="chn-actions">{advancedActions}</div>
      </div>

      {advSub === "subkeys" ? (
            <SubKeysSection
              publicUrl={relay.gateway?.settings.publicUrl}
              createSignal={subKeyCreateSignal}
              reloadSignal={subKeyReloadSignal}
            />
          ) : (
            <>
          {showFilterBar ? (
            <div className="chn-bar">
              <Segmented<Filter>
                label="筛选通道"
                value={filter}
                onChange={setFilter}
                items={[
                  { value: "all", label: "全部", count: searchLocals.length + searchPeers.length },
                  { value: "local", label: "本地", count: searchLocals.length },
                  { value: "remote", label: "远端", count: searchPeers.length },
                  ...(sharedHostChannels.length > 0 || filter === "shared"
                    ? [{ value: "shared" as Filter, label: "出借中", count: sharedMatchesCount }]
                    : []),
                ]}
              />
              <label className="ti-search chn-search">
                <Icon name="search" size={13} />
                <input
                  value={search}
                  placeholder="搜索通道或模型"
                  spellCheck={false}
                  onChange={(e) => setSearch(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.key === "Escape" && search) {
                      e.preventDefault();
                      setSearch("");
                    }
                  }}
                />
                {search ? (
                  <button type="button" className="ti-search-x" onClick={() => setSearch("")} aria-label="清空">
                    <Icon name="close" size={10} />
                  </button>
                ) : null}
              </label>
            </div>
          ) : null}

          {/* 默认通道被删了、或还是停用了的 Cursor：没写前缀的请求会被拒，提醒一句去另设一条。
          一条通道都没有时不提：下面的空状态就是让人去建，建好的第一条自动成为默认。 */}
      {relay.gateway && !defaultInfo.channel && defaultId !== "mesh" && userChannelCount > 0 ? (
        <Banner
          tone="warn"
          title={
            <>
              默认通道 <span className="mono">{defaultId}/</span> 已经不在了
            </>
          }
          hint="没写前缀的请求现在会被拒绝。在下面挑一条通道「设为默认」。"
        />
      ) : defaultIsDeadCursor ? (
        <Banner tone="warn" title="默认通道还是 Cursor，它的对话中转已经停用" hint="没写前缀的请求会被拒绝。在下面挑一条通道「设为默认」。" />
      ) : null}

      {/* 出借：只有在出借、或有设备被授权时才出现。一行状态 + 一张不套框的设备表。 */}
      {sharedHostChannels.length > 0 || authorized.length > 0 ? (
        <section className="chn-lend" aria-label="Mesh 出借">
          <header className="chn-lend-head">
            <span className="chn-lend-title">
              <Icon name="mesh" size={14} />
              Mesh 出借
            </span>
            {meshStatus?.connected ? (
              <span className="chn-state is-ok" title="出借隧道已连上协调服务器">
                {meshStatus.tunnel_encrypted ? "已连接 · TLS" : "已连接 · 明文（仅调试）"}
              </span>
            ) : (
              <span className={`chn-state${meshStatus?.tunnel_error ? " is-bad" : ""}`} title={meshStatus?.tunnel_error ?? undefined}>
                {meshStatus?.tunnel_error ? "未连接" : "连接中…"}
              </span>
            )}
            <span className="grow" />
            <span className="chn-fp" title="本机设备指纹：对方设备上显示的是同一串，可以用来核对">
              本机指纹 <span className="mono selectable">{meshStatus?.fingerprint || "—"}</span>
            </span>
          </header>
          {!meshStatus?.connected && meshStatus?.tunnel_error ? <p className="chn-lend-err">{meshStatus.tunnel_error}</p> : null}
          {authorized.length > 0 ? (
            <ul className="chn-lend-list" aria-label="已授权的设备">
              {authorized.map((ap) => (
                <li key={ap.pubkey} className="chn-lend-row">
                  <span className="chn-lend-name truncate" title={ap.device_name}>
                    {ap.device_name || "未命名设备"}
                  </span>
                  <span className="chn-lend-fp mono selectable" title="对方设备的公钥指纹">
                    {ap.fingerprint}
                  </span>
                  <span className="grow" />
                  <span className="chn-lend-meta">
                    {ap.channels.length > 0 ? channelNames(ap.channels, locals).join("、") : "无可用通道"}
                    {" · "}
                    {ap.last_seen_at > 0 ? relTime(ap.last_seen_at) : "尚未使用"}
                  </span>
                  {sharedHostChannels.length > 0 ? (
                    <button type="button" className="ti-key is-sm is-quiet" onClick={() => setEditingPeer(ap)}>
                      通道权限
                    </button>
                  ) : null}
                  <button type="button" className="ti-key is-sm is-quiet is-danger" onClick={() => void handleRevokeAuthorized(ap)}>
                    撤销授权
                  </button>
                </li>
              ))}
            </ul>
          ) : null}
        </section>
      ) : null}

      <div className="chn-grid">
        {/* 远端设备：接进来的 Mesh 节点。 */}
        {filteredPeers.map((peer) => {
          // 通道 id 是小写的设备名（模型页、接入页都按它认这台设备）；前缀是写进模型 id 的那一段。
          const id = peer.device_name.toLowerCase();
          const prefix = peerPrefix(peer.device_name);
          const clients = poweringMap.get(id) ?? poweringMap.get(peer.node_id) ?? [];
          // 节点 id 自己就带 node_ 前缀，再拼一次就成了 node_node_xxx。
          const node = peer.fingerprint ? peer.fingerprint.split("-").slice(0, 3).join("-") : `node_${peer.node_id.replace(/^node_/, "").slice(0, 8)}`;
          const nModels = peer.remote_models.length;
          return (
            <article key={peer.node_id} className="chn-card">
              <header className="chn-card-head">
                <span className="chn-logo is-peer" aria-hidden>
                  <Icon name="mesh" size={16} />
                </span>
                <div className="chn-names">
                  <span className="chn-name truncate" title={peer.device_name}>
                    {peer.device_name}
                  </span>
                  <span className="chn-prefix mono truncate" title={`${prefix}/*`}>
                    {prefix}/*
                  </span>
                </div>
                <div className="chn-badges">
                  {peer.pubkey ? (
                    <span className="chn-badge is-icon" aria-label="端到端加密" data-tip="端到端加密">
                      <Icon name="lock" size={11} />
                    </span>
                  ) : null}
                  {peer.latency_ms > 0 ? <span className="chn-badge is-ok mono">{peer.latency_ms} ms</span> : null}
                </div>
              </header>
              <div className="chn-stats">
                <div className="chn-stat" title={`节点 ${peer.node_id}${peer.fingerprint ? `\n公钥指纹 ${peer.fingerprint}` : ""}`}>
                  <span className="chn-stat-k">{peer.fingerprint ? "公钥指纹" : "节点"}</span>
                  <span className="chn-stat-v mono">{node}</span>
                </div>
                {nModels > 0 ? (
                  <button type="button" className="chn-stat is-link" onClick={() => onGo(go("models", { channel: id }))}>
                    <span className="chn-stat-k">模型</span>
                    <span className="chn-stat-v">
                      {nModels} 个
                      <Icon name="chevron" size={11} className="chn-stat-go" />
                    </span>
                  </button>
                ) : (
                  <div className="chn-stat">
                    <span className="chn-stat-k">模型</span>
                    <span className="chn-stat-v is-dim">待同步</span>
                  </div>
                )}
              </div>
              <footer className="chn-card-foot">
                <Clients list={clients} />
                <div className="row" style={{ gap: 6 }}>
                  <button
                    type="button"
                    className="ti-key is-sm is-quiet"
                    disabled={syncingPeerId === peer.node_id}
                    title="经加密隧道拉取对方最新开放给我的通道与模型"
                    onClick={() => void handleSyncPeer(peer)}
                  >
                    {syncingPeerId === peer.node_id ? "同步中…" : "同步"}
                  </button>
                  <button type="button" className="ti-key is-sm is-quiet is-danger" onClick={() => void handleUnpairPeer(peer)}>
                    断开
                  </button>
                </div>
              </footer>
            </article>
          );
        })}

        {/* 本地通道：用户建的（某个平台 + 挑进来的号），以及 Cursor 和内置号池。 */}
        {filteredLocals.map((ch) => {
          const isDefault = ch.id === defaultId;
          const isCursor = ch.id === "cursor";
          const isPool = isBuiltinPool(ch);
          const allModels = modelsOf(ch);
          const isShared = sharedHostChannels.some((h) => h.channel_id === ch.id);
          const prefix = ch.prefixes[0]?.replace(/\/$/, "") || ch.id;
          const aliases = ch.prefixes.slice(1).map((p) => p.replace(/\/$/, ""));
          // 号数按挑进来的算（含暂停、掉登录、删掉的），能用的按接力队里的算。
          const total = isCursor ? ch.lane.candidates.length : Math.max(ch.members.length, ch.lane.candidates.length);
          const ready = ch.lane.candidates.filter(usableCandidate).length;
          const tone = total === 0 ? "is-off" : ready === 0 ? "is-bad" : ready < total ? "is-warn" : "is-ok";
          const unit = ch.platform === "provider" ? "家" : "个";
          const platformName = platformLabel(ch.platform);
          const openEditor = () => setEditor({ mode: "edit", channel: ch });
          const onManageAccounts = isCursor
            ? () => onGo(go("accounts", { platform: "cursor" }))
            : isPool
              ? () => onGo(routeForChannel(ch.platform, ch.id))
              : openEditor;
          return (
            <article key={ch.id} className={`chn-card${isDefault ? " is-default" : ""}`}>
              <header className="chn-card-head">
                <span className="chn-logo" aria-hidden>
                  <ChannelLogo id={ch.platform} size={18} />
                </span>
                <div className="chn-names">
                  <span className="chn-name truncate">{ch.label}</span>
                  <span
                    className="chn-prefix mono truncate"
                    title={isCursor ? "原生直通" : aliases.length ? `也认 ${aliases.map((a) => `${a}/`).join("、")}` : undefined}
                  >
                    {prefix}/*{!isCursor && platformName.toLowerCase() !== ch.label.toLowerCase() ? ` · ${platformName}` : ""}
                  </span>
                </div>
                {/* 「默认」和「设为默认」占同一个位置：哪条是默认一眼看得出，别的每条都在同一处给出那一下。 */}
                <div className="chn-badges">
                  {isShared ? <span className="chn-badge">出借中</span> : null}
                  {isDefault ? (
                    <span className="chn-badge is-accent" title="裸模型名、没写前缀的请求走这条通道">
                      默认
                    </span>
                  ) : !isCursor ? (
                    <button type="button" className="chn-set-default" onClick={() => void handleSetDefault(ch)} title="裸模型名、没写前缀的请求走这条通道">
                      设为默认
                    </button>
                  ) : null}
                  {!isCursor && !isPool ? (
                    <button type="button" className="chn-card-edit" onClick={openEditor} aria-label={`编辑 ${ch.label}`} data-tip="编辑">
                      <Icon name="pencil" size={12} />
                    </button>
                  ) : null}
                </div>
              </header>
              <div className="chn-stats">
                <button
                  type="button"
                  className="chn-stat is-link"
                  onClick={onManageAccounts}
                  title={
                    total > 0
                      ? `${total} ${unit}${ch.platform === "provider" ? "供应商" : "号"}，${ready} ${unit}可用`
                      : isCursor || isPool
                        ? "去账号页管理号池"
                        : "还没挑号进来"
                  }
                >
                  <span className="chn-stat-k">{ch.platform === "provider" ? "供应商" : "账号"}</span>
                  <span className="chn-stat-v">
                    <span className={`chn-dot ${tone}`} aria-hidden />
                    {total > 0 ? `${total} ${unit}` : isCursor || isPool ? "未添加" : "未挑号"}
                    {total > 0 && ready < total ? <span className="chn-stat-warn">{ready} {unit}可用</span> : null}
                    <Icon name="chevron" size={11} className="chn-stat-go" />
                  </span>
                </button>
                {/* 一个模型都没有就是没有：以前写「全部可用」，其实这条通道一个请求都接不了。也不给去模型页的箭头，那边是空的。 */}
                {allModels.length > 0 ? (
                  <button type="button" className="chn-stat is-link" onClick={() => onGo(go("models", { channel: ch.id }))}>
                    <span className="chn-stat-k">模型</span>
                    <span className="chn-stat-v">
                      {allModels.length} 个
                      <Icon name="chevron" size={11} className="chn-stat-go" />
                    </span>
                  </button>
                ) : (
                  <div className="chn-stat">
                    <span className="chn-stat-k">模型</span>
                    <span className="chn-stat-v is-dim">暂无模型</span>
                  </div>
                )}
              </div>
              <footer className="chn-card-foot">
                <Clients list={poweringMap.get(ch.id) ?? []} />
                <button
                  type="button"
                  className="ti-key is-sm is-quiet"
                  disabled={isCursor ? ready === 0 && !isShared : Boolean(ch.unavailableReason)}
                  title={
                    isCursor
                      ? ready === 0
                        ? "先往网关号池加入至少一个可用的 Cursor 账号，才能出借原生 Cursor 协议"
                        : "零补丁全双工中继出借：把本机 Cursor 号池安全出借给配对设备"
                      : ch.unavailableReason
                        ? "这条通道当前不可用"
                        : undefined
                  }
                  onClick={() => setLending(ch)}
                >
                  {isShared ? "管理出借" : "出借"}
                </button>
              </footer>
            </article>
          );
        })}
      </div>

      {/* 一条自己的通道都没有（全新安装）：就算接着 Mesh 设备、Cursor 里有号，也把「新建通道」摆出来。 */}
      {userChannelCount === 0 && !query && (filter === "all" || filter === "local") && relay.gateway && shown > 0 ? (
        <div className="chn-empty is-inline">
          <p className="chn-empty-title">还没有自己的通道</p>
          <p className="chn-empty-sub">选一个平台、挑几个号，它就是一条通道；客户端写上它的前缀就走它。</p>
          <button type="button" className="ti-key is-sm" onClick={openCreate}>
            <Icon name="plus" size={13} />
            新建通道
          </button>
        </div>
      ) : null}

      {shown === 0 && settled ? (
        <EmptyState
          query={search.trim()}
          filter={filter}
          onClearSearch={() => setSearch("")}
          onCreate={openCreate}
          onConnect={openConnect}
        />
      ) : null}
        </>
      )}

      {lending ? (
        <LendDialog
          key={lending.id}
          channel={lending}
          host={(meshStatus?.host_channels ?? []).find((h) => h.channel_id === lending.id) ?? null}
          users={authorized.filter((ap) => ap.channels.some((c) => c.toLowerCase() === lending.id.toLowerCase()))}
          onChanged={() => loadMesh()}
          onClose={() => setLending(null)}
        />
      ) : null}

      {editingPeer ? (
        <PeerChannelsDialog
          key={editingPeer.pubkey}
          peer={editingPeer}
          sharedChannels={sharedHostChannels}
          locals={locals}
          onChanged={() => loadMesh()}
          onClose={() => setEditingPeer(null)}
        />
      ) : null}

      {/* 接入 Mesh：填对方给的配对码。 */}
      {connectModalOpen ? (
        <Modal
          compact
          onClose={() => setConnectModalOpen(false)}
          title="接入 Mesh"
          footer={
            <>
              <button type="button" className="ti-key" onClick={() => setConnectModalOpen(false)}>
                取消
              </button>
              <button
                type="button"
                className="ti-key is-ink"
                disabled={pairingBusy || normalizePairingCode(pairCode) === null}
                onClick={() => void handlePairRemote()}
              >
                {pairingBusy ? "连接中…" : "连接"}
              </button>
            </>
          }
        >
          <div className="chn-dialog">
            <p className="chn-dialog-lead">在另一台设备的通道卡片上点「出借」，把生成的配对码填在这里。</p>
            <label className="chn-field">
              <span className="chn-field-head">
                <span className="chn-field-k">配对码</span>
                {pairCode.length > 0 ? <span className="chn-field-hint mono">{pairingProgress(pairCode)} / 16</span> : null}
              </span>
              <input
                className="chn-input chn-code-input mono"
                value={pairCode}
                placeholder="NX-XXXX-XXXX-XXXX-XXXX"
                maxLength={32}
                spellCheck={false}
                autoComplete="off"
                onChange={(e) => {
                  setPairCode(cleanPairingInput(e.target.value));
                  setPairingError(null);
                }}
                onKeyDown={(e) => {
                  if (e.key === "Enter" && normalizePairingCode(pairCode) !== null && !pairingBusy) {
                    void handlePairRemote();
                  }
                }}
                autoFocus
              />
            </label>
            <label className="chn-field">
              <span className="chn-field-head">
                <span className="chn-field-k">名称</span>
                <span className="chn-field-hint">可选</span>
              </span>
              <input className="chn-input" value={pairAlias} placeholder="例如：家里的台式机" onChange={(e) => setPairAlias(e.target.value)} />
            </label>
            {pairingError ? <p className="chn-dialog-err">{pairingError}</p> : null}
            <p className="chn-dialog-foot">
              本机指纹 <span className="mono selectable">{meshStatus?.fingerprint || "—"}</span>
            </p>
          </div>
        </Modal>
      ) : null}

      {/* 新建 / 编辑通道。 */}
      {editor ? (
        <ChannelEditor
          key={editor.mode === "edit" ? `edit:${editor.channel.id}` : `new:${editor.platform ?? ""}`}
          target={editor}
          channels={locals}
          clientsOf={(id) => poweringMap.get(id) ?? []}
          isDefault={(id) => id === defaultId}
          isLent={(id) => sharedHostChannels.some((h) => h.channel_id === id)}
          onClose={closeEditor}
          onDone={(_status, notice) => {
            closeEditor();
            toast.ok(notice);
            // 通道变了是网关的事：别的页（接入、模型、概览）的 useRelay 一起重读，这一页也在其中。
            gatewayChanged();
            void loadMesh();
          }}
          onGo={onGo}
        />
      ) : null}
    </div>
  );
}

/**
 * 网格里一张卡都没有时说什么。按筛选说清楚「没有的是哪一种」，并且给出去建它的那一下：
 * 「本地」下空着也要有「新建通道」，不能只写一句「没有匹配的通道」就停在那儿。
 * 页面上墨色键只留工具栏那一枚，这里是普通键。
 */
function EmptyState({
  query,
  filter,
  onClearSearch,
  onCreate,
  onConnect,
}: {
  query: string;
  filter: Filter;
  onClearSearch: () => void;
  onCreate: () => void;
  onConnect: () => void;
}) {
  if (query) {
    return (
      <div className="chn-empty">
        <p className="chn-empty-title">没有匹配的通道</p>
        <p className="chn-empty-sub">
          名称、平台、模型里都没有「<span className="mono">{query}</span>」
        </p>
        <button type="button" className="ti-key is-sm" onClick={onClearSearch}>
          清除搜索
        </button>
      </div>
    );
  }
  if (filter === "remote") {
    return (
      <div className="chn-empty">
        <p className="chn-empty-title">还没有远端设备</p>
        <p className="chn-empty-sub">在另一台设备的通道卡片上点「出借」，把配对码填到这里的「接入 Mesh」。</p>
        <button type="button" className="ti-key is-sm" onClick={onConnect}>
          <Icon name="mesh" size={13} />
          接入 Mesh
        </button>
      </div>
    );
  }
  if (filter === "shared") {
    return (
      <div className="chn-empty">
        <p className="chn-empty-title">还没有出借中的通道</p>
        <p className="chn-empty-sub">在本地通道卡片上点「出借」，生成配对码给另一台设备。</p>
      </div>
    );
  }
  return (
    <div className="chn-empty">
      <p className="chn-empty-title">{filter === "local" ? "还没有本地通道" : "还没有通道"}</p>
      <p className="chn-empty-sub">选一个平台、挑几个号，它就是一条通道；客户端写上它的前缀就走它。</p>
      <button type="button" className="ti-key is-sm" onClick={onCreate}>
        <Icon name="plus" size={13} />
        新建通道
      </button>
    </div>
  );
}

/**
 * 出借一条通道（两段）：先定远端并发上限，再显式点一下生成配对码；码过期了就地重新生成。
 * 倒计时每秒走一次，放在这个弹窗自己身上，不让整页跟着每秒重画。
 */
function LendDialog({
  channel,
  host,
  users,
  onChanged,
  onClose,
}: {
  channel: LocalChannel;
  /** 这条通道现有的出借设置（以前借过就有，停借了 `enabled` 是 false）。 */
  host: HostChannel | null;
  /** 被授权用它的设备：停借前要说它们会被拒。 */
  users: AuthorizedPeerInfo[];
  onChanged: () => Promise<void>;
  onClose: () => void;
}) {
  // 选项按打开时的值定：已有的 3 路这类不在四档里的数也摆出来并选中，选别的档时它也不会从眼前消失。
  const [initial] = useState(() => host?.max_concurrency ?? 2);
  const choices = useMemo(() => concurrencyChoices(initial), [initial]);
  const [concurrency, setConcurrency] = useState(initial);
  const [maxUses, setMaxUses] = useState(1);
  const [ttlMinutes, setTtlMinutes] = useState(10);
  const [invite, setInvite] = useState<PairingCodeInfo | null>(null);
  const [busy, setBusy] = useState(false);
  const [copied, setCopied] = useState(false);
  const copiedTimer = useRef<number | undefined>(undefined);
  useEffect(() => () => window.clearTimeout(copiedTimer.current), []);
  const lent = Boolean(host?.enabled);

  const [now, setNow] = useState(() => Math.floor(Date.now() / 1000));
  const left = invite ? secondsLeft(invite.expires_at, now) : 0;
  const expired = Boolean(invite) && left === 0;
  useEffect(() => {
    if (!invite || expired) return;
    setNow(Math.floor(Date.now() / 1000));
    const t = window.setInterval(() => setNow(Math.floor(Date.now() / 1000)), 1000);
    return () => window.clearInterval(t);
  }, [invite, expired]);

  async function generate() {
    setBusy(true);
    try {
      const requestedSecs = ttlMinutes * 60;
      const code = await meshGeneratePairingCode({ maxUses, ttlSecs: requestedSecs });
      // 和新码一起对一下表：停在上一个码过期那一刻的 now 会让新码头一帧多出几十秒。
      setNow(Math.floor(Date.now() / 1000));
      if (code.ttl_secs && code.ttl_secs < requestedSecs) {
        setTtlMinutes(Math.max(1, Math.round(code.ttl_secs / 60)));
        if (code.max_uses != null && code.max_uses < maxUses) setMaxUses(code.max_uses);
        toast.info("当前协调服务器仅支持 10 分钟单次配对码，已自动按 10 分钟生成");
      }
      setInvite(code);
      setCopied(false);
    } catch (e) {
      toast.error("配对码没生成出来", { detail: e });
    } finally {
      setBusy(false);
    }
  }

  async function start() {
    const models = modelsOf(channel).map((m) => {
      const i = m.indexOf("/");
      return i >= 0 ? m.slice(i + 1) : m;
    });
    // Cursor 原生协议中继出借不依赖标准对话模型清单（空数组代表放行该通道全量官方原生模型）。
    if (models.length === 0 && channel.id !== "cursor") {
      toast.error(`没法出借「${channel.label}」`, { detail: "这条通道还没有可出借的模型" });
      return;
    }
    setBusy(true);
    try {
      await meshUpdateHostChannel({
        channel_id: channel.id,
        label: channel.label,
        tier: channel.id === "cursor" ? "tier3_residential" : "tier1_local",
        enabled: true,
        max_concurrency: concurrency,
        // 整条通道出借统一使用通配动态放行（由网关实时解析该通道最新可用模型，避免新刷出的模型被旧快照拦住）。
        allowed_models: channel.id === "cursor" ? [] : ["*"],
      });
      await meshSetSharing(true);
    } catch (e) {
      toast.error(`没能出借「${channel.label}」`, { detail: e });
      setBusy(false);
      return;
    }
    if (!lent) toast.ok(`已开始出借「${channel.label}」`);
    void onChanged();
    await generate();
  }

  async function stop() {
    if (users.length > 0) {
      const names = users.map((u) => u.device_name || "未命名设备").join("、");
      const ok = await confirm(`${names} 正在用它，停止后它们的下一个请求就会被拒绝。`, {
        title: `停止出借「${channel.label}」？`,
        okLabel: "停止出借",
        danger: true,
      });
      if (!ok) return;
    }
    setBusy(true);
    try {
      await meshUpdateHostChannel({
        channel_id: channel.id,
        label: channel.label,
        tier: "tier1_local",
        enabled: false,
        max_concurrency: concurrency,
        allowed_models: [],
      });
    } catch (e) {
      toast.error("停止出借失败", { detail: e });
      setBusy(false);
      return;
    }
    toast.ok(`已停止出借「${channel.label}」`);
    void onChanged();
    onClose();
  }

  async function copy() {
    if (!invite || expired) return;
    try {
      await navigator.clipboard.writeText(invite.code);
    } catch (e) {
      // 没写进去就别说「已复制」：码还在眼前，可以手抄。
      toast.error("没能复制配对码", { detail: e });
      return;
    }
    setCopied(true);
    window.clearTimeout(copiedTimer.current);
    copiedTimer.current = window.setTimeout(() => setCopied(false), 2000);
  }

  const stopKey = (
    <button type="button" className="ti-key is-quiet is-danger" disabled={busy} onClick={() => void stop()}>
      停止出借
    </button>
  );

  return (
    <Modal
      compact
      onClose={onClose}
      title={`出借 · ${channel.label}`}
      footer={
        !invite ? (
          <>
            {lent ? stopKey : null}
            <span className="grow" />
            <button type="button" className="ti-key" onClick={onClose}>
              取消
            </button>
            <button type="button" className="ti-key is-ink" disabled={busy} onClick={() => void start()}>
              {busy ? "正在生成…" : lent ? "生成配对码" : "开始出借并生成配对码"}
            </button>
          </>
        ) : (
          <>
            {stopKey}
            <span className="grow" />
            <button type="button" className="ti-key" onClick={onClose}>
              完成
            </button>
            {!expired ? (
              <button
                type="button"
                className="ti-key"
                disabled={busy}
                title="保留刚才的码继续有效，再生成一个新的配对码发给下一个人"
                onClick={() => void generate()}
              >
                <Icon name="plus" size={13} />
                再生成一个码
              </button>
            ) : null}
            {expired ? (
              <button type="button" className="ti-key is-ink" disabled={busy} onClick={() => void generate()}>
                <Icon name="refresh" size={13} className={busy ? "is-spinning" : undefined} />
                重新生成
              </button>
            ) : (
              <button type="button" className="ti-key is-ink" onClick={() => void copy()}>
                <Icon name={copied ? "check" : "copy"} size={13} />
                {copied ? "已复制" : "复制配对码"}
              </button>
            )}
          </>
        )
      }
    >
      {!invite ? (
        <div className="chn-dialog">
          <p className="chn-dialog-lead">把这条通道借给另一台设备用。账号凭证只留在本机，请求与回复端到端加密。</p>
          <div className="chn-field">
            <div className="chn-field-head">
              <span className="chn-field-k">远端并发上限</span>
              <span className="chn-field-hint">超出的远端请求会被拒绝，本机自用不受限</span>
            </div>
            <Segmented
              label="远端并发上限"
              value={String(concurrency)}
              items={choices.map((n) => ({ value: String(n), label: `${n} 路` }))}
              onChange={(v) => setConcurrency(Number(v))}
            />
          </div>
          <div className="chn-field">
            <div className="chn-field-head">
              <span className="chn-field-k">配对码有效时长</span>
              <span className="chn-field-hint">过期前必须完成配对</span>
            </div>
            <Segmented
              label="有效时长"
              value={String(ttlMinutes)}
              items={[
                { value: "10", label: "10 分钟" },
                { value: "60", label: "1 小时" },
                { value: "1440", label: "24 小时" },
                { value: "10080", label: "7 天" },
              ]}
              onChange={(v) => setTtlMinutes(Number(v))}
            />
          </div>
          <div className="chn-field">
            <div className="chn-field-head">
              <span className="chn-field-k">最大可用次数</span>
              <span className="chn-field-hint">允许多台朋友设备使用同一个配对码</span>
            </div>
            <Segmented
              label="最大可用次数"
              value={String(maxUses)}
              items={[
                { value: "1", label: "单次使用" },
                { value: "5", label: "5 次" },
                { value: "10", label: "10 次" },
                { value: "100", label: "100 次" },
              ]}
              onChange={(v) => setMaxUses(Number(v))}
            />
          </div>
        </div>
      ) : (
        <div className="chn-dialog">
          <button
            type="button"
            className={`chn-code${copied ? " is-copied" : ""}${expired ? " is-expired" : ""}`}
            disabled={expired}
            onClick={() => void copy()}
          >
            <span className="chn-code-num mono">{invite.code}</span>
            <span className="chn-code-hint">{expired ? "配对码已过期" : copied ? "已复制" : "点击复制"}</span>
          </button>
          <div className="chn-code-meta">
            {expired ? (
              <span>已过期</span>
            ) : (
              <span>
                剩余
                <b className="mono">{countdownText(left)}</b>
              </span>
            )}
            <span>
              并发上限
              <b className="mono">{concurrency} 路</b>
            </span>
            {invite.max_uses && invite.max_uses > 1 ? (
              <span>
                剩余次数
                <b className="mono">
                  {invite.uses_remaining ?? invite.max_uses} / {invite.max_uses}
                </b>
              </span>
            ) : null}
          </div>
          <p className="chn-dialog-lead">
            {expired
              ? "过期的码不能再用了。点「重新生成」换一个，出借设置不变。"
              : "在另一台设备的「通道 › 接入 Mesh」里输入。每个配对码单次有效；借给多个人点「再生成一个码」，已发出的未过期码仍然有效。"}
          </p>
        </div>
      )}
    </Modal>
  );
}

/** 动态勾选一台已授权设备能调用本机哪些正在出借的通道（新开通道无需让对方重绑）。 */
function PeerChannelsDialog({
  peer,
  sharedChannels,
  locals,
  onChanged,
  onClose,
}: {
  peer: AuthorizedPeerInfo;
  sharedChannels: HostChannel[];
  locals: LocalChannel[];
  onChanged: () => Promise<void>;
  onClose: () => void;
}) {
  const [selected, setSelected] = useState<string[]>(() => peer.channels.map((c) => c.toLowerCase()));
  const [busy, setBusy] = useState(false);

  function toggle(id: string) {
    const k = id.toLowerCase();
    setSelected((prev) => (prev.includes(k) ? prev.filter((x) => x !== k) : [...prev, k]));
  }

  async function save() {
    setBusy(true);
    try {
      await meshUpdateAuthorizedPeerChannels(peer.pubkey, selected);
      toast.ok(`已更新「${peer.device_name || "未命名设备"}」的通道权限`, {
        detail: "对方在远端卡片点一次「同步」即可看到新增通道与模型。",
      });
      await onChanged();
      onClose();
    } catch (e) {
      toast.error("保存通道权限失败", { detail: e });
    } finally {
      setBusy(false);
    }
  }

  return (
    <Modal
      compact
      onClose={onClose}
      title={`通道权限 · ${peer.device_name || "未命名设备"}`}
      footer={
        <>
          <button type="button" className="ti-key" onClick={onClose}>
            取消
          </button>
          <button type="button" className="ti-key is-ink" disabled={busy} onClick={() => void save()}>
            {busy ? "保存中…" : "保存"}
          </button>
        </>
      }
    >
      <div className="chn-dialog">
        <p className="chn-dialog-lead">勾选允许这台设备调用的本机出借通道，保存后立即生效，无需对方重新输入配对码。</p>
        <ul className="chn-picks" aria-label="可调用的出借通道">
          {sharedChannels.map((hc) => {
            const id = hc.channel_id.toLowerCase();
            const checked = selected.includes(id);
            const display = channelNames([hc.channel_id], locals)[0] ?? hc.label ?? hc.channel_id;
            return (
              <li key={hc.channel_id}>
                <label className="chn-pick">
                  <input type="checkbox" checked={checked} onChange={() => toggle(hc.channel_id)} />
                  <span className="chn-pick-name truncate">{display}</span>
                  <span className="chn-pick-also mono">
                    {hc.channel_id}/* · {hc.max_concurrency} 路
                  </span>
                </label>
              </li>
            );
          })}
        </ul>
      </div>
    </Modal>
  );
}

/** 卡片底栏左边：哪些客户端此刻把请求路由到这条通道。没有就一句淡淡的「未接入」。 */
function Clients({ list }: { list: string[] }) {
  if (!list.length) return <span className="chn-clients is-idle">未接入</span>;
  return (
    <span className="chn-clients truncate" title={list.join("、")}>
      <span className="chn-clients-k">接入</span>
      {list.join("、")}
    </span>
  );
}

/** 秒级时间戳 → “3 分钟前”。 */
function relTime(unixSecs: number): string {
  const d = Math.max(0, Math.floor(Date.now() / 1000) - unixSecs);
  if (d < 60) return "刚刚";
  if (d < 3600) return `${Math.floor(d / 60)} 分钟前`;
  if (d < 86400) return `${Math.floor(d / 3600)} 小时前`;
  return `${Math.floor(d / 86400)} 天前`;
}
