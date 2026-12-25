import { useEffect, useMemo, useRef, useState } from "react";
import { localChannels } from "../gateway/channels";
import { setGatewayRunning } from "../relay/gatewayBus";
import { useRelay } from "../relay/useRelay";
import { Kbd } from "../ui/kbd";
import { Icon, Modal } from "../ui/primitives";
import { T } from "../ui/terms";
import { toast } from "../ui/toast";
import { ACCOUNT_PLATFORMS, go, PLAYGROUND_VIEWS, SETTINGS_TABS, type ClientId, type Route } from "./nav";
import { ShellIcon } from "./ShellIcon";

interface Command {
  id: string;
  group: "页面" | "操作" | "通道" | "模型";
  label: string;
  meta?: string;
  icon?: string;
  /** 通道就绪点。 */
  dot?: boolean;
  /** 额外的搜索词（英文名、拼音缩写之外的同义词）。 */
  keywords?: string;
  run: () => void;
}

const CLIENTS: Array<{ id: ClientId; label: string }> = [
  { id: "cursor", label: "Cursor IDE" },
  { id: "claude", label: "Claude Code" },
  { id: "codex", label: "Codex CLI" },
  { id: "opencode", label: "OpenCode" },
  { id: "grok", label: "Grok CLI" },
  { id: "pi", label: "Pi" },
  { id: "dsh", label: "DeepSeek Harness" },
  { id: "gemini", label: "Gemini CLI" },
  { id: "qwencode", label: "Qwen Code" },
  { id: "droid", label: "Factory Droid" },
  { id: "aider", label: "Aider" },
  { id: "goose", label: "Goose" },
];

const MODEL_LIMIT = 15;

/**
 * 快速导航（⌘K / Ctrl K）。所有页面和子页（设置页签、账号平台）、几个常用操作、通道、模型都能搜到。
 * ↑↓ 选择、↵ 打开、Esc 关闭。Cursor 切号 / 计费补丁准备下线，和侧栏一样不在这里摆。
 */
export function CommandPalette({
  open,
  onClose,
  onGo,
  onOpenActivity,
}: {
  open: boolean;
  onClose: () => void;
  onGo: (r: Route) => void;
  onOpenActivity?: () => void;
}) {
  if (!open) return null;
  return <Palette onClose={onClose} onGo={onGo} onOpenActivity={onOpenActivity} />;
}

