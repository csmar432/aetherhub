/**
 * 通道选择：网关的几条（Cursor / ChatGPT / Kiro / ZCode / Qoder / Claude / 供应商），一排卡里挑一张。
 *
 * 上一版只有一张「本地网关」卡，把四队号压成了一张，选完还得靠模型名前缀猜请求会走哪条。
 * 现在每条通道各一张卡：用户指定的默认通道接裸名，其余要写 `{通道}/模型`。
 *
 * 卡的形状：名字顶格；底部一个大号数字（能接的号数）配一枚状态胶囊。选中靠描边 + 淡底（`.pick-on`）。
 * 这张卡还没法用（网关没开、没有号）时，补齐那一步的键就压在卡的右下角。
 *
 * 地址、端口这类东西不在卡上：接入页的配置块里自然会写出来，用户不该在选通道的时候先看见 `:8787`。
 */
import { useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { CURSOR, defaultChannelId, laneCount, localChannels, modelsOf, type LocalChannel, type LocalChannelId } from "../gateway/channels";
import type { LocalModel } from "../ipc/models";
import type { GatewayStatus, MeshPeer } from "../ipc/types";
import { Icon, useEscapeLayer } from "../ui/primitives";
import { VendorLogo } from "./VendorLogo";

type ToneKey = "live" | "uneven" | "down" | "none" | "off";

/**
 * 这条通道为什么不能给客户端路由用；能用时为 `null`。
 *
 * 网关报了平台级停用原因就照原话说。Cursor 另算：它的标准对话中转（InferenceService/Stream）
 * 在平台层停着，网关没报原因（旧版网关、预览数据）时也不让新路由落到它身上——和网关
 * 「已有路由不静默改投别家」是一对：新的不往上放，旧的不偷偷挪走。
 */
export function routeBlockReason(c: LocalChannel): string | null {
  if (c.unavailableReason) return c.unavailableReason;
  if (c.id === CURSOR) return "Cursor 标准对话中转当前不可用；账号管理、切号和 Cursor IDE 接入不受影响。客户端路由请改到其他通道。";
  return null;
}

const BUILTIN_LOGOS: Record<string, { path: string; fill: string }> = {
  // Amazon Quick：AWS 橙几何闪电
  "amazon-quick": {
    path: "M13.6 2 4.8 13.4h6.1L9.6 22l9.6-11.6h-6.2L13.6 2Z",
    fill: "#FF9900",
  },
  // Trae IDE：几何 T 字标 + 右下像素点
  trae: {
    path: "M3.5 4h17v4.2h-6.2V20H9.7V8.2H3.5V4Zm12.2 11.4h4.8V20h-4.8v-4.6Z",
    fill: "#F43F5E",
  },
  // Loomy：几何 L 折角 + 菱形微光点
  loomy: {
    path: "M4.5 4h4.2v11.8h10.8V20h-15V4Zm10.5 0h4.5v4.5H15V4Z",
    fill: "#38BDF8",
  },
  // QuWork：几何 Q 环形切尾
  quwork: {
    path: "M11.6 3.5a8.1 8.1 0 1 0 4.9 14.5l2.5 2.5 2.1-2.1-2.5-2.5a8.1 8.1 0 0 0-7-12.4Zm0 3.5a4.6 4.6 0 1 1 0 9.2 4.6 4.6 0 0 1 0-9.2Z",
    fill: "#14B8A6",
  },
  // 商汤小浣熊：极简几何小浣熊双耳面罩
  raccoon: {
    path: "M4.5 4.8 9.2 8a8 8 0 0 1 5.6 0l4.7-3.2 1 6.7a8.5 8.5 0 0 1-17 0l1-6.7ZM9.2 12a1.6 1.6 0 1 0 0 3.2 1.6 1.6 0 0 0 0-3.2Zm5.6 0a1.6 1.6 0 1 0 0 3.2 1.6 1.6 0 0 0 0-3.2Z",
    fill: "#A855F7",
  },
  // 华为 CodeArts：双尖括号代码菱标
  codearts: {
    path: "M8.6 6.2 2.8 12l5.8 5.8 2.2-2.2L7.2 12l3.6-3.6-2.2-2.2Zm6.8 0-2.2 2.2L16.8 12l-3.6 3.6 2.2 2.2L21.2 12l-5.8-5.8Z",
    fill: "#EF4444",
  },
  // Kimi Code：几何 K 字 + 月相圆点
  kimicode: {
    path: "M4.5 4h3.6v6.8L14.6 4h4.5l-6.6 7.3L19.4 20h-4.6l-6.7-7.4V20H4.5V4Zm13.3 0a2.2 2.2 0 1 1 0 4.4 2.2 2.2 0 0 1 0-4.4Z",
    fill: "#6366F1",
  },
  // 美团 CatPaw：极简几何猫爪
  catpaw: {
    path: "M6.2 9.8a2.1 2.1 0 1 1 0-4.2 2.1 2.1 0 0 1 0 4.2ZM12 7.8a2.2 2.2 0 1 1 0-4.4 2.2 2.2 0 0 1 0 4.4Zm5.8 2a2.1 2.1 0 1 1 0-4.2 2.1 2.1 0 0 1 0 4.2ZM12 11c-3.4 0-6 2.2-6 5.1 0 2 1.5 3.4 3.5 3.4 1.1 0 1.8-.4 2.5-.4s1.4.4 2.5.4c2 0 3.5-1.4 3.5-3.4 0-2.9-2.6-5.1-6-5.1Z",
    fill: "#F59E0B",
  },
  // WorkBuddy：几何双峰 W 字标
  workbuddy: {
    path: "M2.5 5.5h3.8l2.5 8.5 2.4-6.8h1.6l2.4 6.8 2.5-8.5h3.8L17 18.5h-3.4L12 12.6l-1.6 5.9H7L2.5 5.5Z",
    fill: "#0EA5E9",
  },
  // 豆包：圆润微笑豆荚标
  doubao: {
    path: "M12 3a9 9 0 1 0 9 9 9 9 0 0 0-9-9Zm-3 7.5a1.5 1.5 0 1 1 1.5-1.5A1.5 1.5 0 0 1 9 10.5Zm6 0a1.5 1.5 0 1 1 1.5-1.5 1.5 1.5 0 0 1-1.5 1.5Zm-3 6.2a4.4 4.4 0 0 1-4-2.6l2-.9a2.2 2.2 0 0 0 4 0l2 .9a4.4 4.4 0 0 1-4 2.6Z",
    fill: "#3B82F6",
  },
  // 通义 Qwen Code：Q 环 + 菱形星芒
  "qwen-code": {
    path: "M10.8 4a6.8 6.8 0 1 0 4.1 12.2l2.9 2.9 2-2-2.9-2.9A6.8 6.8 0 0 0 10.8 4Zm0 3.2a3.6 3.6 0 1 1 0 7.2 3.6 3.6 0 0 1 0-7.2Zm8.4-4.2L22 5.8l-2.8 2.8-2.8-2.8L19.2 3Z",
    fill: "#615CED",
  },
  // 心流 iFlow：双层流体波纹
  iflow: {
    path: "M3 7.8C6 5 9 5 12 7.8s6 2.8 9 0v3.2c-3 2.8-6 2.8-9 0s-6-2.8-9 0V7.8Zm0 6c3-2.8 6-2.8 9 0s6 2.8 9 0V17c-3 2.8-6 2.8-9 0s-6-2.8-9 0v-3.2Z",
    fill: "#06B6D4",
  },
  // 百炼 Coding Plan：几何六边星芒编码标
  "bailian-coding": {
    path: "M12 2.2 20.5 7v10L12 21.8 3.5 17V7L12 2.2Zm-2.4 6.5L6.2 12l3.4 3.3 1.4-1.4L9 12l2-1.9-1.4-1.4Zm4.8 0-1.4 1.4L15 12l-2 1.9 1.4 1.4 3.4-3.3-3.4-3.3Z",
    fill: "#FF6A00",
  },
  // OpenCode Zen：禅意圆环 + 斜向核心
  "opencode-zen": {
    path: "M12 3a9 9 0 1 0 9 9 9 9 0 0 0-9-9Zm0 3.2A5.8 5.8 0 1 1 6.2 12 5.8 5.8 0 0 1 12 6.2Zm-2.4 9 6-6-1.2-1.2-6 6Z",
    fill: "#14B8A6",
  },
};

/**
 * 通道卡上的标。供应商画 key 图标，Mesh 画网络节点。按**平台**画：用户建的通道 id 随用户起
 * （`claude-work`），平台才说明它是谁家的。
 */
export function ChannelLogo({ id, size = 13 }: { id: string; size?: number }) {
  const builtin = BUILTIN_LOGOS[id];
  if (builtin) {
    return (
      <svg viewBox="0 0 24 24" width={size} height={size} fill="currentColor" aria-hidden style={{ flex: "none", fill: builtin.fill }}>
        <path d={builtin.path} />
      </svg>
    );
  }
  if (id === "provider" || id === "copilot") {
    return <Icon name="key" size={size} />;
  }
  if (id === "mesh") return <Icon name="mesh" size={size} />;
  const vendor: Record<string, Parameters<typeof VendorLogo>[0]["vendor"]> = {
    cursor: "cursor",
    grokbot: "cursor",
    chatgpt: "openai",
    grok: "xai",
    xai: "xai",
    cerebras: "cerebras",
    mistral: "mistral",
    infini: "infini",
    stepfun: "stepfun",
    lmstudio: "lmstudio",
    kiro: "kiro",
    zcode: "zhipu",
    qoder: "qoder",
    claude: "anthropic",
    antigravity: "google",
    "qwen-code": "qwen-code",
    iflow: "iflow",
    "bailian-coding": "bailian-coding",
    "opencode-zen": "opencode-zen",
    together: "together",
    fireworks: "fireworks",
    perplexity: "perplexity",
    hunyuan: "hunyuan",
  };
  const v = vendor[id];
  if (v) return <VendorLogo vendor={v} size={size} />;
  return <Icon name="mesh" size={size} />;
}

export function ChannelCard({
  logo,
  name,
  pill,
  statusText,
  tone,
  aside,
  cta,
  on,
  disabled,
  onPick,
}: {
  logo?: ReactNode;
  name: string;
  pill?: string;
  statusText: string;
  tone: ToneKey;
  /** 底部右侧的一小段：模型数。 */
  aside?: string;
  cta?: ReactNode;
  on: boolean;
  disabled?: boolean;
  onPick: () => void;
}) {
  const card = (
    <button type="button" className={`pick${on ? " pick-on" : ""}`} onClick={onPick} disabled={disabled} aria-pressed={on}>
      <span className="pick-head">
        <span className="pick-title">
          {logo ? <span className="pick-logo">{logo}</span> : null}
          <span className="truncate" title={name}>
            {name}
          </span>
        </span>
        {pill ? <span className="pill pick-badge">{pill}</span> : null}
      </span>
      <span className="pick-foot">
        <span className="pick-status-wrap">
          <span className={`pick-dot is-${tone}`} />
          <span className="pick-status-text">{statusText}</span>
        </span>
        {aside && !cta ? (
          <span className="pick-aside num truncate" title={aside}>
            {aside}
          </span>
        ) : null}
      </span>
    </button>
  );

  if (!cta) return card;
  return (
    <div className="pick-slot">
      {card}
      <span className="pick-cta">{cta}</span>
    </div>
  );
}

/** 一条通道卡上的文字与状态：几个号能接、状态、模型数。 */
function localCard(ch: LocalChannel, gateway: GatewayStatus | null, peer?: MeshPeer): { statusText: string; tone: ToneKey; aside?: string } {
  if (ch.vendor === "aetherhub-mesh") {
    const models = modelsOf(ch).length;
    const aside = peer?.latency_ms ? `${peer.latency_ms}ms` : models ? `${models} 模型` : undefined;
    return {
      statusText: `${models} 模型`,
      tone: "live",
      aside,
    };
  }
  const running = Boolean(gateway?.running);
  const { usable, total } = laneCount(ch.lane);
  const models = modelsOf(ch).length;
  const aside = models ? `${models} 模型` : undefined;
  if (ch.unavailableReason) {
    return { statusText: "对话停用", tone: "down", aside };
  }
  if (!gateway || !running) {
    return { statusText: total > 0 ? `${total} 账号` : "未开启", tone: "off", aside };
  }
  if (total === 0) {
    return { statusText: ch.platform === "mesh" ? "未连接" : "未挑号", tone: ch.isDefault ? "uneven" : "none", aside };
  }
  if (usable === 0) {
    return { statusText: `${total} 个不可用`, tone: "down", aside };
  }
  return {
    statusText: usable === total ? `${usable} 可用` : `${usable}/${total} 可用`,
    tone: "live",
    aside,
  };
}

/**
 * 精致的下拉通道选择器 (ChannelSelect)。
 * 可在接入页、模型广场工具栏中紧凑渲染，支持分组（本地通道 / Mesh 远端节点）。
 *
 * `filterUnavailable`：只列能给客户端路由用的通道（见 [`routeBlockReason`]）。**选中的那条例外**：
 * 路由已经落在一条不可用的通道上时，它照样显示为选中、标上「不可用」——拿列表第一条顶替的话，
 * 下拉写着 A、路由实际走 B，用户没法知道要改。
 */
export function ChannelSelect({
  channel,
  onChange,
  gateway,
  local,
  peers,
  disabled,
  style,
  className,
  filterUnavailable,
}: {
  channel: string | null;
  onChange: (channel: string) => void;
  gateway: GatewayStatus | null;
  local?: LocalModel[] | null;
  peers?: MeshPeer[];
  disabled?: boolean;
  style?: React.CSSProperties;
  className?: string;
  filterUnavailable?: boolean;
}) {
  const [open, setOpen] = useState(false);
  const box = useRef<HTMLDivElement>(null);

  // Esc 进 Esc 栈：只关这一层，外面的抽屉 / 弹窗留在原地。
  useEscapeLayer(open, () => setOpen(false));

  useEffect(() => {
    if (!open) return;
    const onDown = (e: MouseEvent) => {
      if (!box.current?.contains(e.target as Node)) setOpen(false);
    };
    // 捕获阶段：Tauri 的拖拽区会在冒泡前吞掉 mousedown。
    document.addEventListener("mousedown", onDown, true);
    return () => document.removeEventListener("mousedown", onDown, true);
  }, [open]);

  const all = useMemo(() => localChannels(gateway, local, peers), [gateway, local, peers]);
  const blockOf = (c: LocalChannel) => (filterUnavailable ? routeBlockReason(c) : null);
  const selectedId = (channel ?? defaultChannelId(gateway, filterUnavailable ? all.filter((c) => !routeBlockReason(c)) : all)).toLowerCase();
  const current = all.find((c) => c.id.toLowerCase() === selectedId) ?? null;
  const currentBlocked = current ? blockOf(current) : null;
  // 按原顺序列：能用的 + 选中的那条（哪怕它不可用）。
  const locals = filterUnavailable ? all.filter((c) => c === current || !routeBlockReason(c)) : all;
  const activePeer = (peers ?? []).find(
    (p) => p.device_name.toLowerCase() === selectedId || p.node_id === channel,
  );
  const currentCard = current ? localCard(current, gateway, activePeer) : null;

  const localList = locals.filter((c) => c.vendor !== "aetherhub-mesh");
  const meshList = locals.filter((c) => c.vendor === "aetherhub-mesh");

  /** 不可用的那条：压暗、右边写「不可用」，原因放在悬停提示里（下面的状态条会完整说）。 */
  const optMeta = (ch: LocalChannel, c: { tone: ToneKey; statusText: string }, isSelected: boolean) => {
    const blocked = blockOf(ch);
    return (
      <div className="cselect-opt-meta">
        <span className={`pick-dot is-${blocked ? "down" : c.tone}`} />
        <span>{blocked ? "不可用" : c.statusText}</span>
        {isSelected ? <Icon name="check" size={13} style={{ color: "var(--accent)" }} /> : null}
      </div>
    );
  };

  return (
    <div ref={box} className={`cselect${open ? " is-open" : ""}${className ? ` ${className}` : ""}`} style={style}>
      <button
        type="button"
        className={`cselect-btn${currentBlocked || (!current && channel) ? " is-blocked" : ""}`}
        disabled={disabled || !locals.length}
        aria-haspopup="listbox"
        aria-expanded={open}
        title={currentBlocked ?? (!current && channel ? `通道「${channel}」已不存在` : undefined)}
        onClick={() => setOpen((v) => !v)}
      >
        <div className="cselect-left">
          {current ? (
            <span className="cselect-logo">
              <ChannelLogo id={current.platform} size={15} />
            </span>
          ) : null}
          <span className="cselect-title">{current?.label ?? channel ?? "选择通道"}</span>
          {current?.isDefault ? <span className="pill tiny">默认</span> : null}
          {activePeer ? (
            <span className="pill tiny">
              Mesh{activePeer.latency_ms ? ` · ${activePeer.latency_ms}ms` : ""}
            </span>
          ) : null}
        </div>
        <div className="cselect-right">
          {currentBlocked || (!current && channel) ? (
            <span className="row" style={{ gap: 6, alignItems: "center" }}>
              <span className="pick-dot is-down" />
              <span className="pick-status-text tiny">{current ? "不可用" : "已不存在"}</span>
            </span>
          ) : currentCard ? (
            <span className="row" style={{ gap: 6, alignItems: "center" }}>
              <span className={`pick-dot is-${currentCard.tone}`} />
              <span className="pick-status-text tiny">{currentCard.statusText}</span>
            </span>
          ) : null}
          <Icon name="chevron" size={12} className="cselect-chev" />
        </div>
      </button>

      {open ? (
        <div className="cselect-pop" role="listbox">
          {localList.length ? (
            <>
              {meshList.length > 0 ? <div className="cselect-section">本地网关通道</div> : null}
              {localList.map((ch) => {
                const c = localCard(ch, gateway);
                const isSelected = ch.id.toLowerCase() === selectedId;
                const blocked = blockOf(ch);
                return (
                  <button
                    key={ch.id}
                    type="button"
                    role="option"
                    aria-selected={isSelected}
                    className={`cselect-opt${isSelected ? " is-on" : ""}${blocked ? " is-off" : ""}`}
                    title={blocked ?? undefined}
                    onClick={() => {
                      onChange(ch.id);
                      setOpen(false);
                    }}
                  >
                    <div className="cselect-opt-left">
                      <span className="cselect-logo">
                        <ChannelLogo id={ch.platform} size={14} />
                      </span>
                      <span className="truncate">{ch.label}</span>
                      {ch.isDefault ? <span className="pill tiny">默认</span> : null}
                    </div>
                    {optMeta(ch, c, isSelected)}
                  </button>
                );
              })}
            </>
          ) : null}

          {meshList.length > 0 ? (
            <>
              <div className="cselect-section" style={{ marginTop: 4 }}>Mesh 远端节点</div>
              {meshList.map((ch) => {
                const peer = (peers ?? []).find((p) => p.device_name.toLowerCase() === ch.id.toLowerCase());
                const c = localCard(ch, gateway, peer);
                const isSelected = ch.id.toLowerCase() === selectedId || Boolean(peer && channel === peer.node_id);
                return (
                  <button
                    key={ch.id}
                    type="button"
                    role="option"
                    aria-selected={isSelected}
                    className={`cselect-opt${isSelected ? " is-on" : ""}`}
                    onClick={() => {
                      onChange(ch.id);
                      setOpen(false);
                    }}
                  >
                    <div className="cselect-opt-left">
                      <span className="cselect-logo">
                        <ChannelLogo id={ch.platform} size={14} />
                      </span>
                      <span className="truncate">{ch.label}</span>
                      <span className="pill tiny">
                        {peer?.latency_ms ? `${peer.latency_ms}ms` : "Mesh 远端"}
                      </span>
                    </div>
                    {optMeta(ch, c, isSelected)}
                  </button>
                );
              })}
            </>
          ) : null}
        </div>
      ) : null}
    </div>
  );
}

/**
 * 一排通道卡 + 「通道」小标题。模型广场和接入页共用。
 *
 * `channel` 是平台 id（`cursor` / `chatgpt` …）；`null` 按用户指定的默认通道算。
 */
export function ChannelPicker({
  channel,
  onChange,
  gateway,
  local,
  peers,
  bare,
  plain,
  onStartGateway,
  onManageLocal,
}: {
  channel: string | null;
  onChange: (channel: string | null) => void;
  gateway: GatewayStatus | null;
  /** 模型目录；给了才能在卡上写模型数。 */
  local?: LocalModel[] | null;
  /** 已连接的 Mesh 远端节点列表，动态增减展示独立通道卡。 */
  peers?: MeshPeer[];
  /** 不带「通道」面板外壳，只出一排卡：外面已经有一层分步标题时用。 */
  bare?: boolean;
  /** 连「通道 · 本机网关」那行小标题也不要：外面那一行已经写着「通道」。 */
  plain?: boolean;
  /** 给了就在卡上出「补齐这一步」的键；不给就不出（只读的地方不该催人做事）。 */
  onStartGateway?: () => void;
  /** 某条通道没有号：Cursor 去网关页加，其余去账号页对应页签。 */
  onManageLocal?: (id: LocalChannelId) => void;
}) {
  const running = Boolean(gateway?.running);
  const locals = localChannels(gateway, local, peers);

  const cards = (
    <div className="chan-grid">
      {locals.map((ch) => {
        const peer = (peers ?? []).find((p) => p.device_name.toLowerCase() === ch.id.toLowerCase());
        const c = localCard(ch, gateway, peer);
        const { total } = laneCount(ch.lane);
        const isPeer = Boolean(peer);
        const cta =
          onStartGateway && gateway && !running && !isPeer ? (
            <button type="button" className="btn btn-sm btn-quiet" onClick={(e) => { e.stopPropagation(); onStartGateway(); }}>
              开启网关
            </button>
          ) : onManageLocal && gateway && !ch.unavailableReason && total === 0 && !isPeer ? (
            <button type="button" className="btn btn-sm btn-quiet" onClick={(e) => { e.stopPropagation(); onManageLocal(ch.id); }}>
              {ch.platform === "provider" ? "添加" : ch.platform === "mesh" ? "连接节点" : "添加号"}
            </button>
          ) : null;
        const isSelected = Boolean(
          (channel ?? defaultChannelId(gateway)).toLowerCase() === ch.id.toLowerCase() ||
          (peer && channel === peer.node_id),
        );
        return (
          <ChannelCard
            key={ch.id}
            logo={<ChannelLogo id={ch.platform} />}
            name={ch.label}
            pill={ch.isDefault ? "默认" : isPeer ? "Mesh 远端" : undefined}
            statusText={c.statusText}
            tone={c.tone}
            aside={c.aside}
            cta={cta}
            on={isSelected}
            onPick={() => onChange(ch.id)}
          />
        );
      })}
    </div>
  );

  if (plain) return cards;
  const note = !gateway ? "未连接" : !running ? "未开启" : "运行中";
  const body = (
    <div className="chan-groups">
      <div className="chan-group">
        <div className="row-between chan-group-cap" style={{ alignItems: "baseline" }}>
          <span className="row" style={{ gap: 8, alignItems: "baseline" }}>
            <strong>通道选择</strong>
            <span className="muted tiny">本机网关 · {note}</span>
          </span>
        </div>
        {cards}
      </div>
    </div>
  );

  if (bare) return body;
  return (
    <section className="chan">
      {body}
    </section>
  );
}
