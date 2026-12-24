import { describe, expect, it } from "vitest";
import { installedMode } from "./CursorPanelPage";
import type { CrsrStatus } from "../ipc/types";

const crsr = (over: Partial<CrsrStatus> = {}): CrsrStatus =>
  ({ installed: false, complete: false, ...over }) as CrsrStatus;

describe("installedMode", () => {
  it("is unknown until CRSR status is loaded", () => {
    expect(installedMode(null)).toBeNull();
  });

  it("reports crsr when installed and native otherwise", () => {
    expect(installedMode(crsr())).toBe("native");
    expect(installedMode(crsr({ installed: true }))).toBe("crsr");
  });
});
