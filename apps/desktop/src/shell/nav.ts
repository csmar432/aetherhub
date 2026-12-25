/**
 * 导航模型。外壳、各页的跳转、预览脚手架的 `?route=` 都读这一份。
 *
 * 精简为 5 个一级菜单 + 底部常驻本地网关底座与设置：
 * - **概览**（`#overview`）：默认首页。
 * - **号源与网关**：
 *   - **账号**（`#accounts/<platform>`）：8 个平台号源；仅 Cursor 下收敛「账号库 / IDE 切号 / API 注入」3 个二级子 Tab。
 *   - **接入**（`#connect`）：统一兼容网关与本地 Agent 接入中心（本地客户端 / 模型分配 / 聚合号池 / 通道与分发）。
 * - **使用**：
 *   - **模型**（`#models`）：全量可用模型目录与「试一下」。
 *   - **体验**（`#playground/<view>`）：对话、绘图、视频、作品库。
 *
 * 兼容路由：`#switcher`、`#panel`、`#channels`、`#gateway` 等历史地址全部平滑重定向到新入口，零死链。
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

/** 账号页的平台页签（全量真实平台）。 */
export type AccountPlatform = "cursor" | "chatgpt" | "kiro" | "zcode" | "qoder" | "claude" | "antigravity" | "provider";

/** Cursor 平台下的账号级二级子页签（仅选中 Cursor 时出现）。 */
export type CursorSubTab = "library" | "switcher" | "grokbot" | "panel";

/** 供应商平台下的品牌快捷直达分类（14 大内置协议号池 + API 渠道预设）。 */
export type ProviderCategory =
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
  | "opencode-zen"
  | "presets";

/** 接入页的一级模块页签：本地客户端 / 模型分配 / 聚合号池 / 通道与分发。 */
export type ConnectTab = "clients" | "routing" | "pool" | "channels";

/** 能一键写配置的客户端。接入页按它选中哪一个。 */
export type ClientId =
  | "cursor"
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

export type PlaygroundView = "chat" | "image" | "video" | "assets";

export type SettingsTab = "general" | "permissions" | "advanced" | "log" | "about";

/** 「API 注入」的档位：原生 / CRSR。 */
export type PanelMode = "native" | "crsr";

export type GatewaySub = "pool" | AccountPlatform;
export type ChannelSub = "pool" | "models" | "priority" | "routes" | "subkeys" | "new" | "edit";

export interface Route {
  section: Section;
  /** 网关里的哪一条通道（对 `connect` / `models` / `channels` 有意义）。 */
  channel?: string;
  /** 预选的模型 id（对 `connect` / `models` / `playground` 有意义）。 */
  model?: string;
  /** Cursor 切号预选邮箱（`#accounts/cursor?tab=switcher&email=...`）。 */
  email?: string;
  /** 账号页平台（缺省为 cursor）。 */
  platform?: AccountPlatform;
  /** 供应商页签下的品牌直达分类（`#accounts/provider?cat=amazon-quick|trae|loomy|quwork|raccoon|codearts|kimicode|catpaw|workbuddy|doubao|qwen-code|iflow|bailian-coding|opencode-zen|presets`）。 */
  category?: ProviderCategory;
  /** Cursor 账号页二级子页签（`library` 缺省不写进 hash）。 */
  accountTab?: CursorSubTab;
  /** 接入页模块页签（`clients` 缺省不写进 hash）。 */
  connectTab?: ConnectTab;
  /** 接入页客户端（缺省为 Claude Code）。 */
  client?: ClientId;
  /** 体验页子项。 */
  view?: PlaygroundView;
  /** 设置页页签。 */
  tab?: SettingsTab;
  /** 接入页「通道与分发」子动作（`routes` / `subkeys` / `new` / `edit`）。 */
  sub?: GatewaySub | ChannelSub | string;
  /** Cursor API 注入档位（`native` / `crsr`）。 */
  mode?: PanelMode;
}

export const DEFAULT_ROUTE: Route = { section: "overview" };

export interface SectionMeta {
  id: Section;
  label: string;
  icon: string;
}

