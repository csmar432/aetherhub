/**
 * 添加 Cursor 账号：一个弹窗，两种填法 —— 单个填表 / 整段粘贴。
 *
 * 合成一个入口而不是页头摆两个按钮：两者做的是同一件事（把号收进来），差别只在
 * 手里拿的是一条还是一堆。两个模式各自记着自己的草稿，切过去再切回来不会丢。
 *
 * 托管门槛（ARCHITECTURE §5.1）：邮箱 + (refresh_token | Cursor 密码 | session token | crsr_ API Key)。只有邮箱密码的
 * 不收 —— 那登不进 Cursor。表单把这条规则直接摆在「凭证」一节的标题旁，而不是等按下保存才报错。
 * 只填 session token 的号是「仅会话」：有效期内能查用量、能进网关，但**不能切进 Cursor**
 * （凑不出 Cursor 要的那对 token，写进去会掉登录），到期得重新粘；标题旁会直接说出来。
 * 只填 crsr_ 的号能查基础用量，不能切号。
 *
 * 页脚那一勾「同时放进本地网关的 Cursor 号池」两种填法共用，默认勾上、勾选记在本地。号进了库以后
 * 由页面照这一勾去放（只放此刻出得了流量的）；放不进去只报错，不回滚添加。
 *
 * 错误分两处说：哪个字段填得不对，就写在那个字段下面；按下去之后后端没收，写在弹窗里（`ErrorNote`），
 * 不弹到页面上 —— 弹窗还开着，人还在这里改。
 */
import { useCallback, useEffect, useId, useRef, useState, type ReactNode } from "react";
import { loadAutoEnroll, loadAutoProvision, saveAutoEnroll, saveAutoProvision } from "../../accounts/provision";
import { accounts, gateway, onOauthState } from "../../ipc/api";
import type { Account, ImportOutcome, ImportPreview, OauthStarted, OauthState } from "../../ipc/types";
import { Banner, CopyButton, ErrorNote, Icon, Modal, Spinner } from "../../ui/primitives";
import { Segmented } from "../../ui/Segmented";
import { ImportPanel } from "./ImportPanel";
import {
  applyIsolationBatch,
  DEFAULT_RISK_PRESELECT,
  RiskPreselectRow,
  type RiskPreselectValue,
} from "./RiskPreselectRow";
import "./acct-cursor.css";

type Mode = "oauth" | "single" | "bulk";

const MODES: Array<{ value: Mode; label: string }> = [
  { value: "oauth", label: "授权登录" },
  { value: "single", label: "单个填写" },
  { value: "bulk", label: "批量粘贴" },
];

interface Pane {
  body: ReactNode;
  submit: ReactNode;
}

/** 单个添加成功后带回给页面的：加进来的那个号，以及底部那一勾。 */
export interface AddedAccount {
  account: Account;
  /** 勾着「同时放进本地网关的 Cursor 号池」。 */
  enroll: boolean;
}

/** 批量导入之后的附加信息。 */
export interface ImportFollowUp {
  /** 勾着「同时放进本地网关的 Cursor 号池」：放 `outcome.ids` 那几个。 */
  enroll: boolean;
  /** 有几条没导进去：弹窗留着，把原因摆在里面；已经进去的那几个照常收尾。 */
  keepOpen?: boolean;
}

