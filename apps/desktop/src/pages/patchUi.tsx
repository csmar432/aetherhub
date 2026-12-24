/**
 * CRSR 本机补丁共用的进度框与文案工具。
 */
import { errorText, isAppError } from "../ipc/api";
import type { CrsrProgress } from "../ipc/types";
import { Banner, Modal, Spinner } from "../ui/primitives";

export const PATCH_STEP_LABEL: Record<CrsrProgress["step"], string> = {
  preflight: "预检版本与锚点",
  backup: "备份改动前的文件",
  quit_cursor: "退出 Cursor",
  write: "写入补丁",
  verify: "校验完整性",
  launch: "启动 Cursor",
  done: "完成",
};

/**
 * 补丁动作类型。进度框标题、确认框、结束时的 toast 都按它取词，
 * 三处说法一致：成功就是「安装完成」，不会因为进度框只认 busy 而写成「已中止」。
 */
export type PatchOp = "install" | "reinstall" | "rebuild" | "uninstall" | "restore";

export const PATCH_OP_VERB: Record<PatchOp, string> = {
  install: "安装",
  reinstall: "重新安装",
  rebuild: "卸载并重装",
  uninstall: "卸载",
  restore: "还原",
};

export type PatchPhase = "running" | "ok" | "failed";

/** 一次动作的全过程：进行中 → 成功 / 失败。`summary` 是成功后留在进度框里的那句结论。 */
export interface PatchRun {
  op: PatchOp;
  phase: PatchPhase;
  error?: unknown;
  summary?: string;
}

export function patchRunTitle(op: PatchOp, phase: PatchPhase): string {
  const verb = PATCH_OP_VERB[op];
  if (phase === "running") return `正在${verb}…`;
  return phase === "ok" ? `${verb}完成` : `${verb}失败`;
}

/** 本机补丁动手前那句确认正文：会对 Cursor 做什么、有没有退路。 */
export function localPatchWarning(relaunch: boolean): string {
  return relaunch
    ? "会退出并重启 Cursor，改动前自动备份。"
    : "会退出 Cursor，改动前自动备份；完成后不自动重启。";
}

/** 3.32 起（Grok Build 品牌更名节点）官方从零重写了独立 Agents Window，补丁锚点需重新核验。 */
export function isGrokBuildRewrittenAgentsVersion(version?: string | null): boolean {
  if (!version) return false;
  const m = /^(\d+)\.(\d+)/.exec(version.trim());
  if (!m) return false;
  const major = Number(m[1]);
  const minor = Number(m[2]);
  return major > 3 || (major === 3 && minor >= 32);
}

/** 结束时那条 toast 的标题。`scope` 如「CRSR 补丁」。 */
export function patchToastTitle(scope: string, op: PatchOp, wrote: boolean): string {
  if (op === "restore") return wrote ? "已写回这份备份" : "文件已经是备份里的样子";
  return wrote ? `${scope}${PATCH_OP_VERB[op]}完成` : `${scope}已是目标状态，没有改动`;
}

/**
 * 装 / 卸 / 还原的进度框。
 *
 * - 进行中关不掉：× 藏起来，Esc 和点遮罩不理会——关掉了后面的进度事件就没处显示，
 *   用户会以为卡住了再点一次。
 * - 失败时最后一步画 ✕：步骤是开始做时发出来的，最后一条正是断掉的那一步。
 * - 结束后标题跟着结果走（「安装完成」/「安装失败」），结论留在框里，等用户自己关。
 */
export function PatchProgressModal({
  title,
  subtitle,
  steps,
  phase,
  error,
  summary,
  onClose,
}: {
  title: string;
  subtitle?: string;
  steps: CrsrProgress[];
  phase: PatchPhase;
  error?: unknown;
  summary?: string;
  onClose: () => void;
}) {
  const running = phase === "running";
  const failed = phase === "failed";
  return (
    <Modal
      title={title}
      subtitle={running ? subtitle : undefined}
      onClose={onClose}
      closable={!running}
      compact
      footer={
        <button type="button" className="btn" disabled={running} onClick={onClose}>
          {running ? "进行中…" : "关闭"}
        </button>
      }
    >
      <div className="steps">
        {steps.map((s, i) => {
          const last = i === steps.length - 1;
          const broke = last && failed;
          return (
            <div key={`${s.step}-${i}`} className={`step${broke ? " is-failed" : ""}`}>
              <span className="step-dot">{last && running ? <Spinner /> : broke ? "✕" : "✓"}</span>
              <span>{PATCH_STEP_LABEL[s.step]}</span>
              {s.detail ? <span className="faint tiny">{s.detail}</span> : null}
            </div>
          );
        })}
        {running && steps.length === 0 ? (
          <div className="step is-pending">
            <span className="step-dot">
              <Spinner />
            </span>
            <span>准备中…</span>
          </div>
        ) : null}
      </div>
      {failed && error != null ? (
        <div style={{ marginTop: 14 }}>
          <Banner
            tone="bad"
            title={isAppError(error) ? error.message : errorText(error)}
            hint={isAppError(error) ? error.hint : undefined}
          />
        </div>
      ) : null}
      {phase === "ok" && summary ? <p className="cx-run-sum">{summary}</p> : null}
    </Modal>
  );
}
