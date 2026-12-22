import { useCallback, useEffect, useState } from "react";
import { app } from "./ipc/api";
import type { AppStatus } from "./ipc/types";
import { AccountsPage } from "./pages/AccountsPage";
import { ConnectPage } from "./pages/ConnectPage";
import { ModelsPage } from "./pages/ModelsPage";
import { OverviewPage } from "./pages/OverviewPage";
import { PlaygroundPage } from "./pages/PlaygroundPage";
import { CursorPanelPage } from "./pages/CursorPanelPage";
import { ChannelsPage } from "./pages/ChannelsPage";
import { PreflightModal } from "./pages/settings/PreflightModal";
import { getCachedAppStatus, setCachedAppStatus, SettingsPage } from "./pages/SettingsPage";
import { SwitcherPage } from "./pages/SwitcherPage";
import { go, NAV_GROUPS, navOwns, parseRoute, routeHash, sectionMeta, type Route } from "./shell/nav";
import { ShellIcon } from "./shell/ShellIcon";
import { installGroupArrows } from "./ui/a11y";
import { ConfirmHost } from "./ui/confirm";
import { IS_WEB_ADMIN } from "./ui/platform";
import { Kbd } from "./ui/kbd";
import { Icon } from "./ui/primitives";
import { ToastHost } from "./ui/toast";
import { UpdateNotice } from "./UpdateNotice";
import { GatewayPod } from "./shell/GatewayPod";
import { LiveActivityDrawer } from "./shell/LiveActivityDrawer";
import { CommandPalette } from "./shell/CommandPalette";
import { Mark } from "./ui/Mark";

export function App() {
  return <Shell />;
}

/**
 * 路由存在 `location.hash` 里（`#connect?model=…`）。
 *
 * 不引路由库：十几个一级页、少量带参数，一个 hash 就够。放进 hash 的好处是刷新 / 重开
 * 回到原处，预览脚手架也能用同一个地址直达某一页。
 */
function useRoute(): [Route, (r: Route) => void] {
  const [route, setRoute] = useState<Route>(() => parseRoute(window.location.hash));
  useEffect(() => {
    const onHash = () => setRoute(parseRoute(window.location.hash));
    window.addEventListener("hashchange", onHash);
    return () => window.removeEventListener("hashchange", onHash);
  }, []);
  const navigate = useCallback((r: Route) => {
    const hash = routeHash(r);
    if (window.location.hash !== hash) window.location.hash = hash;
    else setRoute(r);
  }, []);
  return [route, navigate];
}