export const SECTIONS: SectionMeta[] = [
  { id: "overview", label: "概览", icon: "grid" },
  { id: "accounts", label: "账号", icon: "accounts" },
  { id: "connect", label: "接入", icon: "plug" },
  { id: "models", label: "模型", icon: "layers" },
  { id: "playground", label: "体验", icon: "flask" },
  { id: "settings", label: "设置", icon: "settings" },
];

/** 侧栏这一项该不该亮。 */
export function navOwns(item: Section, current: Section): boolean {
  if (item === "accounts" && (current === "switcher" || current === "panel")) return true;
  if (item === "connect" && current === "channels") return true;
  return item === current;
}

export interface NavGroup {
  id: string;
  label: string | null;
  items: Section[];
}

/** 精简 5+1 侧栏：概览 | 号源与网关（账号 · 接入）| 使用（模型 · 体验）+ 底部常驻网关底座与设置。 */
export const NAV_GROUPS: NavGroup[] = [
  { id: "home", label: null, items: ["overview"] },
  { id: "sources", label: "号源与网关", items: ["accounts", "connect"] },
  { id: "use", label: "使用", items: ["models", "playground"] },
];

export interface PlaygroundViewMeta {
  id: PlaygroundView;
  label: string;
  icon: string;
}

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

export const ACCOUNT_PLATFORMS: AccountPlatformMeta[] = [
  { id: "cursor", label: "Cursor" },
  { id: "chatgpt", label: "ChatGPT" },
  { id: "kiro", label: "Kiro" },
  { id: "zcode", label: "ZCode" },
  { id: "qoder", label: "Qoder" },
  { id: "claude", label: "Claude" },
  { id: "antigravity", label: "Antigravity" },
  { id: "provider", label: "供应商" },
];

export const CLIENT_IDS: ClientId[] = [
  "cursor",
  "claude",
  "codex",
  "opencode",
  "grok",
  "pi",
  "dsh",
  "gemini",
  "qwencode",
  "droid",
  "aider",
  "goose",
];

export interface SettingsTabMeta {
  id: SettingsTab;
  label: string;
  icon: string;
}

export const SETTINGS_TABS: SettingsTabMeta[] = [
  { id: "general", label: "通用", icon: "settings" },
  { id: "permissions", label: "权限", icon: "shield" },
  { id: "advanced", label: "高级", icon: "folder" },
  { id: "log", label: "日志", icon: "list" },
  { id: "about", label: "关于", icon: "info" },
];

const SECTION_IDS = new Set<string>([...SECTIONS.map((s) => s.id), "channels", "switcher", "panel"]);
const VIEW_IDS = new Set<string>(PLAYGROUND_VIEWS.map((v) => v.id));
const TAB_IDS = new Set<string>(SETTINGS_TABS.map((t) => t.id));
const PLATFORM_IDS = new Set<string>(ACCOUNT_PLATFORMS.map((p) => p.id));
const CONNECT_TABS = new Set<string>(["clients", "routing", "pool", "channels"]);
const CURSOR_TABS = new Set<string>(["library", "switcher", "grokbot", "panel"]);
const PROVIDER_CATS = new Set<string>([
  "amazon-quick",
  "trae",
  "loomy",
  "quwork",
  "raccoon",
  "codearts",
  "kimicode",
  "catpaw",
  "workbuddy",
  "doubao",
  "qwen-code",
  "iflow",
  "bailian-coding",
  "opencode-zen",
  "presets",
]);
const MODE_IDS = new Set<string>(["native", "crsr"]);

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
  crsr: "crsr",
};

export function sectionMeta(id: Section): SectionMeta {
  return (
    SECTIONS.find((s) => s.id === id) ?? {
      id,
      label: id === "panel" ? "API 注入" : id === "channels" ? "接入" : id,
      icon: id === "panel" ? "crsr" : "plug",
    }
  );
}

function mapChannelSubToConnect(sub: string | undefined, channel: string | undefined, model: string | undefined): Route {
  if (sub === "models") {
    return go("models", { channel: channel || "cursor" });
  }
  if (sub === "priority") {
    return go("connect", { connectTab: "routing" });
  }
  if (sub === "pool" && !channel) {
    return go("connect", { connectTab: "pool" });
  }
  if (sub === "subkeys" || sub === "routes" || sub === "new" || sub === "edit" || sub === "pool") {
    return go("connect", { connectTab: "channels", channel, model, sub });
  }
  return go("connect", { connectTab: "channels", channel, model });
}

