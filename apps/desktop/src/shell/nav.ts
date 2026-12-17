/**
 * 导航模型。外壳、各页的跳转、预览脚手架的 `?route=` 都读这一份。
 *
 * 侧栏三组（按用户真实心智顺排：先看全局 → 准备弹药 → 接入使用）：
 *
 * - **概览**：默认首页。
 * - **号源与通道**：账号（9 个平台的号与供应商）· 通道（号怎么组织成路由，以及分发子密钥）。
 * - **接入与使用**：接入（怎么配客户端）· 模型（能调什么）· 体验（本机直接用起来：对话、绘图、视频、作品库）。
 *
 * 底部常驻本地网关底座（开关、设置、实时请求流）和设置。
 *
 * Cursor 专属（IDE 切号 `#switcher`、Agent 面板的计费补丁 `#panel`）准备下线，侧栏和 ⌘K 都不摆它。
 * 两页和地址还在：账号抽屉里的「切号」进得去，两页顶上的页签互通——装过 CRSR / Sand 的人还找得到卸载。
 */

export type Section =
  | "overview"
  | "channels"
  | "models"
  | "playground"
  | "connect"
  | "gateway"
  | "accounts"
  | "switcher"
  | "panel"
  | "settings";

/**
 * 账号页的平台页签，也是网关通道的 id。Cursor 的号能切进 IDE、能进切号池 / 网关号池；
 * 其余几家的号只喂本机网关。供应商（`provider`）是用户自己的 API Key——它同样是一条通道，
 * 「号」是一家家供应商，所以和它们并列一页签。
 */
export type AccountPlatform = "cursor" | "chatgpt" | "grok" | "kiro" | "zcode" | "qoder" | "claude" | "antigravity" | "gemini-web" | "provider";

/** 能一键写配置的客户端。接入页按它选中哪一个。 */
export type ClientId = "cursor" | "claude" | "codex" | "opencode" | "grok" | "pi" | "dsh";

/**
 * 游乐场的三个子项。对话与图片是两种会话（走的接口不同：chat completions / images），
 * 资产是所有生成图片的画廊。它们在侧栏里挂在「游乐场」下面。
 */
export type PlaygroundView = "chat" | "image" | "video" | "assets";

/**
 * 设置页顶部的页签。放进地址（`#settings/advanced`）是为了让别的页能直达：概览上的
 * 「设置路径」落到高级、「全部记录」落到日志，而不是把人丢在设置首页再让他找。
 */
export type SettingsTab = "general" | "permissions" | "advanced" | "log" | "about";

/**
 * 「Cursor 面板」页的三档：原生 / CRSR / Sand。放进地址（`#panel/sand`）是为了让别的页能直达
 * 某一档；缺省由页面按盘上装着什么决定。
 */
export type PanelMode = "native" | "crsr" | "sand";

/**
 * 本地网关的下钻页：`#gateway/pool` 是 Cursor 号池。它曾经摊在网关页「通道」卡的 Cursor 那一行
 * 底下（点一下展开一格账号卡），一张卡里套着一列卡、抽屉又从卡里弹出来，层次乱；号多了那一格
 * 比页面上其它所有东西加起来还长。拆成自己一页：网关页只剩「开没开」和「几条通道各什么光景」，
 * 号池有完整的宽度摆卡、有自己的动作行，地址栏也能直达。
 */
export type GatewaySub = "pool" | AccountPlatform;
export type ChannelSub = "pool" | "models" | "subkeys" | "new" | "edit";