function Shell() {
  const [route, navigate] = useRoute();
  const [status, setStatus] = useState<AppStatus | null>(() => getCachedAppStatus());
  const [isMobile, setIsMobile] = useState(() => window.matchMedia("(max-width: 768px)").matches);
  useEffect(() => {
    const media = window.matchMedia("(max-width: 768px)");
    const sync = () => setIsMobile(media.matches);
    media.addEventListener("change", sync);
    sync();
    return () => media.removeEventListener("change", sync);
  }, []);
  const [activityOpen, setActivityOpen] = useState(() => {
    return typeof window !== "undefined" && new URLSearchParams(window.location.search).get("drawer") === "activity";
  });
  const [cmdOpen, setCmdOpen] = useState(() => {
    return typeof window !== "undefined" && new URLSearchParams(window.location.search).get("cmd") === "1";
  });

  useEffect(() => {
    let active = true;
    void app.status().then((s) => {
      if (active) {
        setCachedAppStatus(s);
        setStatus(s);
      }
    }).catch(() => {
      // 短暂读取失败时沿用上次确认的状态。
    });
    return () => { active = false; };
  }, [route.section]);

  // 页签、状态胶囊、分段控件：← / → 在组内走。
  useEffect(() => installGroupArrows(), []);

  // 全局 ⌘K / Ctrl+K 唤出快捷搜索
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "k") {
        e.preventDefault();
        setCmdOpen((v) => !v);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, []);

  // 只有桌面模式下「Cursor 都找不到」才在导航上挂红点；无头服务端本来就不装 Cursor。
  const isServer = IS_WEB_ADMIN || status?.runtimeMode === "server";
  const broken = !isServer && status != null && !status.cursor.dbPresent;
  const settings = sectionMeta("settings");

  return (
    <div className={`shell${isMobile ? " is-mobile" : ""}`}>
      <div className="drag-region" data-tauri-drag-region />

      {isMobile ? (
        <header className="mobile-header">
          <button type="button" className="mobile-header-brand" aria-label="返回概览" onClick={() => navigate(go("overview"))}>
            <Mark size={19} />
            <span className="mobile-header-title">AetherHub</span>
          </button>
          <nav className="mobile-header-nav" aria-label="主导航">
            {[...NAV_GROUPS.flatMap((group) => group.items), settings.id].map((id) => {
              const current = navOwns(id, route.section);
              return (
                <button
                  key={id}
                  type="button"
                  aria-current={current ? "page" : undefined}
                  className={`mobile-nav-btn${current ? " is-active" : ""}`}
                  onClick={() => navigate(go(id))}
                >
                  {sectionMeta(id).label}
                </button>
              );
            })}
            <button
              type="button"
              className="mobile-nav-btn mobile-search"
              aria-label="快速导航"
              onClick={() => setCmdOpen(true)}
            >
              <Icon name="search" size={16} />
            </button>
          </nav>
        </header>
      ) : (
        <nav className="sidebar" aria-label="主导航" data-tauri-drag-region>
          {/* 顶部自适应呼吸与拖拽带（macOS 留出红绿灯位，全屏/Win 自动收敛） */}
          <div className="sidebar-head" data-tauri-drag-region />

          <button
            type="button"
            className="sidebar-search"
            onClick={() => setCmdOpen(true)}
            aria-label="搜索页面、通道或模型 (⌘K)"
          >
            <Icon name="search" size={13} />
            <span className="sidebar-search-label">搜索或跳转…</span>
            <Kbd keys={["mod", "K"]} />
          </button>

          <div className="nav-scroll">
            {NAV_GROUPS.map((g) => (
              <div key={g.id} className="nav-group">
                {g.label ? <div className="nav-label">{g.label}</div> : null}
                {g.items.map((id) => {
                  const s = sectionMeta(id);
                  return (
                    <button
                      key={id}
                      type="button"
                      className="nav-item"
                      aria-current={navOwns(id, route.section) ? "page" : undefined}
                      onClick={() => navigate(go(id))}
                    >
                      <ShellIcon name={s.icon} className="nav-icon" />
                      <span>{s.label}</span>
                    </button>
                  );
                })}
              </div>
            ))}
          </div>

          <div className="nav-spacer" />

          {/* 全局常驻：本地网关（开关、设置）+ 实时请求流入口 */}
          <GatewayPod onGo={navigate} onOpenActivity={() => setActivityOpen(true)} />

          <button
            type="button"
            className="nav-item"
            aria-current={route.section === "settings" ? "page" : undefined}
            onClick={() => navigate(go("settings"))}
          >
            <Icon name={settings.icon} className="nav-icon" />
            <span>{settings.label}</span>
            {broken ? <span className="nav-badge" title="有需要处理的问题" /> : null}
          </button>
        </nav>
      )}

      {/* 主视图画布（直接拉满到顶） */}
      <div className="workspace-container">
        <main className={`main${route.section === "playground" ? " main-flush" : ""}`}>
          {route.section === "overview" ? <OverviewPage onGo={navigate} cursorMissing={broken} /> : null}
          {route.section === "channels" ? <ChannelsPage route={route} onGo={navigate} /> : null}
          {route.section === "models" ? <ModelsPage route={route} onGo={navigate} /> : null}
          {route.section === "playground" ? <PlaygroundPage route={route} onGo={navigate} /> : null}
          {route.section === "connect" ? <ConnectPage route={route} onGo={navigate} /> : null}
          {route.section === "gateway" ? <OverviewPage onGo={navigate} cursorMissing={broken} /> : null}
          {route.section === "accounts" ? <AccountsPage route={route} onGo={navigate} /> : null}
          {route.section === "switcher" ? <SwitcherPage route={route} onGo={navigate} /> : null}
          {route.section === "panel" ? <CursorPanelPage route={route} onGo={navigate} /> : null}
          {route.section === "settings" ? <SettingsPage route={route} onGo={navigate} /> : null}
        </main>
      </div>

      {/* 实时请求流抽屉 */}
      <LiveActivityDrawer open={activityOpen} onClose={() => setActivityOpen(false)} />

      {/* 全局 ⌘K 快速导航 */}
      <CommandPalette open={cmdOpen} onClose={() => setCmdOpen(false)} onGo={navigate} onOpenActivity={() => setActivityOpen(true)} />

      {/* 首次启动把会弹系统窗的权限一次问完（仅桌面端） */}
      {!isServer ? <PreflightModal /> : null}
      {!isServer ? <UpdateNotice /> : null}
      {/* 所有「确认？」都从这里弹 */}
      <ConfirmHost />
      {/* 所有「做完了 / 没做成」的一句话反馈 */}
      <ToastHost />
    </div>
  );
}