/**
 * `#connect?tab=routing` / `#accounts/cursor?tab=panel&mode=crsr` 等 hash → 路由。
 * 所有历史地址（`#switcher` / `#panel` / `#channels` / `#gateway`）均无缝映射至新目标路由。
 */
export function parseRoute(hash: string): Route {
  const raw = hash.replace(/^#\/?/, "");
  const [pathPart = "", queryPart = ""] = raw.split("?", 2);
  const [head = "", tail = ""] = pathPart.split("/", 2);
  const legacy = LEGACY[pathPart] ?? LEGACY[head];
  const rawSection: Section = legacy ?? (SECTION_IDS.has(head) ? (head as Section) : DEFAULT_ROUTE.section);
  const query = new URLSearchParams(queryPart);

  // 历史入口重定向：#switcher → 账号 · Cursor · IDE 切号
  if (rawSection === "switcher") {
    const email = query.get("email")?.trim();
    return go("accounts", { platform: "cursor", accountTab: "switcher", email: email || undefined });
  }

  // 历史入口重定向：#panel(/mode) / #sand / #crsr → 账号 · Cursor · API 注入
  if (rawSection === "panel") {
    const mode = legacy
      ? LEGACY_MODE[pathPart]
      : MODE_IDS.has(tail)
        ? (tail as PanelMode)
        : undefined;
    return go("accounts", { platform: "cursor", accountTab: "panel", mode });
  }

  // 历史入口重定向：#channels(?sub=...) → 接入对应子页签
  if (rawSection === "channels") {
    const sub = query.get("sub")?.trim() || undefined;
    const channel = query.get("channel")?.trim() || undefined;
    const model = query.get("model")?.trim() || undefined;
    return mapChannelSubToConnect(sub, channel, model);
  }

  const route: Route = { section: rawSection };

  if (rawSection === "connect") {
    const tab = query.get("tab")?.trim();
    if (tab && CONNECT_TABS.has(tab) && tab !== "clients") {
      route.connectTab = tab as ConnectTab;
    }
    const model = query.get("model")?.trim();
    if (model) route.model = model;
    const channel = query.get("channel")?.trim();
    if (channel) route.channel = channel;
    if (!channel && query.get("provider")?.trim()) route.channel = "provider";
    const client = query.get("client")?.trim();
    if (client && (CLIENT_IDS as string[]).includes(client)) route.client = client as ClientId;
    const sub = query.get("sub")?.trim();
    if (sub) route.sub = sub;
  } else if (rawSection === "models") {
    const model = query.get("model")?.trim();
    if (model) route.model = model;
    const channel = query.get("channel")?.trim();
    if (channel) route.channel = channel;
    if (!channel && query.get("provider")?.trim()) route.channel = "provider";
  } else if (rawSection === "playground") {
    if (VIEW_IDS.has(tail)) route.view = tail as PlaygroundView;
    const model = query.get("model")?.trim();
    if (model) route.model = model;
  } else if (rawSection === "accounts") {
    if (PLATFORM_IDS.has(tail)) route.platform = tail as AccountPlatform;
    const cat = query.get("cat")?.trim();
    if (route.platform === "provider" && cat && PROVIDER_CATS.has(cat)) {
      route.category = cat as ProviderCategory;
    }
    const tab = query.get("tab")?.trim();
    if ((!route.platform || route.platform === "cursor") && tab && CURSOR_TABS.has(tab) && tab !== "library") {
      route.platform = "cursor";
      route.accountTab = tab as CursorSubTab;
      const email = query.get("email")?.trim();
      if (tab === "switcher" && email) route.email = email;
      const mode = query.get("mode")?.trim();
      if (tab === "panel" && mode && MODE_IDS.has(mode)) route.mode = mode as PanelMode;
    }
  } else if (rawSection === "settings") {
    if (TAB_IDS.has(tail)) route.tab = tail as SettingsTab;
  }

  return route;
}

export function routeHash(r: Route): string {
  let hash = `#${r.section}`;
  if (r.section === "connect") {
    const q = new URLSearchParams();
    if (r.connectTab && r.connectTab !== "clients") q.set("tab", r.connectTab);
    if (r.client) q.set("client", r.client);
    if (r.channel) q.set("channel", r.channel);
    if (r.model) q.set("model", r.model);
    if (r.sub) q.set("sub", r.sub);
    const qs = q.toString();
    if (qs) hash += `?${qs}`;
  } else if (r.section === "models") {
    const q = new URLSearchParams();
    if (r.channel) q.set("channel", r.channel);
    if (r.model) q.set("model", r.model);
    const qs = q.toString();
    if (qs) hash += `?${qs}`;
  } else if (r.section === "playground") {
    if (r.view) hash += `/${r.view}`;
    if (r.model) hash += `?model=${encodeURIComponent(r.model)}`;
  } else if (r.section === "accounts") {
    if (r.platform) hash += `/${r.platform}`;
    const q = new URLSearchParams();
    if (r.platform === "provider" && r.category) {
      q.set("cat", r.category);
    }
    if (r.accountTab && r.accountTab !== "library") {
      q.set("tab", r.accountTab);
      if (r.accountTab === "switcher" && r.email) q.set("email", r.email);
      if (r.accountTab === "panel" && r.mode) q.set("mode", r.mode);
    }
    const qs = q.toString();
    if (qs) hash += `?${qs}`;
  } else if (r.section === "settings" && r.tab) {
    hash += `/${r.tab}`;
  }
  return hash;
}

/** 从任何地方「去某一页」用这个，别手拼对象。历史 section 会自动归一到新 IA 路由。 */
export function go(
  section: Section,
  opts?: {
    channel?: string;
    model?: string;
    client?: ClientId;
    email?: string;
    platform?: AccountPlatform;
    category?: ProviderCategory;
    accountTab?: CursorSubTab;
    connectTab?: ConnectTab;
    view?: PlaygroundView;
    tab?: SettingsTab;
    sub?: GatewaySub | ChannelSub | string;
    mode?: PanelMode;
  },
): Route {
  if (section === "switcher") {
    return go("accounts", { platform: "cursor", accountTab: "switcher", email: opts?.email });
  }
  if (section === "panel") {
    return go("accounts", { platform: "cursor", accountTab: "panel", mode: opts?.mode });
  }
  if (section === "channels") {
    return mapChannelSubToConnect(opts?.sub ? String(opts.sub) : undefined, opts?.channel?.trim(), opts?.model?.trim());
  }
  if (section === "gateway") {
    return { section: "overview" };
  }

  const r: Route = { section };
  if (section === "connect") {
    if (opts?.connectTab && opts.connectTab !== "clients") r.connectTab = opts.connectTab;
    if (opts?.client) r.client = opts.client;
    if (opts?.channel?.trim()) r.channel = opts.channel.trim();
    if (opts?.model?.trim()) r.model = opts.model.trim();
    if (opts?.sub) r.sub = opts.sub;
  } else if (section === "models") {
    if (opts?.channel?.trim()) r.channel = opts.channel.trim();
    if (opts?.model?.trim()) r.model = opts.model.trim();
  } else if (section === "playground") {
    if (opts?.view) r.view = opts.view;
    if (opts?.model?.trim()) r.model = opts.model.trim();
  } else if (section === "accounts") {
    if (opts?.platform) r.platform = opts.platform;
    if (opts?.platform === "provider" && opts?.category) r.category = opts.category;
    if ((!opts?.platform || opts.platform === "cursor") && opts?.accountTab && opts.accountTab !== "library") {
      r.platform = "cursor";
      r.accountTab = opts.accountTab;
      if (opts.accountTab === "switcher" && opts?.email?.trim()) r.email = opts.email.trim();
      if (opts.accountTab === "panel" && opts?.mode) r.mode = opts.mode;
    }
  } else if (section === "settings") {
    if (opts?.tab) r.tab = opts.tab;
  }
  return r;
}
