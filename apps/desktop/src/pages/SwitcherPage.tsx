/**
 * Cursor 切号页 —— 托管的 Cursor 账号与切号快照合成一张列表，点一下就把号写进 IDE，免二次入池。
 *
 * - 热切（Cursor 在跑、不重置机器码）：不退出 Cursor，十秒内换号。卡片上的键要按两下：
 *   第一下变「确认热切？」，3 秒内再点才执行，不点就复原。不弹框，但也不能一碰就把
 *   IDE 里正在用的号换掉。
 * - 冷切（勾了重置机器码，或 Cursor 没在跑）：先确认，再退出 Cursor、写盘、重启。
 * - 地址带 `?email=` 直达、或从抽屉里点切号：用户没在这一页按过那两下，一律先弹确认，不静默执行。
 */
import { useCallback, useEffect, useMemo, useState } from "react";
import { AccountCard } from "../accounts/AccountCard";
import { AccountInspector } from "../accounts/AccountInspector";
import { createCursorAccountView, type AccountView } from "../accounts/model";
import { accounts, app, errorText, switcher, onSwitchProgress } from "../ipc/api";
import type { Account, AuthBackup, Overview, SwitchProfile, SwitchProgress } from "../ipc/types";
import { go, type Route } from "../shell/nav";
import { Banner, Empty, ErrorNote, Icon, Modal, Spinner, Switch } from "../ui/primitives";
import { confirm } from "../ui/confirm";
import { toast } from "../ui/toast";
import { timeAgo } from "../ui/format";
import { shownEmail, useEmailMask } from "../ui/privacy";
import { sessionOnly } from "../ui/accounts";
import {
  buildUnifiedSwitchList,
  canAddToSwitchPool,
  HOT_SWITCH_ARM_MS,
  SWITCH_ACTION_LABEL,
  switchConsequence,
  switchKind,
  type SwitchKind,
  type UnifiedSwitchEntry,
} from "../ui/switcher";
import { accountProblem, planLabel, planTone } from "../ui/usage";
import "./cursor.css";

const STEP_LABEL: Record<string, string> = {
  started: "开始切换",
  backedUp: "已备份当前登录",
  backupSkipped: "当前没有登录态，跳过备份",
  hotLoginSent: "已通知 Cursor 换号",
  hotLoginConfirmed: "Cursor 已吃进新登录态",
  hotProfileWritten: "已刷新账号名与档位缓存",
  cursorQuit: "Cursor 已退出",
  authWritten: "已写入登录态",
  machineSwitched: "已切换机器码",
  cursorLaunched: "已启动 Cursor",
  done: "完成",
  failed: "失败",
};

const FAILED_AT_LABEL: Record<string, string> = {
  prepare: "准备",
  "hot-login": "通知 Cursor 换号",
  "hot-confirm": "确认新登录态",
  quit: "退出 Cursor",
  "write-auth": "写入登录态",
  "write-machine": "写入机器码",
};

function describe(p: SwitchProgress): string {
  switch (p.step) {
    case "backedUp":
      return p.email ? `已备份当前登录：${p.email}` : "已备份当前登录";
    case "cursorQuit":
      if (!p.wasRunning) return "Cursor 本来没在运行";
      return p.forced ? "已强制结束 Cursor" : "Cursor 已退出";
    case "authWritten":
      return `已写入登录态，共 ${p.keys} 个键`;
    case "machineSwitched":
      return `已切换机器码 ${p.machineIdShort}…`;
    case "failed":
      return `卡在「${FAILED_AT_LABEL[p.failedAt] ?? p.failedAt}」：${p.message}`;
    default:
      return STEP_LABEL[p.step] ?? p.step;
  }
}

function blockReason(entry: UnifiedSwitchEntry): string | null {
  if (entry.canSwitch) return null;
  if (entry.account?.status === "dead") return "已失效";
  if (entry.account && !canAddToSwitchPool(entry.account)) return "需先授权或更新 Token";
  return "缺登录态";
}

