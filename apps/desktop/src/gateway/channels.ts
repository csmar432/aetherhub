/**
 * 网关通道的纯函数：从 `GatewayStatus` 里把所有通道摆成**同一种东西**，再算一句结论。
 *
 * 通道是用户建的：选一个平台、起一个前缀、挑几个号。同一个平台可以建好几条（`claude`、
 * `claude-work`），所以通道 id 随用户起，号和后端从哪来看 `platform`。Rust 侧把 Cursor 放在
 * `status.lane`、用户建的放在 `status.channels`——那是选路实现上的主次；对用户来说它们是
 * 并列的通道。这里把两处（再加上 Mesh 远端节点）并成一份 `LocalChannel[]`，Cursor 永远排第一。
 */
import type { LocalModel } from "../ipc/models";
import type { ChannelMember, ChannelSnapshot, GatewayCandidate, GatewayChannelId, GatewayLane, GatewayStatus } from "../ipc/types";
import type { AccountPlatform } from "../shell/nav";

const EMPTY_LANE: GatewayLane = { current: null, candidates: [], missing: [], available: [] };

/** 本地通道的 id：用户建的通道 id、`cursor`，或 Mesh 远端节点的设备名。 */
export type LocalChannelId = string;

export const CURSOR: LocalChannelId = "cursor";

/** 号和后端来自哪里：账号页的平台，或 Mesh 远端节点。 */
export type ChannelPlatformId = AccountPlatform | "mesh" | (string & {});

export interface LocalChannel {
  id: LocalChannelId;
  label: string;
  /** `/v1/models` 的 owned_by：cursor / openai / xai / aws / zhipu / aetherhub-mesh。 */
  vendor: string;
  /** 号和后端来自哪个平台。图标、账号页签都按它，不按 id。 */
  platform: ChannelPlatformId;
  /** 用户挑进这条通道的号（Cursor 与 Mesh 节点没有）。 */
  members: ChannelMember[];
  /** 用户指定的默认通道：裸名 / 空模型走这里。 */
  isDefault: boolean;
  /** 平台级不可用原因；与某一个账号冷却/掉登录不同。 */
  unavailableReason: string | null;
  /** 有没有号能接聊天。 */
  ready: boolean;
  /** 有没有号能接媒体（生图 / 生视频）。 */
  mediaReady: boolean;
  lane: GatewayLane;
  chatModels: string[];
  imageModels: string[];
  videoModels: string[];
  prefixes: string[];
  /** 通道计费倍率基点（10000 = 1.00×）。 */
  multiplierBps?: number;
  /** 通道类型：本机（local），或 Mesh 远端节点（mesh）。 */
  kind?: "local" | "mesh";
  /** 到远端节点的延迟(ms)；0 / 缺省 = 没量过，界面不要显示。 */
  latencyMs?: number;
  peerInfo?: { node_id: string; device_name: string; latency_ms: number };
}

/** 网关内置、不由用户建的 id，再加上能建通道的平台 id。没有通道列表时拿它认前缀。 */
const KNOWN_IDS: readonly string[] = [
  "cursor",
  "grokbot",
  "mesh",
  "chatgpt",
  "kiro",
  "zcode",
  "qoder",
  "claude",
  "antigravity",
  "provider",
  "workbuddy",
  "doubao",
  "amazon-quick",
  "trae",
  "loomy",
  "quwork",
  "raccoon",
  "codearts",
  "kimicode",
  "catpaw",
  "qwen-code",
  "iflow",
  "bailian-coding",
  "opencode-zen",
];

/**
 * 平台自己的前缀与别名 → 平台 id。只在没有通道列表时用来切 `{前缀}/{模型}`；
 * 有列表时以通道自己报的前缀为准（平台前缀落到这个平台排在最前的那条通道）。
 */