export function AddAccountModal({
  existingTags = [],
  onClose,
  onAdded,
  onImported,
}: {
  existingTags?: string[];
  onClose: () => void;
  /** 单个添加成功。 */
  onAdded: (added?: AddedAccount) => Promise<void>;
  /**
   * 批量导入成功。`provision` = 用户勾了「顺手配置」——号先进库，配置在后台接着跑，
   * 因为那是分钟级的活，不该挡着导入这一步的完成。
   */
  onImported: (outcome: ImportOutcome, provision: boolean, after?: ImportFollowUp) => Promise<void>;
}) {
  const [mode, setMode] = useState<Mode>("oauth");
  const [enroll, setEnroll] = useState(loadAutoEnroll);
  const [risk, setRisk] = useState<RiskPreselectValue>(DEFAULT_RISK_PRESELECT);
  const oauth = useOauthPane(risk, async (account) => {
    if (account) {
      await applyIsolationBatch("cursor", [{ id: account.id, label: account.email }], risk).catch(() => {});
      await onAdded({ account, enroll });
    } else {
      await onAdded(undefined);
    }
  });
  const single = useSinglePane(
    risk,
    async (account) => {
      await applyIsolationBatch("cursor", [{ id: account.id, label: account.email }], risk).catch(() => {});
      await onAdded({ account, enroll });
    },
    existingTags,
  );
  const bulk = useBulkPane(
    risk,
    async (outcome, provision, keepOpen) => {
      if (outcome.ids.length > 0 && (risk.proxyNodeId || risk.autoPinMachineId)) {
        const list = await accounts.list().catch(() => [] as Account[]);
        const byId = new Map(list.map((a) => [a.id, a.email]));
        await applyIsolationBatch(
          "cursor",
          outcome.ids.map((id) => ({ id, label: byId.get(id) ?? id })),
          risk,
        ).catch(() => {});
      }
      await onImported(outcome, provision, { enroll, keepOpen });
    },
    existingTags,
  );
  const pane = mode === "oauth" ? oauth : mode === "single" ? single : bulk;

  return (
    <Modal
      className="cur-modal"
      title="添加 Cursor 账号"
      onClose={onClose}
      // 「同时放进网关号池」放在页脚、紧挨着提交键：单个填写那张表要往下滚，放在表的最后一行就看不见了；
      // 两种填法共用这一勾，也说明它不属于哪一边。
      footer={
        <>
          <label
            className="cur-enroll-check"
            title={enroll ? "加好后网关就能接力用它；掉登录、已失效的号先不放" : "只进账号库，网关先不用它"}
          >
            <input
              type="checkbox"
              className="tick"
              checked={enroll}
              onChange={(e) => {
                setEnroll(e.target.checked);
                saveAutoEnroll(e.target.checked);
              }}
            />
            <span>同时放进本地网关的 Cursor 号池</span>
          </label>
          <span className="grow" />
          <button type="button" className="btn" onClick={onClose}>
            取消
          </button>
          {pane.submit}
        </>
      }
    >
      <div className="stack" style={{ gap: 16 }}>
        <Segmented<Mode> className="cur-add-seg" value={mode} items={MODES} onChange={setMode} label="添加方式" />
        {pane.body}
        <RiskPreselectRow value={risk} onChange={setRisk} compact />
      </div>
    </Modal>
  );
}

/* ── 授权登录 ──────────────────────────────────────────────────────────────── */

type OauthWinMode = "webview" | "incognito";

const OAUTH_WIN_MODES: Array<{ value: OauthWinMode; label: string }> = [
  { value: "webview", label: "内置隔离窗口（推荐 · 独立代理防串号）" },
  { value: "incognito", label: "系统无痕浏览器" },
];

