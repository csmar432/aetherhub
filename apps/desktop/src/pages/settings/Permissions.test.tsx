/**
 * 权限清单：被拒那一行的动作、细节副行、整屏只有一枚主键。
 */
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, describe, expect, it } from "vitest";
import type { PermItem, PermReport } from "../../ipc/types";
import { leadDenied, PermissionList } from "./Permissions";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

let root: Root | null = null;
let host: HTMLDivElement | null = null;

afterEach(() => {
  act(() => root?.unmount());
  host?.remove();
  root = null;
  host = null;
});

const URL_APPS = "x-apple.systempreferences:com.apple.preference.security?Privacy_AppBundles";
const URL_AUTO = "x-apple.systempreferences:com.apple.preference.security?Privacy_Automation";

function item(p: Partial<PermItem> & Pick<PermItem, "id" | "status">): PermItem {
  return { title: p.id, usedBy: "切号", detail: null, canRequest: true, settingsUrl: null, required: false, ...p };
}

function report(items: PermItem[]): PermReport {
  return { platform: "macos", preflightDone: true, items };
}

const DENIED_HINT = "在系统设置 → 隐私与安全性 → App 管理 里允许 AetherHub。";

const sample = report([
  item({ id: "cursor_data", status: "ok", detail: "/Users/me/Library/Application Support/Cursor/User/globalStorage/state.vscdb", required: true }),
  item({ id: "cursor_app", status: "denied", detail: DENIED_HINT, settingsUrl: URL_APPS }),
  item({ id: "cursor_automation", status: "denied", detail: "在系统设置 → 隐私与安全性 → 自动化 里允许。", settingsUrl: URL_AUTO }),
]);

function render(r: PermReport, lead: string | null) {
  host = document.createElement("div");
  document.body.append(host);
  const rt = createRoot(host);
  root = rt;
  act(() => rt.render(<PermissionList report={r} busy={null} error={null} lead={lead} onRequest={() => {}} onOpenSettings={() => {}} />));
  return host;
}

function rows(el: HTMLElement) {
  return [...el.querySelectorAll<HTMLElement>(".opt")];
}

function labels(row: HTMLElement) {
  return [...row.querySelectorAll("button")].map((b) => b.textContent?.trim());
}

describe("leadDenied", () => {
  it("挑第一项被拒且能跳系统设置的", () => {
    expect(leadDenied(sample)).toBe("cursor_app");
    expect(leadDenied(report([item({ id: "a", status: "denied" }), item({ id: "b", status: "denied", settingsUrl: URL_AUTO })]))).toBe("b");
    expect(leadDenied(report([item({ id: "a", status: "unknown", settingsUrl: URL_AUTO })]))).toBeNull();
    expect(leadDenied(null)).toBeNull();
  });
});

describe("PermissionList", () => {
  it("被拒那一行给「重新申请」+「打开系统设置」，不叫「重新检测」", () => {
    const el = render(sample, leadDenied(sample));
    const denied = rows(el)[1]!;
    expect(labels(denied)).toEqual(["重新申请", "打开系统设置"]);
    expect(el.textContent).not.toContain("重新检测");
  });

  it("细节作为副行直接显示，被拒那句整句摆出来，不靠悬停", () => {
    const el = render(sample, leadDenied(sample));
    const detail = rows(el)[1]!.querySelector(".perm-detail")!;
    expect(detail.textContent).toBe(DENIED_HINT);
    expect(detail.classList.contains("is-wrap")).toBe(true);
    expect(detail.getAttribute("title")).toBeNull();
    // 已允许那行的路径也摆着，截断时悬停看全文。
    expect(rows(el)[0]!.querySelector(".perm-detail")?.textContent).toContain("state.vscdb");
  });

  it("一行最多一枚主键，整张清单也只有 lead 那一行有", () => {
    const el = render(sample, leadDenied(sample));
    for (const row of rows(el)) expect(row.querySelectorAll(".btn-primary").length).toBeLessThanOrEqual(1);
    const primaries = [...el.querySelectorAll(".btn-primary")];
    expect(primaries.length).toBe(1);
    expect(primaries[0]!.textContent).toContain("打开系统设置");
    expect(rows(el)[1]!.contains(primaries[0]!)).toBe(true);
  });

  it("没有 lead 时行内不出主键（主键归标题栏 / 页脚）", () => {
    const el = render(sample, null);
    expect(el.querySelectorAll(".btn-primary").length).toBe(0);
  });
});