const PREFIX_ALIASES: Record<string, LocalChannelId> = {
  cursor: "cursor",
  grokbot: "grokbot",
  gb: "grokbot",
  chatgpt: "chatgpt",
  codex: "chatgpt",
  "openai-oauth": "chatgpt",
  kiro: "kiro",
  zcode: "zcode",
  glm: "zcode",
  qoder: "qoder",
  "qoder-cn": "qoder",
  claude: "claude",
  antigravity: "antigravity",
  agy: "antigravity",
  google: "antigravity",
  provider: "provider",
  workbuddy: "workbuddy",
  wb: "workbuddy",
  doubao: "doubao",
  db: "doubao",
  "amazon-quick": "amazon-quick",
  quick: "amazon-quick",
  quickwork: "amazon-quick",
  "aws-quick": "amazon-quick",
  trae: "trae",
  "trae-cn": "trae",
  "trae-sg": "trae",
  loomy: "loomy",
  xunfei: "loomy",
  quwork: "quwork",
  qurwork: "quwork",
  raccoon: "raccoon",
  xhx: "raccoon",
  codearts: "codearts",
  madao: "codearts",
  kimicode: "kimicode",
  "kimi-code": "kimicode",
  catpaw: "catpaw",
  catdesk: "catpaw",
  "qwen-code": "qwen-code",
  qwen_code: "qwen-code",
  qwencode: "qwen-code",
  iflow: "iflow",
  "iflow-cli": "iflow",
  xinliu: "iflow",
  "bailian-coding": "bailian-coding",
  bailian_coding: "bailian-coding",
  "dashscope-coding": "bailian-coding",
  "opencode-zen": "opencode-zen",
  opencode_zen: "opencode-zen",
  zen: "opencode-zen",
  mesh: "mesh",
  p2p: "mesh",
};

const slug = (s: string) => s.toLowerCase().replace(/\s+/g, "-");

/**
 * Mesh 节点在模型 id 里的前缀：设备名去掉首尾空白、ASCII 字母转小写、每个半角空格换成一个连字符，
 * 「家中台式机 (Mac Studio)」→ `家中台式机-(mac-studio)`。
 *
 * 网关原样的设备名和这种写法都认（`mesh/mod.rs` 的 `prefix_slug`），界面上只露这一种：
 * 模型 id 和远端卡上的前缀都从这里出，用户照着卡片抄进客户端的就是模型列表里的那个。
 * 所以要和网关逐字一致，不能多规整：网关只换半角空格、只转 ASCII 大小写，括号、全角空格、
 * 连着的两个空格多处理一步，抄过去的前缀它就认不出来了。
 */
export function peerPrefix(deviceName: string): string {
  return deviceName
    .trim()
    .replace(/[A-Z]/g, (c) => c.toLowerCase())
    .replace(/ /g, "-");
}

/** 这条通道认不认 `head/…` 这样的前缀（自己的 id、报出来的前缀，Mesh 节点的设备名）。 */
function claimsHead(c: LocalChannel, head: string): boolean {
  const h = head.toLowerCase();
  const cid = c.id.toLowerCase();
  if (cid === h || slug(cid) === h) return true;
  return c.prefixes.some((p) => {
    const clean = p.toLowerCase().replace(/\/$/, "");
    return clean === h || slug(clean) === h;
  });
}

export function isChannelId(id: string | null | undefined, channels?: LocalChannel[]): id is LocalChannelId {
  if (!id) return false;
  const lower = id.toLowerCase();
  if (channels) return channels.some((c) => c.id.toLowerCase() === lower || slug(c.id) === lower);
  return KNOWN_IDS.includes(lower);
}

/**
 * 用户设的默认通道。给了通道列表时只认列表里有的那条；默认通道被删了（或从没建过）就退回
 * 列表里的第一条，调用方要的是「一条能选的通道」。要知道默认通道本身还在不在，用 [`defaultChannelOf`]。
 */
export function defaultChannelId(status: GatewayStatus | null | undefined, channels?: LocalChannel[]): LocalChannelId {
  const id = status?.settings.defaultChannel?.toLowerCase();
  if (id && (!channels || channels.some((c) => c.id.toLowerCase() === id))) return id;
  const first = channels?.[0]?.id;
  if (first) return first;
  return id || CURSOR;
}