function useOauthPane(
  risk: RiskPreselectValue,
  onDone: (account?: Account) => Promise<void>,
): Pane {
  const [email, setEmail] = useState("");
  const [winMode, setWinMode] = useState<OauthWinMode>("webview");
  const [starting, setStarting] = useState(false);
  const [started, setStarted] = useState<OauthStarted | null>(null);
  const [state, setState] = useState<OauthState | null>(null);
  const [error, setError] = useState<unknown>(null);
  const ids = useId();
  const uuidRef = useRef<string | null>(null);
  const wvSessionRef = useRef<string | null>(null);
  const finishedRef = useRef(false);
  const onDoneRef = useRef(onDone);
  onDoneRef.current = onDone;

  useEffect(() => {
    const off = onOauthState((st) => {
      if (!uuidRef.current || st.uuid !== uuidRef.current) return;
      setState(st);
      if (st.state === "succeeded" || st.state === "failed" || st.state === "cancelled") {
        if (wvSessionRef.current) {
          const wvId = wvSessionRef.current;
          wvSessionRef.current = null;
          void gateway.webviewLoginCancel(wvId).catch(() => {});
        }
      }
      if (st.state === "succeeded" && !finishedRef.current) {
        finishedRef.current = true;
        void (async () => {
          const list = await accounts.list().catch(() => [] as Account[]);
          const targetEmail = st.email?.trim().toLowerCase();
          const matched = targetEmail
            ? list.find((a) => a.email.trim().toLowerCase() === targetEmail)
            : undefined;
          await onDoneRef.current(matched);
        })();
      }
    });
    return () => void off.then((fn) => fn());
  }, []);

  useEffect(() => {
    return () => {
      if (wvSessionRef.current) {
        const wvId = wvSessionRef.current;
        wvSessionRef.current = null;
        void gateway.webviewLoginCancel(wvId).catch(() => {});
      }
      if (uuidRef.current && !finishedRef.current) {
        void accounts.cancelOauth(uuidRef.current).catch(() => {});
      }
    };
  }, []);

  async function startOauth() {
    setStarting(true);
    setError(null);
    setState(null);
    finishedRef.current = false;
    const proxyNodeId = risk.proxyNodeId.trim() || null;
    try {
      if (wvSessionRef.current) {
        const prev = wvSessionRef.current;
        wvSessionRef.current = null;
        await gateway.webviewLoginCancel(prev).catch(() => {});
      }
      const session = await accounts.startOauth(email.trim(), {
        proxyNodeId,
        openBrowser: false,
      });
      uuidRef.current = session.uuid;
      setStarted(session);
      if (winMode === "webview") {
        const wv = await gateway.webviewLoginStart({
          platform: "cursor",
          authorizeUrl: session.loginUrl,
          proxyNodeId,
          autoPinMachineId: risk.autoPinMachineId,
          oauthSessionId: session.uuid,
        });
        wvSessionRef.current = wv.sessionId;
      } else {
        await accounts.openUrlIncognito(session.loginUrl);
      }
    } catch (err) {
      setError(err);
    } finally {
      setStarting(false);
    }
  }

  async function cancelOauth() {
    if (wvSessionRef.current) {
      const wvId = wvSessionRef.current;
      wvSessionRef.current = null;
      await gateway.webviewLoginCancel(wvId).catch(() => {});
    }
    if (started?.uuid) {
      await accounts.cancelOauth(started.uuid).catch(() => {});
    }
    uuidRef.current = null;
    setStarted(null);
    setState(null);
  }

  const waiting = Boolean(started) && state?.state !== "succeeded" && state?.state !== "failed" && state?.state !== "cancelled";

  const body = (
    <div className="stack" style={{ gap: 14 }}>
      <div className="fsect">
        <Field id={`${ids}-oauth-email`} label="邮箱（可选）">
          <input
            id={`${ids}-oauth-email`}
            className="input"
            autoComplete="off"
            spellCheck={false}
            disabled={starting || waiting}
            value={email}
            onChange={(e) => setEmail(e.target.value)}
            placeholder="留空则登录授权后自动识别邮箱，或预先填写邮箱"
          />
        </Field>
        <div className="field">
          <label>登录窗口方式</label>
          <Segmented<OauthWinMode>
            size="sm"
            value={winMode}
            items={OAUTH_WIN_MODES.map((item) => ({
              ...item,
              disabled: starting || waiting,
            }))}
            onChange={setWinMode}
            label="登录窗口方式"
          />
        </div>
      </div>

      {!started ? (
        <p className="muted" style={{ margin: 0, fontSize: 12.5 }}>
          通过 Cursor 官方 OAuth 授权获取长期 <code className="mono">refresh_token</code>。
          使用内置隔离窗口时将直接走下方所选代理节点与独立无痕 Cookie，避免与本机已登录账号串号。
        </p>
      ) : state?.state === "succeeded" ? (
        <Banner tone="ok" title={`已收到授权凭证${state.email ? `（${state.email}）` : ""}，正在入库…`} />
      ) : state?.state === "failed" ? (
        <Banner
          tone="bad"
          title={state.message}
          action={
            <button type="button" className="btn btn-sm" onClick={() => void startOauth()}>
              重试
            </button>
          }
        />
      ) : (
        <Banner
          title={
            state?.state === "waiting"
              ? `等待${winMode === "webview" ? "内置隔离窗口" : "系统无痕浏览器"}完成登录，已等 ${state.elapsedSecs} 秒`
              : winMode === "webview"
                ? "已弹出内置隔离窗口（独立 Cookie + 所选节点），请直接完成登录"
                : "已打开系统无痕浏览器，请完成登录授权"
          }
          hint="授权完成后会自动拉取 token 并关闭窗口；若未自动弹出，可点右侧改用无痕浏览器或复制链接。"
          action={
            <span className="row" style={{ gap: 6 }}>
              <button
                type="button"
                className="btn btn-sm"
                onClick={() => void accounts.openUrlIncognito(started.loginUrl).catch(setError)}
              >
                <Icon name="external" size={13} />
                无痕浏览器打开
              </button>
              <CopyButton value={started.loginUrl} label="复制链接" />
              <button
                type="button"
                className="btn btn-sm btn-quiet"
                onClick={() => void cancelOauth()}
              >
                取消
              </button>
            </span>
          }
        />
      )}

      <ErrorNote error={error} />
    </div>
  );

  const submit = !waiting ? (
    <button
      type="button"
      className="btn btn-primary"
      disabled={starting}
      onClick={() => void startOauth()}
    >
      {starting ? <Spinner /> : <Icon name="external" size={13} />}
      {winMode === "webview" ? "打开隔离窗口授权" : "无痕浏览器授权"}
    </button>
  ) : (
    <button type="button" className="btn" onClick={() => void cancelOauth()}>
      取消本次授权
    </button>
  );

  return { body, submit };
}

