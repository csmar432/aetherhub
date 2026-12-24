/**
 * Cursor API 注入（CRSR 计费补丁）页。
 *
 * 只把请求的 Bearer 换成某个账号 `crsr_` API Key 兑出来的票据，协议、路由、client-type
 * 一个字节不动，走的是 Cursor 的 API 计费口径；随时可一键卸载并按备份逐字节回退。
 */
import type { CrsrStatus } from "../ipc/types";
import { go, type PanelMode, type Route } from "../shell/nav";
import { CrsrPage } from "./CrsrPage";
import "./cursor.css";

export function installedMode(c: CrsrStatus | null): PanelMode | null {
  if (!c) return null;
  return c.installed ? "crsr" : "native";
}

export function CursorPanelPage({
  onGo,
  embedded = false,
}: {
  route?: Route;
  onGo: (r: Route) => void;
  embedded?: boolean;
}) {
  return (
    <div className="cx">
      <div className={embedded ? "section-head" : "page-head"} style={embedded ? { marginTop: 0 } : undefined}>
        <div className="page-title-line">
          {embedded ? <h2>API 注入（CRSR 计费补丁）</h2> : <h1>API 注入（CRSR 计费补丁）</h1>}
          <span className="page-title-meta">针对 Cursor 账号的独立凭证注入与一键无损回退</span>
        </div>
      </div>

      {/* 换模型不归这一页管：一句话指路，不画成横幅。 */}
      <p className="cx-lead">
        <span>想让 Cursor 用其他通道的模型，到「接入 · Cursor IDE」</span>
        <button
          type="button"
          className="btn btn-sm btn-quiet"
          onClick={() => onGo(go("connect", { client: "cursor" }))}
        >
          去接入
        </button>
      </p>

      <div style={{ marginTop: 20 }}>
        <CrsrPage embedded onGo={onGo} />
      </div>
    </div>
  );
}