export interface Route {
  section: Section;
  /**
   * 只对 `connect` / `models` / `channels` 有意义：网关里的哪一条通道（平台 id：`cursor` / `chatgpt` …）。
   * 缺省由页面按状态定（默认 Cursor）。
   */
  channel?: string;
  /**
   * 只对 `connect` / `models` / `playground` 有意义：预选的模型 id
   * （从模型广场「用它接入」/「试一下」带过来）。
   */
  model?: string;
  /** 只对 `switcher` 有意义：池内确认切换，池外预选加入。 */
  email?: string;
  /** 只对 `accounts` 有意义：哪个平台的号。缺省是 Cursor。 */
  platform?: AccountPlatform;
  /** 只对 `connect` 有意义：选中哪个客户端。缺省是 Claude Code。 */
  client?: ClientId;
  /** 只对 `playground` 有意义：哪个子项。缺省由页面按上次停留的地方决定。 */
  view?: PlaygroundView;
  /** 只对 `settings` 有意义：哪个页签。缺省是通用。 */
  tab?: SettingsTab;
  /** 只对 `gateway` / `channels` 有意义：下钻到哪一页（网关 pool、通道 pool / models）。 */
  sub?: GatewaySub | ChannelSub | string;
  /** 只对 `panel` 有意义：看哪一档。缺省跟盘上装着的那一档。 */
  mode?: PanelMode;
}

export const DEFAULT_ROUTE: Route = { section: "overview" };

export interface SectionMeta {
  id: Section;
  label: string;
  /** 侧栏图标名（`ShellIcon` / `Icon` 的 name）。 */
  icon: string;
}

export const SECTIONS: SectionMeta[] = [
  { id: "overview", label: "概览", icon: "grid" },
  { id: "accounts", label: "账号", icon: "accounts" },
  { id: "channels", label: "通道", icon: "channels" },
  { id: "connect", label: "接入", icon: "plug" },
  { id: "panel", label: "API 注入", icon: "crsr" },
  { id: "models", label: "模型", icon: "layers" },
  { id: "playground", label: "体验", icon: "flask" },
  { id: "switcher", label: "Cursor 专属", icon: "switcher" },
  { id: "settings", label: "设置", icon: "settings" },
];

/** 侧栏这一项该不该亮。一项只代表一页；切号、计费补丁两页不在侧栏上，进去时侧栏没有亮着的项。 */
export function navOwns(item: Section, current: Section): boolean {
  return item === current;
}

export interface NavGroup {
  id: string;
  /** 分组小标题；顶部那组没有。 */
  label: string | null;
  items: Section[];
}

/** 侧栏的分组。概览单独置顶，中间按「供给（账号→通道）→ 消费（接入→模型→体验）」顺排，设置与网关固定在底部。 */
export const NAV_GROUPS: NavGroup[] = [
  { id: "home", label: null, items: ["overview"] },
  { id: "sources", label: "号源与通道", items: ["accounts", "channels"] },
  { id: "use", label: "接入与使用", items: ["connect", "panel", "models", "playground"] },
];

export interface PlaygroundViewMeta {
  id: PlaygroundView;
  label: string;
  icon: string;
}

/** 「体验」页顶上的四个子项（地址里的 id 不变：chat / image / video / assets）。 */
export const PLAYGROUND_VIEWS: PlaygroundViewMeta[] = [
  { id: "chat", label: "对话", icon: "chat" },
  { id: "image", label: "绘图", icon: "image" },
  { id: "video", label: "视频", icon: "play" },
  { id: "assets", label: "作品库", icon: "gallery" },
];

export interface AccountPlatformMeta {
  id: AccountPlatform;
  label: string;
}

/** 账号页顶部的平台页签。供应商排最后：它是用户自己的 API Key，不是某个平台的订阅号。 */
export const ACCOUNT_PLATFORMS: AccountPlatformMeta[] = [
  { id: "cursor", label: "Cursor" },
  { id: "chatgpt", label: "ChatGPT" },
  { id: "grok", label: "Grok Build" },
  { id: "kiro", label: "Kiro" },
  { id: "zcode", label: "ZCode" },
  { id: "qoder", label: "Qoder" },
  { id: "claude", label: "Claude" },
  { id: "antigravity", label: "Antigravity" },
  { id: "provider", label: "供应商" },
];

export const CLIENT_IDS: ClientId[] = ["cursor", "claude", "codex", "opencode", "grok", "pi", "dsh"];