/* ── 单个 ─────────────────────────────────────────────────────────────────── */

const EMPTY_FORM = {
  email: "",
  refreshToken: "",
  sessionToken: "",
  apiKey: "",
  cursorPassword: "",
  emailPassword: "",
  recoveryEmail: "",
  note: "",
  tag: "",
};

function useSinglePane(
  risk: RiskPreselectValue,
  onDone: (account: Account) => Promise<void>,
  existingTags: string[] = [],
): Pane {
  const [form, setForm] = useState(EMPTY_FORM);
  const [error, setError] = useState<unknown>(null);
  const [saving, setSaving] = useState(false);
  /** 离开过邮箱框才说它不对：一边打一边报「格式不对」只会催人。 */
  const [emailTouched, setEmailTouched] = useState(false);
  const ids = useId();

  const set = (k: keyof typeof form) => (value: string) => setForm((f) => ({ ...f, [k]: value }));

  const emailRaw = form.email.trim();
  const emailOk = /\S+@\S+\.\S+/.test(emailRaw);
  const emailError = emailTouched && emailRaw !== "" && !emailOk ? "邮箱格式不对" : null;
  const longLived = Boolean(form.refreshToken.trim() || form.cursorPassword.trim());
  const sessionOnly = !longLived && Boolean(form.sessionToken.trim());
  const apiKeyRaw = form.apiKey.trim();
  const apiKeyBad = apiKeyRaw !== "" && !apiKeyRaw.toLowerCase().startsWith("crsr_");
  const apiKeyOnly = !longLived && !sessionOnly && apiKeyRaw !== "" && !apiKeyBad;
  const qualified = longLived || sessionOnly || apiKeyOnly;
  const canAutoIdentifyEmail = Boolean(
    form.refreshToken.trim() || form.sessionToken.trim() || (apiKeyRaw !== "" && !apiKeyBad),
  );
  const emailSatisfied = emailOk || (emailRaw === "" && canAutoIdentifyEmail);
  const cred: { text: string; tone?: "ok" | "warn" } = longLived
    ? { text: "已满足", tone: "ok" }
    : sessionOnly
      ? { text: "仅会话 · 可自动识别邮箱，到期要重新粘", tone: "warn" }
      : apiKeyOnly
        ? { text: "仅 API Key · 可自动关联邮箱与走 CRSR 通道", tone: "warn" }
        : { text: "至少填一项" };
  const ready = emailSatisfied && qualified && !apiKeyBad && !saving;

  async function save() {
    if (!ready) return;
    setSaving(true);
    setError(null);
    try {
      const account = await accounts.add({
        email: emailRaw,
        refreshToken: form.refreshToken.trim() || undefined,
        accessToken: form.sessionToken.trim() || undefined,
        apiKey: apiKeyRaw || undefined,
        cursorPassword: form.cursorPassword || undefined,
        emailPassword: form.emailPassword || undefined,
        recoveryEmail: form.recoveryEmail.trim() || undefined,
        note: form.note.trim() || undefined,
        tag: form.tag.trim() || undefined,
        proxyNodeId: risk.proxyNodeId.trim() || null,
        autoPinMachineId: risk.autoPinMachineId,
      });
      await onDone(account);
    } catch (err) {
      setError(err);
    } finally {
      setSaving(false);
    }
  }

  const body = (
    <form
      className="stack"
      style={{ gap: 18 }}
      onSubmit={(e) => {
        e.preventDefault();
        void save();
      }}
    >
      <div className="fsect">
        <Field id={`${ids}-email`} label="邮箱" error={emailError}>
          <input
            id={`${ids}-email`}
            className="input"
            autoFocus
            autoComplete="off"
            spellCheck={false}
            value={form.email}
            onChange={(e) => set("email")(e.target.value)}
            onBlur={() => setEmailTouched(true)}
            placeholder="留空则自动根据 Token / API Key 识别邮箱（或手动输入）"
            aria-invalid={emailError ? true : undefined}
            aria-describedby={emailError ? `${ids}-email-err` : undefined}
          />
        </Field>
      </div>

      <div className="fsect">
        <div className="fsect-cap">
          <span>凭证</span>
          <span className={`fsect-state${cred.tone ? ` is-${cred.tone}` : ""}`}>{cred.text}</span>
        </div>
        <Field id={`${ids}-rt`} label="refresh_token">
          <input
            id={`${ids}-rt`}
            className="input mono"
            autoComplete="off"
            spellCheck={false}
            value={form.refreshToken}
            onChange={(e) => set("refreshToken")(e.target.value)}
            placeholder="有就填：能直接查用量、能切进 Cursor、能进网关接力"
          />
        </Field>
        <Field id={`${ids}-pw`} label="Cursor 密码">
          <SecretInput id={`${ids}-pw`} value={form.cursorPassword} onChange={set("cursorPassword")} />
        </Field>
        <Field id={`${ids}-st`} label="session token">
          <input
            id={`${ids}-st`}
            className="input mono"
            autoComplete="off"
            spellCheck={false}
            value={form.sessionToken}
            onChange={(e) => set("sessionToken")(e.target.value)}
            placeholder="user_xxx::eyJ… 或裸 JWT；没有上面两项时靠它，几小时到几天过期"
          />
        </Field>
        <Field id={`${ids}-key`} label="crsr_ API Key" error={apiKeyBad ? "要以 crsr_ 开头" : null}>
          <input
            id={`${ids}-key`}
            className="input mono"
            autoComplete="off"
            spellCheck={false}
            value={form.apiKey}
            onChange={(e) => set("apiKey")(e.target.value)}
            placeholder="crsr_…；session 过期后还能查基础花费，不能切进 Cursor"
            aria-invalid={apiKeyBad ? true : undefined}
            aria-describedby={apiKeyBad ? `${ids}-key-err` : undefined}
          />
        </Field>
      </div>

      <div className="fsect">
        <div className="fsect-cap">
          <span>可选</span>
        </div>
        <div className="grid-2">
          <Field id={`${ids}-epw`} label="邮箱密码">
            <SecretInput id={`${ids}-epw`} value={form.emailPassword} onChange={set("emailPassword")} />
          </Field>
          <Field id={`${ids}-rec`} label="辅助邮箱">
            <input
              id={`${ids}-rec`}
              className="input"
              autoComplete="off"
              spellCheck={false}
              value={form.recoveryEmail}
              onChange={(e) => set("recoveryEmail")(e.target.value)}
            />
          </Field>
        </div>
        <div className="grid-2">
          <Field id={`${ids}-tag`} label="分组">
            <input
              id={`${ids}-tag`}
              className="input"
              list={`${ids}-tags`}
              value={form.tag}
              onChange={(e) => set("tag")(e.target.value)}
              placeholder="如 主力 / 9.16批次"
            />
            {existingTags.length > 0 ? (
              <datalist id={`${ids}-tags`}>
                {existingTags.map((t) => (
                  <option key={t} value={t} />
                ))}
              </datalist>
            ) : null}
          </Field>
          <Field id={`${ids}-note`} label="备注">
            <input
              id={`${ids}-note`}
              className="input"
              value={form.note}
              onChange={(e) => set("note")(e.target.value)}
              placeholder="这个号是谁的、用来干什么"
            />
          </Field>
        </div>
      </div>

      {/* 放在最后：保存键在弹窗底部，后端没收下的原因就该出现在离它最近的地方。 */}
      <ErrorNote error={error} />
      {/* 让回车能提交。 */}
      <button type="submit" hidden />
    </form>
  );

  const submit = (
    <button type="button" className="btn btn-primary" disabled={!ready} onClick={() => void save()}>
      {saving ? <Spinner /> : null}
      添加
    </button>
  );

  return { body, submit };
}