/** 默认通道这条记录本身：设置里写的 id，以及它此刻还在不在列表里（被删了的话裸名请求会被拒）。 */
export function defaultChannelOf(
  status: GatewayStatus | null | undefined,
  channels: LocalChannel[],
): { id: LocalChannelId; channel: LocalChannel | null } {
  const id = (status?.settings.defaultChannel || CURSOR).toLowerCase();
  return { id, channel: channels.find((c) => c.id.toLowerCase() === id) ?? null };
}

/**
 * `{通道}/{模型}` 的第一段。给了通道列表时按通道自己报的前缀认（用户建的 `claude-work/` 也认得）；
 * 认不出再按平台前缀认。都对不上就当裸名（供应商的模型 id 自己也可能带斜杠）。
 */
export function splitModelId(id: string, channels?: LocalChannel[]): { channel: LocalChannelId | null; name: string } {
  const slash = id.indexOf("/");
  if (slash <= 0) return { channel: null, name: id };
  const head = id.slice(0, slash);
  const rest = id.slice(slash + 1);
  const hit = channels?.find((c) => claimsHead(c, head));
  if (hit) return { channel: hit.id, name: rest };
  const alias = PREFIX_ALIASES[head.toLowerCase()] ?? null;
  if (alias) return { channel: alias, name: rest };
  return { channel: null, name: id };
}

/** 通道里「号」的量词：供应商按家数，Mesh 按节点数，别的按号数。参数是平台。 */
export function unitOf(platform: ChannelPlatformId): string {
  if (platform === "provider") return "家";
  if (platform === "mesh") return "个节点";
  return "个号";
}

/** 平台在界面上不露面的通道（老版本留下的 Gemini 网页协议）。号的页签也是藏着的。 */
const HIDDEN_PLATFORMS = new Set<string>(["gemini-web"]);

export function localChannels(
  status: GatewayStatus | null | undefined,
  local?: LocalModel[] | null,
  peers?: { node_id: string; device_name: string; remote_models: string[]; latency_ms: number }[] | null,
): LocalChannel[] {
  // 原样用设置里的 id：默认通道被删了的话谁都不标「默认」，界面会提示去另设一条。
  const defaultId = (status?.settings.defaultChannel || CURSOR).toLowerCase();
  const extras: LocalChannel[] = (status?.channels ?? [])
    .filter((ch) => ch.platform !== "mesh" && !HIDDEN_PLATFORMS.has(ch.platform))
    .map((ch) => ({
      id: ch.id,
      label: ch.label,
      vendor: ch.vendor,
      platform: ch.platform,
      members: ch.members ?? [],
      isDefault: ch.id.toLowerCase() === defaultId,
      unavailableReason: null,
      ready: ch.ready,
      mediaReady: ch.mediaReady,
      lane: ch.lane,
      chatModels: ch.chatModels,
      imageModels: ch.imageModels,
      videoModels: ch.videoModels,
      prefixes: ch.prefixes,
      multiplierBps: ch.multiplierBps,
      kind: "local" as const,
    }));

  const cursorModels = (local ?? []).filter((m) => splitModelId(m.id).channel === CURSOR);
  const cursorLane = status?.lane ?? EMPTY_LANE;
  const cursorUnavailable = status?.cursorInferenceUnavailableReason ?? null;
  const cursor: LocalChannel = {
    id: CURSOR,
    label: "Cursor",
    vendor: "cursor",
    platform: "cursor",
    members: [],
    isDefault: defaultId === CURSOR,
    unavailableReason: cursorUnavailable,
    ready: !cursorUnavailable && cursorLane.candidates.some(usableCandidate),
    // 生图走另一条 AiService RPC；Stream 的停用不替它下结论。
    mediaReady: cursorLane.candidates.some(usableCandidate),
    lane: cursorLane,
    chatModels: cursorUnavailable
      ? []
      : cursorModels.filter((m) => (m.modality ?? "chat") === "chat").map((m) => m.id),
    imageModels: cursorModels.filter((m) => m.modality === "image").map((m) => m.id),
    videoModels: cursorModels.filter((m) => m.modality === "video").map((m) => m.id),
    prefixes: ["cursor/"],
    kind: "local" as const,
  };

  if (peers && peers.length > 0) {
    for (const p of peers) {
      const pid = p.device_name.toLowerCase();
      const pidSlug = peerPrefix(p.device_name);
      extras.push({
        id: pid,
        label: p.device_name,
        vendor: "aetherhub-mesh",
        platform: "mesh",
        members: [],
        isDefault: false,
        unavailableReason: null,
        ready: true,
        mediaReady: false,
        lane: { current: null, candidates: [], missing: [], available: [] },
        chatModels: p.remote_models.map((m) => {
          if (m.toLowerCase().startsWith(`${pid}/`) || m.toLowerCase().startsWith(`${pidSlug.toLowerCase()}/`)) return m;
          return `${pidSlug}/${m}`;
        }),
        imageModels: [],
        videoModels: [],
        prefixes: [`${pid}/`, `${pidSlug}/`, `mesh/${pid}/`, `mesh/${pidSlug}/`],
        kind: "mesh" as const,
        latencyMs: p.latency_ms,
        peerInfo: p,
      });
    }
  }

  return [cursor, ...extras];
}

