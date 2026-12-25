/**
 * 模型：网关此刻能接的所有模型，同一系列的档位并成一张卡。
 *
 * 两行筛选：第一行是来源（全部 / 某条通道 / 某台 Mesh 设备），第二行是类型、厂商和搜索。
 * 两行的计数是同一个单位——合并档位之后的卡片数，点进去看到几张就写几张。
 * 默认只摆已就绪通道的模型；卡片上的「试一下」对话模型开抽屉，出图 / 视频直接去体验页。
 */
import { Fragment, useCallback, useEffect, useMemo, useState } from "react";
import { channelOfModel, localChannels, peerPrefix, type LocalChannel } from "../gateway/channels";
import { gateway, meshGetStatus } from "../ipc/api";
import type { LocalModel, Modality } from "../ipc/models";
import type { MeshPeer, MeshStatus } from "../ipc/types";
import { routeBlockReason } from "../relay/ChannelPicker";
import { setGatewayRunning } from "../relay/gatewayBus";
import { ModelCard } from "../relay/ModelCard";
import { useRelay } from "../relay/useRelay";
import { go, type Route } from "../shell/nav";
import {
  ALL_SOURCES,
  filterCards,
  groupLocal,
  modalityRail,
  sourceModels,
  sourceRail,
  vendorLabel,
  vendorRail,
  type CardFilter,
  type SourceInput,
} from "../ui/models";
import { Icon } from "../ui/primitives";
import { Segmented, type ChoiceItem } from "../ui/Segmented";
import { Select, type SelectOption } from "../ui/Select";
import { toast } from "../ui/toast";
import { TryDrawer, type TryLane } from "./models/TryDrawer";
import "./models/models.css";

const MODALITY_LABEL: Record<Modality, string> = { chat: "对话", image: "图片", video: "视频" };
const MODALITIES: Modality[] = ["chat", "image", "video"];
const NO_FILTER: CardFilter = { query: "", vendor: "all", modality: "all" };

/**
 * 模型广场只展示当前真正可联通的通道与 Mesh 节点；
 * 不可用、停用或无可用账号的通道一律不摆，避免点进去调不通。
 */
function listed(c: LocalChannel): boolean {
  if (c.kind === "mesh") return c.ready;
  if (c.id === "cursor" && c.mediaReady) return true;
  if (routeBlockReason(c)) return false;
  return c.ready || c.mediaReady;
}

let cachedModelsMesh: MeshStatus | null = null;