function Field({
  id,
  label,
  error,
  children,
}: {
  id: string;
  label: string;
  /** 这个字段自己的问题，写在它正下方；控件上记得配 `aria-describedby={`${id}-err`}`。 */
  error?: string | null;
  children: ReactNode;
}) {
  return (
    <div className="field">
      <label htmlFor={id}>{label}</label>
      {children}
      {error ? (
        <span id={`${id}-err`} className="cur-field-err" role="alert">
          {error}
        </span>
      ) : null}
    </div>
  );
}

/** 密码框带一个「看一眼」。粘进来的密码看不见的话，多一个空格都查不出来。 */
function SecretInput({ id, value, onChange }: { id: string; value: string; onChange: (v: string) => void }) {
  const [shown, setShown] = useState(false);
  return (
    <div className="input-wrap">
      <input
        id={id}
        className="input"
        type={shown ? "text" : "password"}
        autoComplete="new-password"
        spellCheck={false}
        value={value}
        onChange={(e) => onChange(e.target.value)}
      />
      <button
        type="button"
        className="input-eye"
        onClick={() => setShown(!shown)}
        aria-label={shown ? "隐藏" : "显示"}
        tabIndex={-1}
      >
        <Icon name={shown ? "eyeOff" : "eye"} size={14} />
      </button>
    </div>
  );
}

