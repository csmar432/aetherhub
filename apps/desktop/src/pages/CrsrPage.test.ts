import { describe, expect, it } from "vitest";
import { crsrOutcomeText, STEP_LABEL } from "./CrsrPage";
import { isGrokBuildRewrittenAgentsVersion, patchRunTitle } from "./patchUi";
import type { CrsrOutcome, CrsrStatus } from "../ipc/types";

const outcome = (over: Partial<CrsrOutcome> = {}): CrsrOutcome => ({
  operation: "install",
  wrote: true,
  filesWritten: 2,
  backupId: "b1",
  cursorRelaunched: true,
  status: {} as CrsrStatus,
  ...over,
});

describe("CRSR page copy", () => {
  it("labels every install step", () => {
    expect(STEP_LABEL.preflight).toContain("预检");
    expect(STEP_LABEL.quit_cursor).toContain("退出");
    expect(STEP_LABEL.write).toContain("写入");
    expect(STEP_LABEL.done).toBe("完成");
  });

  it("titles a successful install as done, never as aborted", () => {
    // 回归：进度框原来只认 busy，装成功后标题写成「已中止」。
    expect(patchRunTitle("install", "ok")).toBe("安装完成");
    expect(patchRunTitle("install", "ok")).not.toContain("中止");
    expect(patchRunTitle("install", "failed")).toBe("安装失败");
    expect(patchRunTitle("uninstall", "running")).toBe("正在卸载…");
  });
});

describe("crsrOutcomeText", () => {
  it("says nothing was touched when the files were already in place", () => {
    expect(crsrOutcomeText(outcome({ wrote: false, cursorRelaunched: false }), false)).toContain("没有被改动");
  });

  it("points to the account picker right after an install with no account chosen", () => {
    expect(crsrOutcomeText(outcome(), true)).toContain("用作 CRSR 通道");
    expect(crsrOutcomeText(outcome(), false)).toContain("已重启 Cursor");
    expect(crsrOutcomeText(outcome({ cursorRelaunched: false }), false)).toContain("下次启动");
  });

  it("identifies Grok Build 3.32+ versions with rewritten Agents Window", () => {
    expect(isGrokBuildRewrittenAgentsVersion("3.31.9")).toBe(false);
    expect(isGrokBuildRewrittenAgentsVersion("3.27.22")).toBe(false);
    expect(isGrokBuildRewrittenAgentsVersion("3.32.10")).toBe(true);
    expect(isGrokBuildRewrittenAgentsVersion("3.32.24")).toBe(true);
    expect(isGrokBuildRewrittenAgentsVersion("4.0.0")).toBe(true);
    expect(isGrokBuildRewrittenAgentsVersion(null)).toBe(false);
  });
});