export interface SettingsTabMeta {
  id: SettingsTab;
  label: string;
  /** `Icon` 的 name。 */
  icon: string;
}

/** 设置页顶部的五个页签，按「常改 → 少改 → 只看」排。 */
export const SETTINGS_TABS: SettingsTabMeta[] = [
  { id: "general", label: "通用", icon: "settings" },
  { id: "permissions", label: "权限", icon: "shield" },
  { id: "advanced", label: "高级", icon: "folder" },
  { id: "log", label: "日志", icon: "list" },
  { id: "about", label: "关于", icon: "info" },
];

const SECTION_IDS = new Set<string>([...SECTIONS.map((s) => s.id), "switcher", "panel"]);
const VIEW_IDS = new Set<string>(PLAYGROUND_VIEWS.map((v) => v.id));
const TAB_IDS = new Set<string>(SETTINGS_TABS.map((t) => t.id));
const PLATFORM_IDS = new Set<string>(ACCOUNT_PLATFORMS.map((p) => p.id));
/** 认 `?channel=` / `?model=` 的页：`#connect?channel=chatgpt&model=gpt-5`。 */
const CHANNELED = new Set<Section>(["channels", "connect", "models"]);
/** 子路径是平台的页：`#accounts/chatgpt`。 */
const PLATFORMED = new Set<Section>(["accounts"]);
/**
 * 游乐场的子路径是子项，模型退到 query：`#playground/image?model=gpt-image-1`。
 * 子项才是这一页的「在哪」，模型只是带进来的一个预选。
 */
const VIEWED = new Set<Section>(["playground"]);
/** 认 `?email=` 的页：`#switcher?email=a@b.com`。 */
const EMAILED = new Set<Section>(["switcher"]);
/** 子路径是页签的页：`#settings/advanced`。 */
const TABBED = new Set<Section>(["settings"]);
/** 子路径是下钻页的页：`#gateway/pool`。 */
const SUBBED = new Set<Section>(["gateway"]);
const SUB_IDS = new Set<string>(["pool", ...ACCOUNT_PLATFORMS.map((p) => p.id)]);
/** 子路径是档位的页：`#panel/sand`。 */
const MODED = new Set<Section>(["panel"]);
const MODE_IDS = new Set<string>(["native", "crsr", "sand"]);

/**
 * 上一版的地址还可能留在书签或预览链接里。认出来、换成新地址，而不是掉回概览。
 * Sand / CRSR 两页并成了「Cursor 面板」，旧地址各落到自己那一档（见 `LEGACY_MODE`）。
 */
const LEGACY: Record<string, Section> = {
  gateway: "overview",
  "use/gateway": "overview",
  mesh: "channels",
  "use/mesh": "channels",
  "use/switcher": "switcher",
  "use/sand": "panel",
  sand: "panel",
  crsr: "panel",
  use: "switcher",
  "connect/local": "connect",
  "models/local": "models",
};

const LEGACY_MODE: Record<string, PanelMode> = {
  "use/sand": "sand",
  sand: "sand",
  crsr: "crsr",
};

export function sectionMeta(id: Section): SectionMeta {
  return SECTIONS.find((s) => s.id === id) ?? { id, label: id === "panel" ? "计费补丁" : id, icon: "sand" };
}

/**
 * `#connect?model=claude-sonnet-5` 这种 hash → 路由。认不出的部分回默认值而不是报错：
 * 用户手改地址栏、旧版本留下的书签，都不该把界面弄成空白。
 */