const REASON_LABEL: Record<string, string> = {
  "pre-switch": "切换前",
  "pre-restore": "还原前",
  manual: "手动",
};

/** 进度框里跑的是哪一种：切号，还是从备份还原。两者走同一串进度事件。 */
type RunKind = "switch" | "restore";

export function SwitcherPage({
  route,
  onGo,
  embedded = false,
}: {
  route: Route;
  onGo: (r: Route) => void;
  embedded?: boolean;
}) {
  const [overview, setOverview] = useState<Overview | null>(null);
  const [profiles, setProfiles] = useState<SwitchProfile[]>([]);
  const [backups, setBackups] = useState<AuthBackup[]>([]);
  const [known, setKnown] = useState<Account[]>([]);
  /** 读不到列表这种页面级错误；操作的结果走 toast 和进度框。 */
  const [error, setError] = useState<unknown>(null);
  const [busy, setBusy] = useState(false);
  const [loaded, setLoaded] = useState(false);

  const [progress, setProgress] = useState<SwitchProgress[] | null>(null);
  const [runKind, setRunKind] = useState<RunKind>("switch");
  const [runError, setRunError] = useState<unknown>(null);
  const [showBackups, setShowBackups] = useState(false);
  const [openKey, setOpenKey] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [switchMachineIds, setSwitchMachineIds] = useState(false);
  const [savingMachine, setSavingMachine] = useState(false);
  const [masked] = useEmailMask();

  const reload = useCallback(async () => {
    try {
      const [o, list, b, status] = await Promise.all([
        switcher.overview(),
        switcher.list(),
        switcher.backups(),
        app.status(),
      ]);
      setOverview(o);
      setProfiles(list);
      setBackups(b);
      setSwitchMachineIds(status.switchMachineIds);
      setError(null);
    } catch (err) {
      setError(err);
    }
    try {
      setKnown(await accounts.list());
    } catch {
      setKnown([]);
    }
    setLoaded(true);
  }, []);

  useEffect(() => {
    void reload();
  }, [reload]);

  useEffect(() => {
    const off = onSwitchProgress((p) =>
      setProgress((prev) => (prev === null ? null : [...prev, p])),
    );
    return () => {
      void off.then((fn) => fn());
    };
  }, []);

  const unifiedList = useMemo(
    () => buildUnifiedSwitchList(profiles, known, overview?.current?.email),
    [known, profiles, overview?.current?.email],
  );

  const current = useMemo(() => unifiedList.find((e) => e.isCurrent) ?? null, [unifiedList]);
  const currentEmail = overview?.current?.email || current?.email || "";
  const currentAccount = useMemo(
    () => known.find((a) => a.email.toLowerCase() === currentEmail.toLowerCase()) ?? null,
    [known, currentEmail],
  );

  const openEntry = useMemo(
    () => unifiedList.find((entry) => entry.key === openKey) ?? null,
    [openKey, unifiedList],
  );

  const currentOutsidePool =
    overview?.current?.email && !current?.profile ? overview.current.email : null;
  const readOnly = overview ? !overview.check.writable : false;
  const readOnlyReason = readOnly
    ? overview?.check.blockedReason ?? "Cursor 状态库不可写，暂时不能切号"
    : null;
  const cursorRunning = Boolean(overview?.cursorRunning);
  const kind = switchKind(cursorRunning, switchMachineIds);
  const show = (email: string) => shownEmail(email, masked);

  const wanted = route.email?.toLowerCase();
  useEffect(() => {
    if (!wanted || !loaded) return;
    const entry = unifiedList.find((e) => e.key === wanted);
    const account = known.find((candidate) => candidate.email.toLowerCase() === wanted);
    onGo(go("switcher"));
    setNotice(null);

    if (entry?.isCurrent) {
      setNotice(`Cursor 当前已登录 ${show(entry.email)}`);
      return;
    }
    if (entry && entry.canSwitch) {
      // 从别处跳过来的：用户还没在这一页看过这个号，先问一句，不静默执行。
      void confirmSwitch(entry);
      return;
    }
    setNotice(
      account
        ? sessionOnly(account)
          ? `${show(account.email)} 的 session token 已过期；到凭证页更新 Token 即可切号`
          : `${show(account.email)} 需要先授权或粘贴有效凭证`
        : `${show(wanted)} 不在账号库中`,
    );
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [wanted, loaded, unifiedList, known, onGo]);

  /** 不带进度框的小操作：成功一句 toast，失败带原因。 */
  async function act(work: () => Promise<unknown>, msg: { ok: string; error: string }) {
    setBusy(true);
    try {
      await work();
      toast.ok(msg.ok);
    } catch (err) {
      toast.error(msg.error, { detail: err });
    } finally {
      setBusy(false);
      await reload();
    }
  }

  /** 带进度框的那两种（切号、还原）：进度框开着直到用户关，结束时再补一条 toast。 */
  async function runWithProgress(
    what: RunKind,
    work: () => Promise<{ email: string }>,
    fallbackEmail: string,
  ) {
    setRunKind(what);
    setRunError(null);
    setProgress([]);
    setBusy(true);
    try {
      const outcome = await work();
      const who = show(outcome.email || fallbackEmail);
      toast.ok(what === "restore" ? `已还原到 ${who}` : `已切换到 ${who}`);
    } catch (err) {
      setRunError(err);
      toast.error(what === "restore" ? "还原失败" : "切号失败", { detail: err });
    } finally {
      setBusy(false);
      await reload();
    }
  }

  function doSwitch(entry: UnifiedSwitchEntry) {
    void runWithProgress(
      "switch",
      async () => {
        let profileId = entry.profile?.id;
        if (!profileId && entry.account) {
          // 自动完成入池
          const enrolled = await accounts.addToSwitchBook(entry.account.id);
          profileId = enrolled.id;
        }
        if (!profileId) {
          throw new Error("无法切换：未找到可用的账号或快照档案");
        }
        return switcher.switchTo(profileId);
      },
      entry.email,
    );
  }

  /** 冷切、地址直达、抽屉里点切号：先说清这次会对 Cursor 做什么，再执行。 */
  async function confirmSwitch(entry: UnifiedSwitchEntry) {
    const ok = await confirm(
      `${switchConsequence(kind, cursorRunning)}切换前会自动备份当前登录态。`,
      {
        title: `切换到 ${show(entry.email)}？`,
        okLabel: SWITCH_ACTION_LABEL[kind],
        // 重置机器码是动 Cursor 身份的事（会退出 Cursor），按危险操作处理：焦点默认落在「取消」。
        danger: kind === "reset",
      },
    );
    if (ok) doSwitch(entry);
  }

  /** 卡片上的键：热切已经在键上按过两下了，直接执行；其余先确认。 */
  function requestSwitch(entry: UnifiedSwitchEntry) {
    if (kind === "hot") {
      doSwitch(entry);
      return;
    }
    void confirmSwitch(entry);
  }

  async function restoreBackup(b: AuthBackup) {
    const who = b.email ? show(b.email) : "未登录状态";
    const ok = await confirm(
      `还原到 ${who}，这份是${REASON_LABEL[b.reason] ?? b.reason}备份，${timeAgo(b.createdAt)}存的。\n会退出并重启 Cursor，机器码不动；还原前会先把当前登录态再备份一份。`,
      { title: "还原登录态备份？", okLabel: "还原并重启", danger: true },
    );
    if (!ok) return;
    setShowBackups(false);
    void runWithProgress("restore", () => switcher.restoreBackup(b.id), b.email ?? "");
  }

  async function removeBackup(b: AuthBackup) {
    const who = b.email ? show(b.email) : "未登录状态";
    const ok = await confirm(`删除 ${who} 的这份登录态备份？删掉后就不能再用它还原。`, {
      title: "删除登录态备份？",
      okLabel: "删除",
      danger: true,
    });
    if (!ok) return;
    await act(() => switcher.removeBackup(b.id), { ok: "已删除备份", error: "删除备份失败" });
  }

  async function removeFromPool(entry: UnifiedSwitchEntry) {
    if (!entry.profile) return;
    if (!entry.account) {
      const ok = await confirm(
        `${show(entry.email)} 未在账号库托管，移出后此快照凭证将彻底丢失。`,
        {
          title: "移除切号快照",
          okLabel: "移除",
          danger: true,
        },
      );
      if (!ok) return;
    }
    setOpenKey(null);
    await act(() => switcher.remove(entry.profile!.id), {
      ok: `已移出切号快照：${show(entry.email)}`,
      error: "移除切号快照失败",
    });
  }

  /** 改「切号时重置机器码」：先改界面，存不上就退回去并说原因。 */
  async function toggleMachineIds(next: boolean) {
    const prev = switchMachineIds;
    setSwitchMachineIds(next);
    setSavingMachine(true);
    try {
      await app.updateSettings({ switchMachineIds: next });
    } catch (err) {
      setSwitchMachineIds(prev);
      toast.error("没能保存「切号时重置机器码」", { detail: err });
    } finally {
      setSavingMachine(false);
    }
  }

  return (
    <div className="cx">
      <div className={embedded ? "section-head" : "page-head"} style={embedded ? { marginTop: 0 } : undefined}>
        <div className="page-title-line">
          {embedded ? <h2>IDE 切号</h2> : <h1>Cursor 切号</h1>}
          {loaded ? <span className="page-title-meta">{unifiedList.length} 个账号</span> : null}
        </div>
        <div className="row" style={{ gap: 8 }}>
          {backups.length > 0 ? (
            <button type="button" className="btn btn-sm" onClick={() => setShowBackups(true)}>
              <Icon name="archive" size={13} />
              登录态备份 {backups.length}
            </button>
          ) : null}
          {!embedded ? (
            <button type="button" className="btn btn-sm" onClick={() => onGo(go("accounts"))}>
              <Icon name="plus" size={13} />
              账号库管理
            </button>
          ) : null}
        </div>
      </div>

      <ErrorNote error={error} onRetry={() => void reload()} />
      {notice ? (
        <div style={{ marginBottom: 14 }}>
          <Banner
            title={notice}
            action={
              <button type="button" className="btn btn-sm btn-quiet" onClick={() => setNotice(null)}>
                知道了
              </button>
            }
          />
        </div>
      ) : null}

      {readOnlyReason ? (
        <div style={{ marginBottom: 14 }}>
          <Banner tone="warn" title={readOnlyReason} />
        </div>
      ) : null}

      {/* 当前 IDE 身份与机器码设置 */}
      <section className="cx-id" aria-label="Cursor 当前登录">
        <div className="cx-id-main">
          <div className="cx-id-cap">
            <span>当前登录</span>
            {overview ? (
              <span className={`cx-live${cursorRunning ? " is-on" : ""}`}>
                <i aria-hidden />
                {cursorRunning ? "Cursor 运行中" : "Cursor 未运行"}
              </span>
            ) : null}
          </div>
          <div className="cx-id-line">
            {overview?.current?.email ? (
              <span className="cx-id-email mono selectable">{show(overview.current.email)}</span>
            ) : (
              <span className="cx-id-email is-none">{overview ? "Cursor 当前未登录任何账号" : "—"}</span>
            )}
            {currentAccount?.usage?.plan ? (
              <span className={`plan ${planTone(currentAccount.usage)}`}>
                {planLabel(currentAccount.usage)}
              </span>
            ) : overview?.current?.membership ? (
              <span className={`plan ${planTone(overview.current.membership)}`}>{planLabel(overview.current.membership)}</span>
            ) : null}
            {currentAccount?.usage?.totalPercentUsed != null ? (
              <span className="cx-id-kv">
                总用量 <span className="mono">{Math.round(currentAccount.usage.totalPercentUsed)}%</span>
              </span>
            ) : null}
            <span className="cx-id-kv" title="本机当前 Cursor 机器标识">
              机器码 <span className="mono">{overview?.machineIdShort || "—"}</span>
            </span>
          </div>
        </div>

        <div className="cx-id-side">
          {currentOutsidePool ? (
            <button
              type="button"
              className="btn btn-sm"
              disabled={busy}
              onClick={() =>
                void act(() => switcher.captureCurrent(), {
                  ok: `已收录当前登录：${show(currentOutsidePool)}`,
                  error: "收录当前登录失败",
                })
              }
              title={show(currentOutsidePool)}
            >
              <Icon name="plus" size={13} />
              收录当前登录
            </button>
          ) : null}
          <div className="cx-set">
            <div className="cx-set-copy">
              <span className="cx-set-title">切号时重置机器码</span>
              <span className="cx-set-sub">需要重启 Cursor</span>
            </div>
            <Switch
              checked={switchMachineIds}
              disabled={busy || savingMachine}
              onChange={(next) => void toggleMachineIds(next)}
              label="切号时重置机器码"
            />
          </div>
        </div>
      </section>

      {!loaded ? (
        <div className="accts">
          <div className="skeleton" style={{ height: 120 }} />
          <div className="skeleton" style={{ height: 120 }} />
        </div>
      ) : unifiedList.length === 0 ? (
        <Empty
          title="暂无 Cursor 账号"
          action={
            <button type="button" className="btn btn-sm btn-primary" onClick={() => onGo(go("accounts"))}>
              <Icon name="plus" size={13} />
              添加 Cursor 账号
            </button>
          }
        >
          在账号库里添加或导入 Cursor 账号，就能在这里一键切号。
        </Empty>
      ) : (
        <div className="accts">
          {unifiedList.map((entry) => (
            <UnifiedPoolRow
              key={entry.key}
              entry={entry}
              busy={busy}
              readOnlyReason={readOnlyReason}
              kind={kind}
              open={entry.key === openKey}
              onOpen={() => setOpenKey(entry.key)}
              onSwitch={() => requestSwitch(entry)}
              onRemove={() => void removeFromPool(entry)}
            />
          ))}
        </div>
      )}

      {openEntry ? (
        <AccountInspector
          view={switcherAccountView(openEntry)}
          inCursor={openEntry.isCurrent}
          onClose={() => setOpenKey(null)}
          onChanged={reload}
          onSwitch={() => {
            setOpenKey(null);
            if (openEntry.isCurrent) {
              setNotice(`Cursor 当前已登录 ${show(openEntry.email)}`);
            } else if (readOnlyReason) {
              toast.error("现在不能切号", { detail: readOnlyReason });
            } else if (openEntry.canSwitch) {
              // 抽屉里那枚键没有「按两下」，所以这里一律先确认。
              void confirmSwitch(openEntry);
            }
          }}
          placementActions={
            openEntry.profile ? (
              <button
                type="button"
                className="btn btn-sm btn-danger"
                disabled={busy}
                onClick={() => void removeFromPool(openEntry)}
              >
                移除切号快照
              </button>
            ) : null
          }
          onOpenLibrary={() => onGo(go("accounts"))}
        />
      ) : null}

      {progress ? (
        <ProgressModal
          steps={progress}
          busy={busy}
          kind={runKind}
          error={runError}
          onClose={() => {
            setProgress(null);
            setRunError(null);
          }}
          onRestore={(id) => void runWithProgress("restore", () => switcher.restoreBackup(id), "")}
        />
      ) : null}

      {showBackups ? (
        <BackupsModal
          backups={backups}
          busy={busy}
          masked={masked}
          onClose={() => setShowBackups(false)}
          onRestore={(b) => void restoreBackup(b)}
          onRemove={(b) => void removeBackup(b)}
        />
      ) : null}
    </div>
  );
}

function switcherAccountView(entry: UnifiedSwitchEntry): AccountView {
  return createCursorAccountView({
    label: entry.email,
    managed: entry.account,
    placement: {
      kind: "switcher",
      label: "切号",
      detail: entry.isCurrent
        ? "Cursor 当前登录"
        : entry.profile?.lastSwitchedAt
          ? `${timeAgo(entry.profile.lastSwitchedAt)}切过`
          : "可随时一键上号",
    },
    unavailableReason: entry.account
      ? undefined
      : "只保存了切号登录态快照；未在账号库托管，无法查询完整用量",
  });
}

const SWITCH_TIP: Record<SwitchKind, string> = {
  hot: "不重启 Cursor；点两下执行",
  reset: "重置机器码并重启 Cursor",
  launch: "写入登录态后启动 Cursor",
};

function UnifiedPoolRow({
  entry,
  busy,
  readOnlyReason,
  kind,
  open,
  onOpen,
  onSwitch,
  onRemove,
}: {
  entry: UnifiedSwitchEntry;
  busy: boolean;
  /** 状态库只读时的原因；有值就整列按不动，气泡里说清为什么。 */
  readOnlyReason: string | null;
  kind: SwitchKind;
  open: boolean;
  onOpen: () => void;
  onSwitch: () => void;
  onRemove: () => void;
}) {
  const { account, profile, isCurrent } = entry;
  const u = account?.usage;
  const blocked = blockReason(entry);
  const problem = account ? accountProblem(account, u) : null;
  const wrong = problem?.label ?? blocked;

  // 热切的二次确认：第一下只「上膛」，3 秒内再点才执行。
  const [armed, setArmed] = useState(false);
  useEffect(() => {
    if (!armed) return;
    const timer = window.setTimeout(() => setArmed(false), HOT_SWITCH_ARM_MS);
    return () => window.clearTimeout(timer);
  }, [armed]);
  // 条件变了（Cursor 退出了、勾了重置机器码、别的号开始切了）就撤掉，免得第二下按出另一种切法。
  useEffect(() => {
    if (kind !== "hot" || busy) setArmed(false);
  }, [kind, busy]);

  const why = readOnlyReason ?? blocked;
  const disabled = busy || !entry.canSwitch || Boolean(readOnlyReason);

  function click() {
    if (kind === "hot" && !armed) {
      setArmed(true);
      return;
    }
    setArmed(false);
    onSwitch();
  }

  const switchButton = (
    <button
      type="button"
      className={armed ? "btn btn-sm btn-primary" : "btn btn-sm"}
      disabled={disabled}
      onClick={click}
      data-tip={disabled ? undefined : armed ? "3 秒内再点一下执行" : SWITCH_TIP[kind]}
      aria-live="polite"
    >
      {armed ? "确认热切？" : SWITCH_ACTION_LABEL[kind]}
    </button>
  );

  return (
    <AccountCard
      view={switcherAccountView(entry)}
      highlighted={open}
      current={isCurrent}
      onOpen={onOpen}
      badges={null}
      note={
        wrong ? (
          <span className="acct-problem">{wrong}</span>
        ) : (
          <span>
            {profile?.lastSwitchedAt
              ? `${timeAgo(profile.lastSwitchedAt)}切过`
              : "准备就绪"}
          </span>
        )
      }
      actions={
        <>
          {profile ? (
            <span className="acct-hover">
              <button
                type="button"
                className="btn btn-sm btn-icon btn-soft btn-danger"
                disabled={busy}
                onClick={onRemove}
                data-tip="移除切号快照"
                aria-label={`将 ${entry.email} 移出切号快照`}
              >
                <Icon name="trash" size={13} />
              </button>
            </span>
          ) : null}
          {isCurrent ? (
            <button type="button" className="btn btn-sm" disabled>
              当前登录
            </button>
          ) : disabled && why && !busy ? (
            // 全局规则在 :disabled 上藏掉气泡；按不动时要说的是「为什么」，所以挂在外面这层上。
            <span className="cx-tipwrap tip-end" data-tip={why}>
              {switchButton}
            </span>
          ) : (
            switchButton
          )}
        </>
      }
    />
  );
}

function ProgressModal({
  steps,
  busy,
  kind,
  error,
  onClose,
  onRestore,
}: {
  steps: SwitchProgress[];
  busy: boolean;
  kind: RunKind;
  error: unknown;
  onClose: () => void;
  onRestore: (backupId: string) => void;
}) {
  const failedStep = steps.find((s) => s.step === "failed");
  const failed = !busy && (Boolean(failedStep) || error != null);
  const done = steps.some((s) => s.step === "done");
  const restorable = failedStep?.step === "failed" ? failedStep.backupId ?? null : null;
  const wroteAuth = steps.some((s) => s.step === "authWritten");
  const verb = kind === "restore" ? "还原" : "切换";

  return (
    <Modal
      title={busy ? `正在${verb}…` : failed ? `${verb}失败` : `${verb}完成`}
      // 进行中关掉会丢后面的进度事件：不画 ×，Esc / 点遮罩都不理。
      onClose={onClose}
      closable={!busy}
      footer={
        <>
          {restorable && !busy ? (
            <button type="button" className="btn" onClick={() => onRestore(restorable)}>
              {kind === "restore" ? "退回还原前" : "还原到切换前"}
            </button>
          ) : null}
          <button type="button" className="btn btn-primary" onClick={onClose} disabled={busy}>
            {busy ? "进行中…" : "关闭"}
          </button>
        </>
      }
    >
      <div className="steps">
        {steps.map((s, i) => (
          <div key={`${s.step}-${i}`} className={`step${s.step === "failed" ? " is-failed" : ""}`}>
            <span className="step-dot">{s.step === "failed" ? "✕" : "✓"}</span>
            <span>{describe(s)}</span>
          </div>
        ))}
        {busy && !failedStep && !done ? (
          <div className="step is-pending">
            <span className="step-dot">
              <Spinner />
            </span>
            <span>处理中…</span>
          </div>
        ) : null}
        {/* 没走到后端的进度事件就失败了（入池那一步、读档案）：补一行，最后一步不能是 ✓。 */}
        {failed && !failedStep ? (
          <div className="step is-failed">
            <span className="step-dot">✕</span>
            <span>{errorText(error)}</span>
          </div>
        ) : null}
      </div>
      {failed ? (
        <div style={{ marginTop: 16 }}>
          <Banner
            tone="bad"
            title={
              wroteAuth
                ? "登录态已经切成新号了，只是后面的步骤没做完。"
                : "已停在原地，登录态没有被改动。"
            }
            hint={
              wroteAuth
                ? `重新切一次即可补上剩下的步骤${restorable ? "；也可以点下面的「还原到切换前」退回去" : ""}。`
                : `可以直接重试${restorable ? "；或者点下面的键回到刚才的状态" : ""}。`
            }
          />
        </div>
      ) : null}
    </Modal>
  );
}

function BackupsModal({
  backups,
  busy,
  masked,
  onClose,
  onRestore,
  onRemove,
}: {
  backups: AuthBackup[];
  busy: boolean;
  masked: boolean;
  onClose: () => void;
  onRestore: (b: AuthBackup) => void;
  onRemove: (b: AuthBackup) => void;
}) {
  return (
    <Modal title="登录态备份" subtitle="还原只改登录态，不动机器码。" onClose={onClose}>
      {backups.length === 0 ? (
        <Empty>还没有备份。</Empty>
      ) : (
        <div className="cx-bk">
          {backups.map((b) => (
            <div className="cx-bk-row" key={b.id}>
              <div className="cx-bk-main">
                <div className={`cx-bk-title selectable${b.email ? " mono" : ""}`}>
                  {b.email ? shownEmail(b.email, masked) : "未登录状态"}
                </div>
                <div className="cx-bk-meta">
                  {REASON_LABEL[b.reason] ?? b.reason} · {timeAgo(b.createdAt)}
                </div>
              </div>
              <button type="button" className="btn btn-sm" disabled={busy} onClick={() => onRestore(b)}>
                还原
              </button>
              <button
                type="button"
                className="btn btn-sm btn-quiet btn-danger"
                disabled={busy}
                onClick={() => onRemove(b)}
              >
                删除
              </button>
            </div>
          ))}
        </div>
      )}
    </Modal>
  );
}