/* ── 批量 ─────────────────────────────────────────────────────────────────── */

function useBulkPane(
  risk: RiskPreselectValue,
  onDone: (outcome: ImportOutcome, provision: boolean, keepOpen: boolean) => Promise<void>,
  existingTags: string[] = [],
): Pane {
  const [text, setText] = useState("");
  const [bulkTag, setBulkTag] = useState("");
  // 「顺手配置」记在本地：日常批量入库次次都要，不该次次去勾。
  const [provision, setProvision] = useState(loadAutoProvision);
  const [preview, setPreview] = useState<ImportPreview | null>(null);
  const [parsing, setParsing] = useState(false);
  const [importing, setImporting] = useState(false);
  const [error, setError] = useState<unknown>(null);
  const timer = useRef<number | undefined>(undefined);
  const riskRef = useRef(risk);
  riskRef.current = risk;
  const ids = useId();

  // 边打边解析，但要防抖：粘一份两百行的清单会连着触发一串解析。
  const schedule = useCallback((next: string) => {
    window.clearTimeout(timer.current);
    if (!next.trim()) {
      setPreview(null);
      setParsing(false);
      return;
    }
    setParsing(true);
    timer.current = window.setTimeout(() => {
      accounts
        .parseDump(next, riskRef.current.proxyNodeId.trim() || null)
        .then((p) => {
          setPreview(p);
          setError(null);
        })
        .catch(setError)
        .finally(() => setParsing(false));
    }, 260);
  }, []);

  useEffect(() => () => window.clearTimeout(timer.current), []);

  async function submit() {
    setImporting(true);
    setError(null);
    try {
      const outcome = await accounts.importDump(text, bulkTag.trim() || undefined, {
        proxyNodeId: risk.proxyNodeId.trim() || null,
        autoPinMachineId: risk.autoPinMachineId,
      });
      saveAutoProvision(provision);
      if (outcome.failures.length) {
        // 有几条没进去：原因留在弹窗里给人看；已经进去的那几个照样交给页面收尾（刷新、放进号池）。
        setError(new Error(`${outcome.failures.length} 条没导进去：${outcome.failures.join("；")}`));
        setImporting(false);
        if (outcome.ids.length) await onDone(outcome, provision, true);
        return;
      }
      await onDone(outcome, provision, false);
    } catch (err) {
      setError(err);
      setImporting(false);
    }
  }

  const accepted = preview?.acceptedCount ?? 0;

  const body = (
    <div className="stack" style={{ gap: 12 }}>
      <ImportPanel
        text={text}
        parsing={parsing}
        preview={preview}
        onChange={(next) => {
          setText(next);
          schedule(next);
        }}
      />
      <div className="field">
        <label htmlFor={`${ids}-tag`}>归入分组</label>
        <input
          id={`${ids}-tag`}
          className="input"
          list={`${ids}-tags`}
          value={bulkTag}
          onChange={(e) => setBulkTag(e.target.value)}
          placeholder="可不填；选已有分组或输入新的，如 9.16批次"
        />
        {existingTags.length > 0 ? (
          <datalist id={`${ids}-tags`}>
            {existingTags.map((t) => (
              <option key={t} value={t} />
            ))}
          </datalist>
        ) : null}
        {existingTags.length > 0 ? (
          <div className="chips" style={{ alignItems: "center", marginTop: 6 }}>
            <span className="faint tiny">已有分组</span>
            {existingTags.map((t) => (
              <button
                key={t}
                type="button"
                className={`chip${bulkTag === t ? " is-on" : ""}`}
                aria-pressed={bulkTag === t}
                onClick={() => setBulkTag(bulkTag === t ? "" : t)}
              >
                {t}
              </button>
            ))}
          </div>
        ) : null}
      </div>

      {/* 邮箱 + 一把 access token 的号进来时还不能用：token 是网站 web 型（切号会掉登录）、
          没有保命的 key、按需没开、数据保留没同意、用量是空的。这几件事每次都要做，所以摆在导入这一步。 */}
      <label className="cur-tick-row">
        <input type="checkbox" className="tick" checked={provision} onChange={(e) => setProvision(e.target.checked)} />
        <span className="cur-tick-copy">
          <span>导入后顺手配置这一批</span>
          <span className="cur-tick-hint">
            铸 crsr_ Key → 换桌面 session → 按需开到不封顶 → 开数据保留 → 刷用量。先入库，配置在后台挨着跑，跑的时候看得到进度。
          </span>
        </span>
      </label>

      {/* 解析失败、导入没收下：写在弹窗里，离「导入」键最近的地方。 */}
      <ErrorNote error={error} />
    </div>
  );

  const submit_ = (
    <button
      type="button"
      className="btn btn-primary"
      disabled={importing || parsing || accepted === 0}
      onClick={() => void submit()}
    >
      {importing ? <Spinner /> : null}
      {accepted > 0 ? `导入 ${accepted} 个账号` : "导入"}
    </button>
  );

  return { body, submit: submit_ };
}