function Palette({ onClose, onGo, onOpenActivity }: { onClose: () => void; onGo: (r: Route) => void; onOpenActivity?: () => void }) {
  const [query, setQuery] = useState("");
  const [active, setActive] = useState(0);
  const relay = useRelay({ catalogs: true });
  const list = useRef<HTMLDivElement | null>(null);
  const running = Boolean(relay.gateway?.running);

  const commands = useMemo<Command[]>(() => {
    const nav = (id: string, label: string, route: Route, icon: string, meta?: string, keywords?: string): Command => ({
      id,
      group: "页面",
      label,
      meta,
      icon,
      keywords,
      run: () => onGo(route),
    });
    const pages: Command[] = [
      nav("overview", "概览", go("overview"), "grid", undefined, "首页 用量 请求 gateway"),
      ...ACCOUNT_PLATFORMS.map((p) => nav(`accounts-${p.id}`, `账号 · ${p.label}`, go("accounts", { platform: p.id === "cursor" ? undefined : p.id }), "accounts", undefined, "号池 号源")),
      nav("accounts-cursor-switcher", "账号 · Cursor · IDE 切号", go("accounts", { platform: "cursor", accountTab: "switcher" }), "switcher", undefined, "切号 switcher 机器码"),
      nav("accounts-cursor-panel", "账号 · Cursor · API 注入", go("accounts", { platform: "cursor", accountTab: "panel" }), "crsr", undefined, "crsr 补丁 注入 回退"),
      nav("connect", "接入 · 本地客户端", go("connect"), "plug", undefined, "客户端 配置 client agent"),
      ...CLIENTS.map((c) => nav(`connect-${c.id}`, `接入 · ${c.label}`, go("connect", { client: c.id }), "plug")),
      nav("connect-routing", "接入 · 模型分配（优先级与别名）", go("connect", { connectTab: "routing" }), "layers", undefined, "模型分配 优先级 路由 替补 fallback alias priority"),
      nav("connect-pool", "接入 · 网关选号", go("connect", { connectTab: "pool" }), "channels", undefined, "网关选号 参战 冷却 pool"),
      nav("connect-channels", "接入 · 通道与分发", go("connect", { connectTab: "channels" }), "channels", undefined, "自定义通道 路由 前缀 mesh 出借"),
      nav("connect-subkeys", "接入 · 子密钥与跑付对账", go("connect", { connectTab: "channels", sub: "subkeys" }), "key", undefined, "subkey 子密钥 分发 跑付 账单 结清"),
      nav("models", "模型", go("models"), "layers", undefined, "模型广场 试一下 价格"),
      ...PLAYGROUND_VIEWS.map((v) => nav(`playground-${v.id}`, `${T.playground} · ${v.label}`, go("playground", { view: v.id }), v.icon, undefined, "游乐场 playground")),
      ...SETTINGS_TABS.map((t) => nav(`settings-${t.id}`, `设置 · ${t.label}`, go("settings", { tab: t.id }), t.icon)),
    ];
    const actions: Command[] = [
      {
        id: "gateway-toggle",
        group: "操作",
        label: running ? T.gatewayStop : T.gatewayStart,
        icon: "power",
        keywords: "网关 gateway 开关 启动 关闭",
        run: () =>
          void setGatewayRunning(!running).catch((e) => toast.error(running ? "网关没能停止" : "网关没能开启", { detail: e })),
      },
      ...(onOpenActivity
        ? [{ id: "activity", group: "操作" as const, label: "打开实时请求流", icon: "list", keywords: "请求 日志 activity", run: onOpenActivity }]
        : []),
    ];
    const channels: Command[] = localChannels(relay.gateway, relay.local).map((c) => ({
      id: `channel-${c.id}`,
      group: "通道",
      label: c.label,
      meta: c.prefixes[0] ?? `${c.id}/`,
      dot: c.ready,
      keywords: `${c.id} ${c.platform}`,
      run: () => onGo(go("channels", { channel: c.id })),
    }));
    const models: Command[] = (relay.local ?? []).map((m) => ({
      id: `model-${m.id}`,
      group: "模型",
      label: m.id,
      meta: m.vendorLabel,
      icon: "layers",
      keywords: `${m.series ?? ""} ${(m.aliases ?? []).join(" ")}`,
      run: () => onGo(go("models", { model: m.id })),
    }));
    return [...pages, ...actions, ...channels, ...models];
  }, [relay.gateway, relay.local, running, onGo, onOpenActivity]);

  const q = query.trim().toLowerCase();
  const { shown, hiddenModels } = useMemo(() => {
    const hit = (c: Command) => !q || `${c.label} ${c.meta ?? ""} ${c.keywords ?? ""} ${c.id}`.toLowerCase().includes(q);
    const matched = commands.filter(hit);
    // 没输入时只摆页面和操作；模型太多，输了字再出来。
    const base = q ? matched : matched.filter((c) => c.group === "页面" || c.group === "操作");
    const models = base.filter((c) => c.group === "模型");
    return {
      shown: [...base.filter((c) => c.group !== "模型"), ...models.slice(0, MODEL_LIMIT)],
      hiddenModels: Math.max(0, models.length - MODEL_LIMIT),
    };
  }, [commands, q]);

  useEffect(() => setActive(0), [q]);

  useEffect(() => {
    list.current?.querySelector<HTMLElement>(`[data-row="${active}"]`)?.scrollIntoView({ block: "nearest" });
  }, [active]);

  function run(c: Command | undefined) {
    if (!c) return;
    onClose();
    c.run();
  }

  let lastGroup: string | null = null;

  return (
    <Modal onClose={onClose} title="快速导航" wide className="cmdk">
      <div className="cmdk-input-wrap">
        <Icon name="search" size={16} />
        <input
          className="cmdk-input"
          placeholder="搜索页面、操作、通道或模型"
          value={query}
          autoFocus
          data-autofocus
          spellCheck={false}
          role="combobox"
          aria-expanded="true"
          aria-controls="cmdk-list"
          aria-activedescendant={shown[active] ? `cmdk-${active}` : undefined}
          onChange={(e) => setQuery(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "ArrowDown") {
              e.preventDefault();
              setActive((i) => Math.min(shown.length - 1, i + 1));
            } else if (e.key === "ArrowUp") {
              e.preventDefault();
              setActive((i) => Math.max(0, i - 1));
            } else if (e.key === "Enter") {
              e.preventDefault();
              run(shown[active]);
            } else if (e.key === "Escape" && query) {
              // 先清空，再按一次才关。
              e.preventDefault();
              setQuery("");
            }
          }}
        />
        <Kbd keys={["mod", "K"]} />
      </div>

      <div className="cmdk-list" id="cmdk-list" role="listbox" aria-label="快速导航结果" ref={list}>
        {shown.length === 0 ? <div className="cmdk-empty">没有匹配的结果</div> : null}
        {shown.map((c, i) => {
          const header = c.group !== lastGroup ? c.group : null;
          lastGroup = c.group;
          return (
            <div key={c.id}>
              {header ? <div className="cmdk-group">{header}</div> : null}
              <button
                type="button"
                id={`cmdk-${i}`}
                data-row={i}
                role="option"
                aria-selected={i === active}
                tabIndex={-1}
                className={`cmdk-item${i === active ? " is-active" : ""}`}
                onMouseMove={() => i !== active && setActive(i)}
                onClick={() => run(c)}
              >
                {c.dot != null ? <span className={`cmdk-dot${c.dot ? " is-live" : ""}`} aria-hidden /> : <ShellIcon name={c.icon ?? "grid"} size={15} />}
                <span className={`cmdk-item-label${c.group === "模型" ? " mono" : ""}`}>{c.label}</span>
                {c.meta ? <span className={`cmdk-item-meta${c.group === "通道" ? " mono" : ""}`}>{c.meta}</span> : null}
              </button>
            </div>
          );
        })}
        {hiddenModels > 0 ? <div className="cmdk-more">还有 {hiddenModels} 个模型，继续输入以缩小范围</div> : null}
      </div>

      <div className="cmdk-foot">
        <span>
          <Kbd keys={["↑", "↓"]} /> 选择
        </span>
        <span>
          <Kbd keys={["enter"]} /> 打开
        </span>
        <span>
          <Kbd keys={["esc"]} /> 关闭
        </span>
      </div>
    </Modal>
  );
}