export function parseRoute(hash: string): Route {
  const raw = hash.replace(/^#\/?/, "");
  const [pathPart = "", queryPart = ""] = raw.split("?", 2);
  const [head = "", tail = ""] = pathPart.split("/", 2);
  const legacy = LEGACY[pathPart] ?? LEGACY[head];
  const section: Section = legacy ?? (SECTION_IDS.has(head) ? (head as Section) : DEFAULT_ROUTE.section);
  const route: Route = { section };
  const query = new URLSearchParams(queryPart);
  if (CHANNELED.has(section)) {
    const model = query.get("model")?.trim();
    if (model) route.model = model;
    const channel = query.get("channel")?.trim();
    if (channel) route.channel = channel;
    const sub = query.get("sub")?.trim();
    if (section === "channels" && sub) route.sub = sub;
    // 上一版供应商不是通道，接入页地址里带的是 `?provider=<id>`：落到供应商通道。
    if (!channel && query.get("provider")?.trim()) route.channel = "provider";
    const client = query.get("client")?.trim();
    if (section === "connect" && client && (CLIENT_IDS as string[]).includes(client)) route.client = client as ClientId;
  }
  if (VIEWED.has(section)) {
    if (VIEW_IDS.has(tail)) route.view = tail as PlaygroundView;
    const model = query.get("model")?.trim();
    if (model) route.model = model;
  }
  if (EMAILED.has(section)) {
    const email = query.get("email")?.trim();
    if (email) route.email = email;
  }
  if (PLATFORMED.has(section) && PLATFORM_IDS.has(tail)) route.platform = tail as AccountPlatform;
  if (TABBED.has(section) && TAB_IDS.has(tail)) route.tab = tail as SettingsTab;
  if (!legacy && SUBBED.has(section) && SUB_IDS.has(tail)) route.sub = tail as GatewaySub;
  if (MODED.has(section)) {
    const mode = legacy ? LEGACY_MODE[pathPart] : MODE_IDS.has(tail) ? (tail as PanelMode) : undefined;
    if (mode) route.mode = mode;
  }
  return route;
}

export function routeHash(r: Route): string {
  let hash = `#${r.section}`;
  if (CHANNELED.has(r.section)) {
    const q = new URLSearchParams();
    if (r.section === "connect" && r.client) q.set("client", r.client);
    if (r.channel) q.set("channel", r.channel);
    if (r.model) q.set("model", r.model);
    if (r.section === "channels" && r.sub) q.set("sub", r.sub);
    const qs = q.toString();
    if (qs) hash += `?${qs}`;
  }
  if (VIEWED.has(r.section)) {
    if (r.view) hash += `/${r.view}`;
    if (r.model) hash += `?model=${encodeURIComponent(r.model)}`;
  }
  if (EMAILED.has(r.section) && r.email) hash += `?email=${encodeURIComponent(r.email)}`;
  if (PLATFORMED.has(r.section) && r.platform) hash += `/${r.platform}`;
  if (TABBED.has(r.section) && r.tab) hash += `/${r.tab}`;
  if (SUBBED.has(r.section) && r.sub) hash += `/${r.sub}`;
  if (MODED.has(r.section) && r.mode) hash += `/${r.mode}`;
  return hash;
}

/** 从任何地方「去某一页」用这个，别手拼对象。 */
export function go(
  section: Section,
  opts?: {
    channel?: string;
    model?: string;
    client?: ClientId;
    email?: string;
    platform?: AccountPlatform;
    view?: PlaygroundView;
    tab?: SettingsTab;
    sub?: GatewaySub | ChannelSub | string;
    mode?: PanelMode;
  },
): Route {
  const r: Route = { section };
  if ((CHANNELED.has(section) || VIEWED.has(section)) && opts?.model?.trim()) r.model = opts.model.trim();
  if (CHANNELED.has(section) && opts?.channel?.trim()) r.channel = opts.channel.trim();
  if (section === "channels" && opts?.sub) r.sub = opts.sub;
  if (section === "connect" && opts?.client) r.client = opts.client;
  if (VIEWED.has(section) && opts?.view) r.view = opts.view;
  if (EMAILED.has(section) && opts?.email?.trim()) r.email = opts.email.trim();
  if (PLATFORMED.has(section) && opts?.platform) r.platform = opts.platform;
  if (TABBED.has(section) && opts?.tab) r.tab = opts.tab;
  if (SUBBED.has(section) && opts?.sub) r.sub = opts.sub;
  if (MODED.has(section) && opts?.mode) r.mode = opts.mode;
  return r;
}