export function ModelsPage({ route, onGo }: { route: Route; onGo: (r: Route) => void }) {
  const relay = useRelay({ catalogs: true });
  const { reload } = relay;
  const [meshStatus, setMeshStatus] = useState<MeshStatus | null>(() => cachedModelsMesh);
  /** 选中的来源：通道 id、Mesh 设备名或节点 id；"all" = 全部。 */
  const [sourceFilter, setSourceFilter] = useState<string>(route.channel ?? ALL_SOURCES);
  const [filter, setFilter] = useState<CardFilter>(NO_FILTER);
  /** 打开「试一下」时预选的模型；null = 抽屉关着 */
  const [trying, setTrying] = useState<string | null>(null);
  const [refreshing, setRefreshing] = useState(false);

  useEffect(() => {
    if (route.channel) setSourceFilter(route.channel);
  }, [route.channel]);

  const loadMesh = useCallback(
    () =>
      meshGetStatus().then((m) => {
        cachedModelsMesh = m;
        setMeshStatus(m);
      }),
    [],
  );

  useEffect(() => {
    void loadMesh().catch(() => {});
    const timer = setInterval(() => {
      void loadMesh().catch(() => {});
    }, 5000);
    return () => clearInterval(timer);
  }, [loadMesh]);

  const peers: MeshPeer[] = useMemo(() => meshStatus?.peers ?? [], [meshStatus?.peers]);

  const channels = useMemo(
    () => localChannels(relay.gateway, relay.local, peers),
    [relay.gateway, relay.local, peers],
  );

  const cursorChatBlocked = useMemo(() => {
    const cursorCh = channels.find((c) => c.id.toLowerCase() === "cursor");
    return Boolean(cursorCh && routeBlockReason(cursorCh));
  }, [channels]);

  // 「不可用」和接入页给路由挑通道是同一个判断（routeBlockReason）：网关报了停用原因的，
  // 以及标准对话中转停着的 Cursor。这里数进「全部」的模型，客户端照着去调就该调得通。
  const sources = useMemo<SourceInput[]>(
    () =>
      channels.filter(listed).map((c) => ({
        id: c.id.toLowerCase(),
        label: c.label,
        mesh: c.kind === "mesh",
        unavailable: c.id === "cursor" && c.mediaReady && routeBlockReason(c) ? null : routeBlockReason(c),
      })),
    [channels],
  );

  // 目录按来源分好（键是小写的来源 id）。
  const bySource = useMemo(() => {
    const map = new Map<string, LocalModel[]>();
    for (const m of relay.local ?? []) {
      if (peers.length === 0 && (m.vendor === "aetherhub-mesh" || m.id.toLowerCase() === "auto/smart")) {
        continue;
      }
      const key = channelOfModel(channels, m.id).toLowerCase();
      if (key === "cursor" && cursorChatBlocked && (m.modality ?? "chat") === "chat") {
        continue;
      }
      const list = map.get(key);
      if (list) list.push(m);
      else map.set(key, [m]);
    }
    // Mesh 设备：目录里还没有它的条目（老网关不把远端模型并进目录），按它报上来的 remote_models 补出来。
    // 系列名带上设备前缀：两台设备借出同一个模型，是两张卡，不是一张卡的两个档位。
    for (const p of peers) {
      const key = p.device_name.toLowerCase();
      const pidSlug = peerPrefix(p.device_name);
      const slugLower = pidSlug.toLowerCase();
      if (map.get(key)?.length) continue;
      const seen = new Set<string>();
      const entries: LocalModel[] = [];
      for (const raw of p.remote_models) {
        const lower = raw.toLowerCase();
        const modelId =
          lower.startsWith(`${key}/`) || lower.startsWith(`${slugLower}/`)
            ? raw
            : `${pidSlug}/${raw}`;
        const normId = modelId.toLowerCase();
        if (seen.has(normId)) continue;
        seen.add(normId);
        const bare = lower.startsWith(`${key}/`)
          ? raw.slice(key.length + 1)
          : lower.startsWith(`${slugLower}/`)
            ? raw.slice(pidSlug.length + 1)
            : raw;
        entries.push({
          id: modelId,
          vendor: "aetherhub-mesh",
          vendorLabel: p.device_name,
          modality: "chat" as const,
          series: modelId,
          variant: "standard",
          aliases: [`mesh/${pidSlug}/${bare}`],
          note: null,
        });
      }
      map.set(key, entries);
    }
    return map;
  }, [relay.local, channels, peers, cursorChatBlocked]);

  const rail = useMemo(() => sourceRail(sources, bySource), [sources, bySource]);

  /** 地址里的 `?channel=` 可能是设备的节点 id，也可能大小写不一：归一成来源 id。 */
  const selected = useMemo(() => {
    const raw = sourceFilter.trim();
    if (!raw || raw.toLowerCase() === ALL_SOURCES) return ALL_SOURCES;
    const peer = peers.find((p) => p.node_id === raw);
    return (peer ? peer.device_name : raw).toLowerCase();
  }, [sourceFilter, peers]);

  const models = useMemo(() => sourceModels(sources, bySource, selected), [sources, bySource, selected]);
  const groups = useMemo(() => groupLocal(models), [models]);
  const shown = useMemo(() => filterCards(groups, filter), [groups, filter]);
  const vendors = useMemo(() => vendorRail(groups, filter), [groups, filter]);
  const modalities = useMemo(() => modalityRail(groups, filter), [groups, filter]);

  // 选中的类型 / 厂商在这个来源里一张都没有时也留着它（写 0）：不然没有一格是选中的，看着像坏了。
  const typeItems = useMemo<ChoiceItem<Modality | "all">[]>(() => {
    const list = [...modalities];
    if (filter.modality !== "all" && !list.some((k) => k.id === filter.modality)) list.push({ id: filter.modality, n: 0 });
    list.sort((a, b) => MODALITIES.indexOf(a.id) - MODALITIES.indexOf(b.id));
    return [
      { value: "all", label: "全部", count: modalities.reduce((n, k) => n + k.n, 0) },
      ...list.map((k) => ({ value: k.id, label: MODALITY_LABEL[k.id], count: k.n })),
    ];
  }, [modalities, filter.modality]);

  const vendorOptions = useMemo<SelectOption[]>(() => {
    const list: SelectOption[] = vendors.map((v) => ({ value: v.vendor, label: v.label, meta: v.n }));
    if (filter.vendor !== "all" && !vendors.some((v) => v.vendor === filter.vendor)) {
      list.push({ value: filter.vendor, label: vendorLabel(filter.vendor), meta: 0 });
    }
    return [{ value: "all", label: "全部厂商", meta: vendors.reduce((n, v) => n + v.n, 0) }, ...list];
  }, [vendors, filter.vendor]);

  const chatIds = useMemo(() => models.filter((m) => (m.modality ?? "chat") === "chat").map((m) => m.id), [models]);

  const startGateway = useCallback(async () => {
    await setGatewayRunning(true);
    // 广播会让每个 useRelay 各自重读；这里再等本页这一次读完，横幅和发送键同一帧翻过来，不闪回「未开启」。
    await reload();
  }, [reload]);

  /** 前缀（小写）→ 来源的显示名：「试一下」的下拉按来源分组时，组名照原样写设备名、通道名。 */
  const sourceLabels = useMemo(() => {
    const m = new Map<string, string>();
    for (const c of channels) m.set(c.id.toLowerCase(), c.label);
    for (const p of peers) {
      m.set(p.device_name.toLowerCase(), p.device_name);
      m.set(peerPrefix(p.device_name).toLowerCase(), p.device_name);
    }
    return m;
  }, [channels, peers]);
  const groupLabel = useCallback((prefix: string) => sourceLabels.get(prefix.toLowerCase()), [sourceLabels]);
  const lane: TryLane = { ready: Boolean(relay.gateway?.running), start: startGateway, modelIds: chatIds, groupLabel };

  const loading = relay.local == null;
  const filtering = filter.query !== "" || filter.vendor !== "all" || filter.modality !== "all";
  /** 选中的来源没有页签（一张卡都没有，或没就绪）：地址直达时会遇到。 */
  const missingSource = selected !== ALL_SOURCES && !rail.tabs.some((t) => t.id === selected);
  const missingLabel = channels.find((c) => c.id.toLowerCase() === selected)?.label ?? sourceFilter;
  const excluded = rail.tabs.filter((t) => t.unavailable);
  const showTypes = typeItems.length > 2 || filter.modality !== "all";

  async function refresh() {
    setRefreshing(true);
    try {
      const out = await gateway.refreshAllCatalogs().catch(() => null);
      await Promise.all([reload(), loadMesh().catch(() => {})]);
      if (out && out.refreshedPools > 0) {
        toast.ok(`已同步 ${out.refreshedPools} 个活跃渠道的最新模型目录`);
      }
    } finally {
      setRefreshing(false);
    }
  }

  return (
    <div className="mdl">
      {trying ? (
        <TryDrawer
          lane={lane}
          initialModel={trying}
          onClose={() => setTrying(null)}
          onGo={(r) => {
            setTrying(null);
            onGo(r);
          }}
        />
      ) : null}

      {/* 第一行：来源。Mesh 设备前面一枚网状标，和本机通道分得开；不可用的通道排在分隔线后面。 */}
      <div className="mdl-bar">
        <div className="ti-tabs scroll-x mdl-sources" role="tablist" aria-label="来源">
          <button
            type="button"
            role="tab"
            aria-selected={selected === ALL_SOURCES}
            className={`ti-tab${selected === ALL_SOURCES ? " is-active" : ""}`}
            title={excluded.length ? `不含 ${excluded.map((t) => t.label).join("、")}：当前不可用` : undefined}
            onClick={() => setSourceFilter(ALL_SOURCES)}
          >
            全部
            <span className="ti-tab-n">{loading ? "—" : rail.all}</span>
          </button>
          {rail.tabs.map((t, i) => {
            const on = selected === t.id;
            return (
              <Fragment key={t.id}>
                {t.unavailable && !rail.tabs[i - 1]?.unavailable ? <span className="ti-tabs-sep" aria-hidden /> : null}
                <button
                  type="button"
                  role="tab"
                  aria-selected={on}
                  className={`ti-tab${on ? " is-active" : ""}${t.unavailable ? " is-down" : ""}`}
                  title={t.unavailable ? `不计入「全部」：${t.unavailable}` : t.label}
                  onClick={() => setSourceFilter(t.id)}
                >
                  {t.mesh ? <Icon name="mesh" size={13} /> : null}
                  <span className="mdl-source-name truncate">{t.label}</span>
                  <span className="ti-tab-n">{t.n}</span>
                </button>
              </Fragment>
            );
          })}
        </div>
        <button
          type="button"
          className="ti-key is-icon tip-end"
          disabled={relay.loading || refreshing}
          onClick={() => void refresh()}
          aria-label="刷新"
          data-tip="刷新"
        >
          <Icon name="refresh" size={14} className={relay.loading || refreshing ? "is-spinning" : undefined} />
        </button>
      </div>

      {/* 第二行：类型、厂商、搜索。只有一种类型时不摆类型、只有一个厂商时不摆厂商——单选项的筛选是噪音。 */}
      <div className="mdl-bar">
        {showTypes ? (
          <Segmented
            value={filter.modality}
            items={typeItems}
            onChange={(modality) => setFilter({ ...filter, modality })}
            label="类型"
          />
        ) : null}
        <span className="grow" />
        {vendors.length > 1 || filter.vendor !== "all" ? (
          <Select
            value={filter.vendor}
            options={vendorOptions}
            onChange={(vendor) => setFilter({ ...filter, vendor })}
            label="厂商"
            align="end"
            popWidth={180}
          />
        ) : null}
        <label className="ti-search mdl-search">
          <Icon name="search" size={13} />
          <input
            value={filter.query}
            placeholder="搜索模型"
            spellCheck={false}
            aria-label="搜索模型"
            onChange={(e) => setFilter({ ...filter, query: e.target.value })}
            onKeyDown={(e) => {
              if (e.key === "Escape" && filter.query) {
                e.preventDefault();
                setFilter({ ...filter, query: "" });
              }
            }}
          />
          {filter.query ? (
            <button type="button" className="ti-search-x" aria-label="清空" onClick={() => setFilter({ ...filter, query: "" })}>
              <Icon name="close" size={10} />
            </button>
          ) : null}
        </label>
      </div>

      {loading ? (
        <div className="mdl-grid">
          {[0, 1, 2, 3, 4, 5].map((i) => (
            <div key={i} className="skeleton mdl-skel" />
          ))}
        </div>
      ) : shown.length === 0 ? (
        !filtering && selected === ALL_SOURCES ? (
          <div className="mdl-empty">
            <p>还没有能接的模型</p>
            <p className="mdl-empty-hint">建一条通道、把号挑进去，它能接的模型就会出现在这里。</p>
            <button type="button" className="ti-key is-sm" onClick={() => onGo(go("channels"))}>
              去通道
            </button>
          </div>
        ) : (
          <div className="mdl-empty">
            <p>没有匹配的模型</p>
            {missingSource ? <p className="mdl-empty-hint">{missingLabel} 此刻没有能接的模型</p> : null}
            <button
              type="button"
              className="ti-key is-sm"
              onClick={() => {
                setFilter(NO_FILTER);
                if (missingSource) setSourceFilter(ALL_SOURCES);
              }}
            >
              清除筛选
            </button>
          </div>
        )
      ) : (
        <div className="mdl-grid">
          {shown.map((g) => (
            <ModelCard
              key={g.key}
              g={g}
              onTry={(id) =>
                g.modality === "image" || g.modality === "video"
                  ? onGo(go("playground", { view: g.modality, model: id }))
                  : setTrying(id)
              }
            />
          ))}
        </div>
      )}
    </div>
  );
}
