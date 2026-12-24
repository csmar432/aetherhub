/**
 * CRSR 页 —— 给本机 Cursor 打独立鉴权补丁。
 *
 * 装补丁是一次性的机制；用哪个号在账号抽屉里点「用作 CRSR 通道」，不必重装。
 * 装 / 卸 / 还原都会退出 Cursor，所以动手前先确认。
 */
import { useCallback, useEffect, useState } from "react";
import { accounts as accountsApi, crsr, onCrsrProgress } from "../ipc/api";
import type { Account, CrsrBackup, CrsrOutcome, CrsrProgress, CrsrStatus } from "../ipc/types";
import { gatewayChanged } from "../relay/gatewayBus";
import { go, type Route } from "../shell/nav";
import { Banner, Empty, ErrorNote, Icon, Modal, Spinner, Switch } from "../ui/primitives";
import { shownEmail, useEmailMask } from "../ui/privacy";
import { Select } from "../ui/Select";
import { confirm } from "../ui/confirm";
import { toast } from "../ui/toast";
import { timeAgo, timeUntil } from "../ui/format";
import {
  isGrokBuildRewrittenAgentsVersion,
  localPatchWarning,
  PATCH_OP_VERB,
  PatchProgressModal,
  patchRunTitle,
  patchToastTitle,
  type PatchOp,
  type PatchRun,
} from "./patchUi";

export const STEP_LABEL: Record<CrsrProgress["step"], string> = {
  preflight: "预检版本与锚点",
  backup: "备份改动前的文件",
  quit_cursor: "退出 Cursor",
  write: "写入补丁",
  verify: "校验完整性",
  launch: "启动 Cursor",
  done: "完成",
};

/** 成功后留在进度框里的那句结论。`needsAccount`：补丁装好了、还没选号。 */
export function crsrOutcomeText(o: CrsrOutcome, needsAccount: boolean): string {
  if (!o.wrote) {
    return `已经是目标状态，Cursor 没有被改动。${o.cursorRelaunched ? "已重启 Cursor。" : ""}`;
  }
  const next =
    o.operation === "install" && needsAccount
      ? "到账号里点「用作 CRSR 通道」，下一发就走那个号，不必重装。"
      : o.cursorRelaunched
        ? "已重启 Cursor，让它重新加载补丁。"
        : "下次启动 Cursor 才会用上这份补丁。";
  return `写了 ${o.filesWritten} 个文件。${next}`;
}

/**
 * `embedded`：作为「计费补丁」页的一档渲染时，标题降一级——页头由外层给。
 */
