/**
 * 首启预检：点遮罩、按 Esc 只关这一次；只有「以后再说」「开始使用」才落库。
 */
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { PermReport } from "../../ipc/types";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const api = vi.hoisted(() => ({
  report: null as PermReport | null,
  check: vi.fn(),
  request: vi.fn(),
  markPreflight: vi.fn(),
  openSettings: vi.fn(),
}));

vi.mock("../../ipc/api", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../ipc/api")>()),
  perms: {
    check: api.check,
    request: api.request,
    markPreflight: api.markPreflight,
    openSettings: api.openSettings,
  },
}));

import { PreflightModal } from "./PreflightModal";

function pendingReport(status: "unknown" | "denied" = "unknown"): PermReport {
  return {
    platform: "macos",
    preflightDone: false,
    items: [
      { id: "cursor_data", title: "写入 Cursor 登录态", usedBy: "切号", status: "ok", detail: null, canRequest: true, settingsUrl: null, required: true },
      {
        id: "cursor_app",
        title: "修改 Cursor 安装",
        usedBy: "CRSR 补丁",
        status,
        detail: status === "denied" ? "在系统设置 → 隐私与安全性 → App 管理 里允许 AetherHub。" : "还没申请过。",
        canRequest: true,
        settingsUrl: "x-apple.systempreferences:com.apple.preference.security?Privacy_AppBundles",
        required: false,
      },
    ],
  };
}

let root: Root | null = null;
let host: HTMLDivElement | null = null;

beforeEach(() => {
  api.check.mockImplementation(async () => api.report);
  api.request.mockImplementation(async () => api.report);
  api.markPreflight.mockReset().mockResolvedValue(undefined);
  api.openSettings.mockResolvedValue(undefined);
});

afterEach(async () => {
  await act(async () => root?.unmount());
  host?.remove();
  root = null;
  host = null;
});

async function mount() {
  host = document.createElement("div");
  document.body.append(host);
  const rt = createRoot(host);
  root = rt;
  await act(async () => rt.render(<PreflightModal />));
  await act(async () => {});
}

const modal = () => document.querySelector(".modal");
const button = (label: string) => [...document.querySelectorAll<HTMLButtonElement>(".modal button")].find((b) => b.textContent?.trim() === label);

describe("PreflightModal", () => {
  it("按 Esc 只关这一次，不标记完成", async () => {
    api.report = pendingReport();
    await mount();
    expect(modal()).not.toBeNull();
    await act(async () => {
      window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
    });
    expect(modal()).toBeNull();
    expect(api.markPreflight).not.toHaveBeenCalled();
  });

  it("点遮罩只关这一次，不标记完成", async () => {
    api.report = pendingReport();
    await mount();
    const overlay = document.querySelector(".overlay")!;
    await act(async () => {
      overlay.dispatchEvent(new MouseEvent("mousedown", { bubbles: true }));
    });
    expect(modal()).toBeNull();
    expect(api.markPreflight).not.toHaveBeenCalled();
  });

  it("「以后再说」才标记完成", async () => {
    api.report = pendingReport();
    await mount();
    await act(async () => button("以后再说")!.click());
    expect(modal()).toBeNull();
    expect(api.markPreflight).toHaveBeenCalledTimes(1);
  });

  it("被拒时同一时刻只有一枚主键：给那一行的「打开系统设置」", async () => {
    api.report = pendingReport("denied");
    await mount();
    const primaries = [...document.querySelectorAll(".modal .btn-primary")];
    expect(primaries.length).toBe(1);
    expect(primaries[0]!.textContent).toContain("打开系统设置");
    // 页脚的申请键还在，只是退成了普通键。
    expect(button("一次申请")?.classList.contains("btn-primary")).toBe(false);
  });

  it("没被拒时主键是页脚的「一次申请」", async () => {
    api.report = pendingReport();
    await mount();
    const primaries = [...document.querySelectorAll(".modal .btn-primary")];
    expect(primaries.map((b) => b.textContent?.trim())).toEqual(["一次申请"]);
  });
});