/** 一条通道能接的全部模型 id。 */
export function modelsOf(ch: LocalChannel): string[] {
  return [...ch.chatModels, ...ch.imageModels, ...ch.videoModels];
}

/** 这个本地模型此刻会走哪条通道。带前缀认前缀；裸名走用户默认通道。 */
export function channelOfModel(channels: LocalChannel[], id: string): LocalChannelId {
  const lower = id.toLowerCase();
  for (const ch of channels) {
    if (lower.startsWith(`${ch.id.toLowerCase()}/`)) return ch.id;
    if (ch.prefixes.some((p) => lower.startsWith(p.toLowerCase()))) return ch.id;
  }
  const split = splitModelId(id, channels);
  if (split.channel) {
    const matched = channels.find((c) => c.id.toLowerCase() === split.channel?.toLowerCase());
    if (matched) return matched.id;
  }
  return channels.find((c) => c.isDefault)?.id ?? CURSOR;
}

export function channelOf(status: GatewayStatus | null | undefined, id: GatewayChannelId): ChannelSnapshot | null {
  return status?.channels.find((c) => c.id === id) ?? null;
}

/** 一个平台建了哪几条通道（按用户排的顺序）。 */
export function channelsOfPlatform(status: GatewayStatus | null | undefined, platform: string): ChannelSnapshot[] {
  return (status?.channels ?? []).filter((c) => c.platform === platform);
}

/** 号在接力队里的状态，越靠前越值得在账号卡上说出来。 */
const STATE_RANK: Record<GatewayCandidate["state"]["kind"], number> = {
  current: 5,
  exhausted: 4,
  quota_line: 3,
  cooled: 2,
  ready: 1,
};

/**
 * 一个平台的号在网关里的样子：把这个平台每条通道的接力队并成一份（账号卡用）。
 * 同一个号可以同时在几条通道里，取最值得说的那个状态（正在用 > 耗尽 > 到线 > 冷却 > 待命）。
 * `available` 只剩一条通道都没进的号。
 */
export function laneOf(status: GatewayStatus | null | undefined, platform: string): GatewayLane {
  const lanes = channelsOfPlatform(status, platform).map((c) => c.lane);
  if (lanes.length === 0) return EMPTY_LANE;
  if (lanes.length === 1) return lanes[0]!;
  const byLabel = new Map<string, GatewayCandidate>();
  for (const lane of lanes) {
    for (const c of lane.candidates) {
      const key = c.label.toLowerCase();
      const seen = byLabel.get(key);
      if (!seen || STATE_RANK[c.state.kind] > STATE_RANK[seen.state.kind]) byLabel.set(key, c);
    }
  }
  const candidates = [...byLabel.values()];
  const inLane = new Set(candidates.map((c) => c.label.toLowerCase()));
  const missing = [...new Set(lanes.flatMap((l) => l.missing))].filter((m) => !inLane.has(m.toLowerCase()));
  const everywhere = new Set([...inLane, ...missing.map((m) => m.toLowerCase())]);
  const available = lanes[0]!.available.filter(
    (a) => !everywhere.has(a.label.toLowerCase()) && lanes.every((l) => l.available.some((x) => x.label === a.label)),
  );
  return {
    current: candidates.find((c) => c.state.kind === "current")?.label ?? lanes.find((l) => l.current)?.current ?? null,
    candidates,
    missing,
    available,
  };
}