export function CrsrPage({
  onGo,
  embedded = false,
  onStatusChange,
}: {
  onGo: (r: Route) => void;
  embedded?: boolean;
  onStatusChange?: () => void;
}) {
  const [masked] = useEmailMask();
  const [status, setStatus] = useState<CrsrStatus | null>(null);
  const [backups, setBackups] = useState<CrsrBackup[]>([]);
  const [accountList, setAccountList] = useState<Account[]>([]);
  const [selectedAcctId, setSelectedAcctId] = useState<string>("");
  const [switchingAcct, setSwitchingAcct] = useState(false);
  const [error, setError] = useState<unknown>(null);
  const [busy, setBusy] = useState(false);
  const [progress, setProgress] = useState<CrsrProgress[]>([]);
  const [task, setTask] = useState<PatchRun | null>(null);
  const [showBackups, setShowBackups] = useState(false);
  const [relaunch, setRelaunch] = useState(true);

  const reload = useCallback(async () => {
    setError(null);
    const results = await Promise.allSettled([
      crsr.status().then((st) => {
        setStatus(st);
        if (st.credential?.accountId) {
          setSelectedAcctId(st.credential.accountId);
        }
      }),
      crsr.backups().then(setBackups),
      accountsApi.list().then((list) => {
        const usable = list.filter((a) => !a.archivedAt && (a.hasApiKey || a.hasAccess || a.hasRefresh));
        setAccountList(usable);
        setSelectedAcctId((prev) => prev || usable.find((a) => a.hasApiKey)?.id || usable[0]?.id || "");
      }),
    ]);
    for (const result of results) {
      if (result.status === "rejected") {
        setError(result.reason);
        break;
      }
    }
  }, []);

  async function applyAccountSwitch() {
    if (!selectedAcctId) return;
    setSwitchingAcct(true);
    setError(null);
    try {
      await crsr.mintForAccount(selectedAcctId);
      toast.ok("CRSR 通道账号已切换（下一条请求直接生效，无需重打补丁）");
      await reload();
      onStatusChange?.();
    } catch (e) {
      toast.error("切换 CRSR 账号失败", { detail: e });
      setError(e);
    } finally {
      setSwitchingAcct(false);
    }
  }

  async function clearCrsrCred() {
    setSwitchingAcct(true);
    setError(null);
    try {
      await crsr.clearCredential();
      toast.ok("已清除本地 CRSR 凭证");
      gatewayChanged();
      await reload();
      onStatusChange?.();
    } catch (e) {
      toast.error("清除凭证失败", { detail: e });
      setError(e);
    } finally {
      setSwitchingAcct(false);
    }
  }

  useEffect(() => {
    void reload();
  }, [reload]);

  useEffect(() => {
    const off = onCrsrProgress((p) => setProgress((prev) => [...prev, p]));
    return () => {
      void off.then((f) => f());
    };
  }, []);

  /** 跑一次装 / 卸 / 还原。进度框开着直到用户关；结论留在框里，结束时再补一条 toast。 */
  async function run(op: PatchOp, action: () => Promise<CrsrOutcome>) {
    setBusy(true);
    setError(null);
    setProgress([]);
    setTask({ op, phase: "running" });
    try {
      const o = await action();
      setStatus(o.status);
      const pending = o.status.complete && !o.status.credential;
      setTask({ op, phase: "ok", summary: crsrOutcomeText(o, pending) });
      toast.ok(patchToastTitle("CRSR 补丁", op, o.wrote));
      if (op === "uninstall" || op === "restore") gatewayChanged();
      crsr.backups().then(setBackups, setError);
      onStatusChange?.();
    } catch (e) {
      setTask({ op, phase: "failed", error: e });
      toast.error(`CRSR 补丁${PATCH_OP_VERB[op]}失败`, { detail: e });
    } finally {
      setBusy(false);
    }
  }

  /** 会退出 Cursor 的动作先确认一次（危险操作：焦点默认落在「取消」）。 */
  async function guarded(op: PatchOp, action: () => Promise<CrsrOutcome>) {
    const ok = await confirm(localPatchWarning(relaunch), {
      title: `${PATCH_OP_VERB[op]} CRSR 补丁？`,
      okLabel: PATCH_OP_VERB[op],
      danger: true,
    });
    if (ok) await run(op, action);
  }

  async function restoreBackup(b: CrsrBackup) {
    const ok = await confirm(`把「${b.operation}」之前的原始文件写回。${localPatchWarning(relaunch)}`, {
      title: "还原原始文件？",
      okLabel: relaunch ? "还原并重启" : "还原",
      danger: true,
    });
    if (!ok) return;
    setShowBackups(false);
    await run("restore", () => crsr.restoreBackup(b.id, relaunch));
  }

  async function removeBackup(b: CrsrBackup) {
    const ok = await confirm("删掉后就不能再用它还原。", {
      title: "删除这份备份？",
      okLabel: "删除",
      danger: true,
    });
    if (!ok) return;
    try {
      await crsr.removeBackup(b.id);
      toast.ok("已删除备份");
    } catch (e) {
      toast.error("删除备份失败", { detail: e });
    }
    crsr.backups().then(setBackups, setError);
  }

  const canInstall = !!status && status.versionSupported && !status.sandConflict && !busy;
  const canUninstall = !!status && status.installed && !busy;
  const needsAccount = !!status?.complete && !status.credential;

  return (
    <div>
      <div className={embedded ? "section-head" : "page-head"} style={embedded ? { marginTop: 0 } : undefined}>
        {embedded ? <h2>CRSR 通道</h2> : <h1>CRSR 通道</h1>}
        <div className="row" style={{ flexWrap: "wrap", justifyContent: "flex-end" }}>
          {backups.length > 0 ? (
            <button type="button" className="btn btn-sm" onClick={() => setShowBackups(true)}>
              <Icon name="archive" size={13} />
              备份 {backups.length}
            </button>
          ) : null}
          <button
            type="button"
            className="btn btn-sm btn-icon btn-soft"
            onClick={() => void reload()}
            disabled={busy}
            aria-label="刷新"
          >
            <Icon name="refresh" size={13} />
          </button>
        </div>
      </div>

      <ErrorNote error={error} onRetry={() => void reload()} />

      {!status ? (
        <div className="skeleton" style={{ height: 96 }} />
      ) : (
        <>
          <StatusCard status={status} />

          {!status.versionSupported ? (
            <div style={{ marginTop: 12 }}>
              <Banner
                tone="warn"
                title={`当前 ${isGrokBuildRewrittenAgentsVersion(status.cursorVersion) ? "Grok Build" : "Cursor"} ${status.cursorVersion ?? "未知"}，补丁只适配 ${status.supportedVersion}。`}
                hint={
                  isGrokBuildRewrittenAgentsVersion(status.cursorVersion)
                    ? "3.32 起官方重写了独立 Agents Window，补丁锚点需重新核验，当前应用不会被改动；如需零补丁走本机网关，可直接使用网关的直连接管（--test-backend-url）。"
                    : "等待适配即可，Cursor 不会被改动。"
                }
              />
            </div>
          ) : null}

          {status.sandConflict ? (
            <div style={{ marginTop: 12 }}>
              <Banner
                tone="bad"
                title={status.sandConflict}
                hint="盘上检测到旧版补丁残留，请先清理或重新安装原版 Cursor 后再安装 CRSR 补丁。"
              />
            </div>
          ) : null}

          {needsAccount ? (
            <div style={{ marginTop: 12 }}>
              <Banner
                tone="warn"
                title="补丁已装，还没选号。"
                hint="到账号抽屉凭证页，对一份有 crsr_ API Key 的号点「用作 CRSR 通道」。不必重装。"
              />
            </div>
          ) : null}

          <div style={{ marginTop: 12 }}>
            <Banner
              tone="info"
              title="满速隔离模式：仅接管推理与 Agent 请求，不干扰配置/会员/Shell 审批"
              hint="ServerConfigService、DashboardService 与 Shell 前置审批保持原生直连（39–51 ms），不触发 120 秒超时；随时可一键卸载并还原原版文件。"
            />
          </div>

          <CurrentAccount status={status} onGoAccounts={() => onGo(go("accounts"))} />

          {accountList.length > 0 ? (
            <div className="panel" style={{ marginTop: 12, padding: "12px 14px" }}>
              <div className="row" style={{ gap: 8, flexWrap: "wrap", alignItems: "center" }}>
                <span className="muted" style={{ fontSize: 12 }}>快速切换 API Key / 账号：</span>
                <div style={{ flex: "1 1 240px", minWidth: 0 }}>
                  <Select<string>
                    value={selectedAcctId}
                    onChange={setSelectedAcctId}
                    label="选择 CRSR 通道账号"
                    size="sm"
                    searchable
                    disabled={switchingAcct || busy}
                    options={accountList.map((a) => ({
                      value: a.id,
                      label: shownEmail(a.email, masked),
                      text: `${a.email} ${a.membership ?? "free"}`,
                      meta: `${a.membership ?? "free"} · ${a.hasApiKey ? "crsr_ Key" : "session"}`,
                    }))}
                  />
                </div>
                <button
                  type="button"
                  className="btn btn-sm btn-primary"
                  disabled={!selectedAcctId || switchingAcct || busy}
                  onClick={() => void applyAccountSwitch()}
                >
                  {switchingAcct ? <Spinner /> : null}
                  立即切换
                </button>
                {status.credential ? (
                  <button
                    type="button"
                    className="btn btn-sm"
                    disabled={switchingAcct || busy}
                    onClick={() => void clearCrsrCred()}
                  >
                    清除凭证
                  </button>
                ) : null}
              </div>
            </div>
          ) : null}

          <div className="cx-acts">
            <label className="cx-inline-set">
              <Switch checked={relaunch} disabled={busy} onChange={setRelaunch} label="写完重启 Cursor" />
              写完重启 Cursor
            </label>
            {canUninstall ? (
              <button
                type="button"
                className="btn btn-danger"
                disabled={busy}
                onClick={() =>
                  void guarded("uninstall", async () => {
                    const out = await crsr.uninstall(relaunch);
                    try {
                      await crsr.clearCredential();
                    } catch {
                      // 清除凭证失败不影响原版文件已成功还原
                    }
                    return out;
                  })
                }
              >
                一键卸载并回退原版
              </button>
            ) : null}
            <button
              type="button"
              className="btn btn-primary"
              disabled={!canInstall}
              title={
                !status.versionSupported
                  ? "版本未适配"
                  : status.sandConflict
                    ? "盘上存在旧补丁冲突"
                    : status.complete
                      ? "已是目标状态，点一下会重启 Cursor"
                      : "会退出 Cursor，改动前自动备份"
              }
              onClick={() =>
                void guarded(status.complete ? "reinstall" : "install", () => crsr.install(relaunch))
              }
            >
              {busy ? <Spinner /> : <Icon name="crsr" size={14} />}
              {status.complete ? "重新安装" : "安装"}
            </button>
          </div>
        </>
      )}

      {task ? (
        <PatchProgressModal
          title={patchRunTitle(task.op, task.phase)}
          subtitle="会退出 Cursor；未保存的工作请先保存。"
          steps={progress}
          phase={task.phase}
          error={task.error}
          summary={task.summary}
          onClose={() => {
            setTask(null);
            setProgress([]);
          }}
        />
      ) : null}

      {showBackups ? (
        <Modal title="CRSR 备份" subtitle="改动前的原始文件，可整份写回。" onClose={() => setShowBackups(false)}>
          {backups.length === 0 ? (
            <Empty title="还没有备份" />
          ) : (
            <div className="cx-bk">
              {backups
                .slice()
                .reverse()
                .map((b) => (
                  <div key={b.id} className="cx-bk-row">
                    <div className="cx-bk-main">
                      <div className="cx-bk-title mono">{b.id}</div>
                      <div className="cx-bk-meta">
                        {b.operation} · Cursor {b.cursorVersion} · {b.files} 个文件 · {timeAgo(b.createdAt)} · {b.state}
                      </div>
                    </div>
                    <button type="button" className="btn btn-sm" disabled={busy} onClick={() => void restoreBackup(b)}>
                      还原
                    </button>
                    <button
                      type="button"
                      className="btn btn-sm btn-quiet btn-danger"
                      disabled={busy}
                      onClick={() => void removeBackup(b)}
                    >
                      删除
                    </button>
                  </div>
                ))}
            </div>
          )}
        </Modal>
      ) : null}
    </div>
  );
}

function StatusCard({ status }: { status: CrsrStatus }) {
  const state = !status.versionSupported
    ? "未适配"
    : status.complete
      ? "已安装"
      : status.installed
        ? "不完整"
        : "未安装";
  const dot = status.complete ? "is-ok" : status.installed ? "is-warn" : "is-off";
  const pct = status.expectedHits ? Math.min(100, (status.hits / status.expectedHits) * 100) : 0;
  return (
    <div className={`sandcard${status.complete ? " is-live" : ""}`}>
      <div className="sandcard-head">
        <span className={`sand-dot ${dot}`} />
        <strong className="sandcard-state">{state}</strong>
        <span className="grow" />
        {/* 已打上补丁的锚点 / 应打的锚点：「n / m 处匹配」。 */}
        <span className="sandcard-n">
          <b>{status.hits}</b>
          <span className="faint"> / {status.expectedHits}</span> 处匹配
        </span>
      </div>
      <div className="sand-bar">
        <i className="is-have" style={{ width: `${pct}%` }} />
      </div>
      <div className="sandcard-meta">
        <span className="mono">Cursor {status.cursorVersion ?? "未知"}</span>
        <span>{status.versionSupported ? "已适配" : `补丁适配 ${status.supportedVersion}`}</span>
        {status.patchedFiles.length > 0 ? <span>已改 {status.patchedFiles.length} 个文件</span> : null}
        {status.anchors > 0 && !status.complete ? <span>找到 {status.anchors} 个锚点</span> : null}
      </div>
      <p className="cx-blurb">只换 Bearer，不改 client-type、不改路由。额度走普通 ide / cli 桶，不是 Bot。</p>
    </div>
  );
}

function CurrentAccount({ status, onGoAccounts }: { status: CrsrStatus; onGoAccounts: () => void }) {
  const [masked] = useEmailMask();
  const cred = status.credential;
  return (
    <div className="cx-kv-row" style={{ marginTop: 8 }}>
      <span className="cx-kv-k">当前号</span>
      <span className={`cx-kv-v${cred ? "" : " is-off"}`}>
        {cred ? (
          <>
            <span className="mono">{cred.accountEmail ? shownEmail(cred.accountEmail, masked) : "未知"}</span>
            {cred.expired ? " · 下一发自动续" : ` · ${timeUntil(cred.expiresAtMs)}续`}
          </>
        ) : (
          "还没选号，到账号里选用"
        )}
      </span>
      <button type="button" className="btn btn-sm btn-quiet" onClick={onGoAccounts}>
        去账号
      </button>
    </div>
  );
}