/** 能接请求的号：正在用、待接力、或只是对某个模型冷却。 */
export function usableCandidate(c: GatewayCandidate): boolean {
  return c.state.kind === "current" || c.state.kind === "ready" || c.state.kind === "cooled";
}

/** 网关开着，但所有通道（含 Cursor）都没有一个号能接。 */
export function starved(status: GatewayStatus): boolean {
  if (!status.running) return false;
  if (!status.cursorInferenceUnavailableReason && status.lane.candidates.some(usableCandidate)) return false;
  return !status.channels.some((c) => c.lane.candidates.some(usableCandidate));
}

export type Tone = "ok" | "warn" | "default";

export interface ChannelSummary {
  text: string;
  tone: Tone;
}

/** 一条通道里能接的号 / 总数 / 正在用的那个。 */
export function laneCount(lane: GatewayLane): { usable: number; total: number; current: GatewayCandidate | null } {
  return {
    usable: lane.candidates.filter(usableCandidate).length,
    total: lane.candidates.length + lane.missing.length,
    current: lane.candidates.find((c) => c.state.kind === "current") ?? null,
  };
}

/**
 * 一句网关视角的结论：几个能接、谁在用。默认通道没号是真没有（裸名会被拒）；
 * 其余通道没号只是「写成 {id}/… 才会走这里」，不是坏消息。
 */
export function channelSummary(
  ch: Pick<LocalChannel, "id" | "label" | "lane" | "imageModels" | "videoModels" | "chatModels" | "mediaReady"> & {
    platform?: ChannelPlatformId;
    isDefault?: boolean;
    unavailableReason?: string | null;
  },
): ChannelSummary {
  if (ch.unavailableReason) {
    const shortReason = ch.unavailableReason.length > 30 ? "暂不可用 · 请切换至其他通道" : ch.unavailableReason;
    return { text: shortReason, tone: "warn" };
  }
  const platform = ch.platform ?? ch.id;
  const { usable, total, current } = laneCount(ch.lane);
  if (ch.isDefault) {
    if (total === 0) return { text: "未配置可用账号", tone: "warn" };
    if (usable === 0) return { text: `${total} 个账号不可用`, tone: "warn" };
    return { text: `${usable} / ${total} 可用${current ? ` · 当前：${current.label}` : ""}`, tone: "ok" };
  }
  const prefix = `${ch.id}/`;
  if (platform === "provider") {
    if (total === 0) return { text: `还没有供应商 · 前缀 ${prefix}`, tone: "default" };
    if (usable === 0) return { text: `${total} 家供应商不可用`, tone: "warn" };
    return { text: `${usable} / ${total} 可用${current ? ` · 当前：${current.label}` : ""}`, tone: "ok" };
  }
  if (platform === "mesh") {
    if (total === 0) return { text: `去中心化网络 · 前缀 ${prefix}`, tone: "default" };
    return { text: `${usable} / ${total} 节点就绪 · 前缀 ${prefix}`, tone: "ok" };
  }
  if (total === 0) return { text: `未配置账号 · 前缀 ${prefix}`, tone: "default" };
  if (usable === 0) return { text: `${total} 个账号不可用`, tone: "warn" };
  const media = ch.imageModels.length + ch.videoModels.length > 0 ? (ch.mediaReady ? " · 可出图" : " · 无媒体额度") : "";
  return {
    text: `${usable} / ${total} 可用${current ? ` · 当前：${current.label}` : ""}${media}`,
    tone: "ok",
  };
}
