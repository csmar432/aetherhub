/**
 * 账号抽屉的「Grok Bot」页：Bot 通道用**这个** Cursor 账号的 Grok 额度。
 *
 * 本机只落一份凭证，Sand 补丁 / 网关每一发现读它：切号 = 换这份文件，不用重装、不用重启 Cursor。
 *  - 主路：用账号库里它的 refresh token 换（不需要 Grok Bot 客户端）。
 *  - 备路：从 Grok Bot 客户端登着的号生成——只给没 refresh token 的账号兜底。
 *
 * 「用这个号」默认顺带把 Cursor 也切到它（记在 localStorage，关掉就只换凭证）。顺带切的那一下和标题区的
 * 切号同一个规矩：热切按两下（第一下变「确认热切？」，3 秒不点复原），重置机器码、Cursor 没在跑先问一句，
 * 只问一次。让 Grok Bot 客户端改登会退出重启它，先用危险确认框问。
 * 读 Grok Bot 客户端数据要解钥匙串，首次弹系统授权，所以「识别」是显式动作。
 *
 * 几行状态都是 `StatusRow`（是什么 · 现在怎样 · 一枚键），不套框；动作的结果一律 toast。
 */
import { useCallback, useEffect, useState } from "react";
import { errorText, grokbot, perms, switcher } from "../../ipc/api";
import type { Account, GrokBotCuaProbe, GrokBotIdentity, GrokBotStatus } from "../../ipc/types";
import { confirmSwitch, readSwitchPlan, switchAccountIntoCursor, type SwitchPlan } from "../../accounts/switchInto";
import { canUseDashboard, hasLiveAccess } from "../../ui/accounts";
import { confirm } from "../../ui/confirm";
import { timeUntil } from "../../ui/format";
import { Banner, Icon, Spinner } from "../../ui/primitives";
import { shownEmail, useEmailMask } from "../../ui/privacy";
import { canAddToSwitchPool, HOT_SWITCH_ARM_MS, switchConsequence } from "../../ui/switcher";
import { toast } from "../../ui/toast";
import { agoText, DrawerSection } from "./ChatGptProviderParts";
import { StatusRow, useArmed, type RowState } from "./CursorDrawerParts";

const SWITCH_TOO_KEY = "nexus.grokbot.switchCursorToo";

function readSwitchToo(): boolean {
  try {
    return window.localStorage.getItem(SWITCH_TOO_KEY) !== "0";
  } catch {
    return true;
  }
}

type Busy = null | "use" | "identify" | "launch" | "mint" | "renew" | "probe" | "client";

/** 能不能写进 Grok Bot 客户端：有 refresh，或还活着的桌面 session。网站 web 会话一续期就会被踢掉。 */
function canLoginGrokBotClient(account: Account): boolean {
  if (account.status === "dead") return false;
  if (account.hasRefresh) return true;
  return hasLiveAccess(account) && account.accessTokenType === "session";
}

export function GrokBotTab({ account }: { account: Account }) {
  const [masked] = useEmailMask();
  const shown = shownEmail(account.email, masked);
  const [st, setSt] = useState<GrokBotStatus | null>(null);
  /** 第一次读就没读到：整页换成一条带「重试」的状态条，不让它一直转圈。 */
  const [loadError, setLoadError] = useState<unknown>(null);
  const [identity, setIdentity] = useState<GrokBotIdentity | null>(null);
  const [cursorEmail, setCursorEmail] = useState<string | null>(null);
  const [switchToo, setSwitchToo] = useState(readSwitchToo);
  const [busy, setBusy] = useState<Busy>(null);
  const [tccBlocked, setTccBlocked] = useState(false);
  const [showClient, setShowClient] = useState(false);
  const [probe, setProbe] = useState<GrokBotCuaProbe | null>(null);
  /** 这一次顺带切 Cursor 会怎么走（热切 / 重置机器码 / 启动）。打开时读一次，切完再读。 */
  const [plan, setPlan] = useState<SwitchPlan | null>(null);
  const [armed, setArmed] = useArmed();

  const load = useCallback(async () => {
    const [status, overview, cached] = await Promise.all([grokbot.status(), switcher.overview(), grokbot.cuaProbeGet(account.id)]);
    // 真机上它不会是空的；万一读回来是空，按「没读到」处理，别让页签一直转圈。
    if (!status) throw new Error("Grok Bot 的状态读回来是空的");
    setSt(status);
    setCursorEmail(overview?.current?.email?.toLowerCase() ?? null);
    setProbe(cached ?? null);
    setLoadError(null);
  }, [account.id]);

  const firstLoad = useCallback(() => {
    setLoadError(null);
    load().catch((err: unknown) => setLoadError(err));
  }, [load]);

  useEffect(() => {
    firstLoad();
  }, [firstLoad]);

  useEffect(() => {
    let alive = true;
    // 读不到先留空：点下去时会再读一次，那一次还读不到才说出来。
    readSwitchPlan().then(
      (next) => {
        if (alive) setPlan(next);
      },
      () => undefined,
    );
    return () => {
      alive = false;
    };
  }, []);

  // 直连 token 约 10 分钟一换；页停留时每 30 秒刷一次倒计时。后台这一读失败不打扰人，下一轮再读。
  useEffect(() => {
    if (!st?.direct) return;
    const t = window.setInterval(() => void load().catch(() => undefined), 30_000);
    return () => window.clearInterval(t);
  }, [st?.direct, load]);

  useEffect(() => {
    setIdentity(null);
  }, [st?.activeSlot]);

  const mine = account.email.toLowerCase();
  const direct = st?.direct ?? null;
  const directOk = !!direct && (!direct.expired || direct.canRenew);
  const directOwner = direct?.accountEmail?.toLowerCase() ?? null;
  const directIsMine = directOk && directOwner === mine;
  // 换 Grok 额度只要一把活的 access：仅会话的号有效期内也行。切 Cursor 则另说——那要 refresh
  // （`canAddToSwitchPool`），仅会话的号不写登录态，所以这两件事在这里判据不同。
  const canUse = canUseDashboard(account) && account.status !== "dead";
  const cursorIsMine = cursorEmail === mine;
  const switchBlocked = plan?.blockedReason ?? null;
  const willSwitch = switchToo && canUse && canAddToSwitchPool(account) && !cursorIsMine && switchBlocked == null;

  // 条件变了（成了冷切、开始忙、不再顺带切）就撤掉，免得第二下按出另一种切法。
  useEffect(() => {
    if (plan?.kind !== "hot" || busy !== null || !willSwitch) setArmed(false);
  }, [plan?.kind, busy, willSwitch, setArmed]);

  function toggleSwitchToo(next: boolean) {
    setSwitchToo(next);
    try {
      window.localStorage.setItem(SWITCH_TOO_KEY, next ? "1" : "0");
    } catch {
      /* 记不住就当次有效 */
    }
  }

  /** 动作做完重读一遍；读不到就说一句（动作本身已经成了）。 */
  async function refresh() {
    try {
      await load();
    } catch (err) {
      toast.error("没读到最新的 Grok Bot 状态", { detail: err });
    }
  }

  /** 一次动作：转圈 → 重读 → 成功一句话；失败 toast 带原因。`ok` 可以按结果说。 */
  async function act<T>(kind: NonNullable<Busy>, work: () => Promise<T>, msg: { ok: string | ((v: T) => string); error: string }) {
    setBusy(kind);
    let value: T;
    try {
      value = await work();
      setTccBlocked(false);
    } catch (err) {
      const text = errorText(err);
      if (text.includes("Operation not permitted") || text.includes("os error 1")) {
        setTccBlocked(true);
      }
      toast.error(msg.error, { detail: err });
      setBusy(null);
      return;
    }
    await refresh();
    setBusy(null);
    toast.ok(typeof msg.ok === "function" ? msg.ok(value) : msg.ok);
  }

  /**
   * 「用这个号」/「用这个号并切 Cursor」。
   * 只换凭证：一键做完。顺带切 Cursor：和标题区的切号同一个规矩 —— 热切按两下，别的先问一句，只问一次；
   * 问过就执行，`switchAccountIntoCursor(…, { confirmed: true })` 不再问第二遍。
   */
  async function useThis() {
    if (busy !== null) return;
    if (!willSwitch) {
      await act("use", () => grokbot.mintForAccount(account.id), {
        ok: "Bot 通道已换成这个号，下一发生效",
        error: "没能把 Bot 通道换成这个号",
      });
      return;
    }
    let p = plan;
    if (!p) {
      try {
        p = await readSwitchPlan();
        setPlan(p);
      } catch (err) {
        toast.error("读不到 Cursor 的状态，没法切号", { detail: err });
        return;
      }
    }
    if (p.blockedReason) {
      toast.error("现在不能切号", { detail: p.blockedReason });
      return;
    }
    if (p.kind === "hot") {
      if (!armed) {
        setArmed(true);
        return;
      }
      setArmed(false);
    } else if (!(await confirmSwitch(shown, p))) {
      return;
    }

    setBusy("use");
    try {
      await grokbot.mintForAccount(account.id);
    } catch (err) {
      // 第一步就没成：Cursor 也不动，免得两边换了一半。
      toast.error("没能把 Bot 通道换成这个号，Cursor 也没切", { detail: err });
      setBusy(null);
      return;
    }
    try {
      const outcome = await switchAccountIntoCursor(account, { confirmed: true });
      toast.ok(`Bot 通道已换成这个号，Cursor 已切到 ${shownEmail(outcome?.email || account.email, masked)}`);
    } catch (err) {
      toast.error("Bot 通道已换好，但切号失败", { detail: err });
    }
    // 切完 Cursor 就在跑了，下一次的切法可能不一样了。
    void readSwitchPlan().then(setPlan, () => undefined);
    await refresh();
    setBusy(null);
  }

  /** 让 Grok Bot 客户端改登这个号：它在跑就会被退出重启，正在跑的任务会断 —— 先问一句。 */
  async function loginClient() {
    const running = Boolean(st?.app.running);
    const ok = await confirm(
      running
        ? `会退出并重启 Grok Bot 客户端，改登 ${shown}。客户端里正在跑的任务会被打断。`
        : `会改写 Grok Bot 客户端的登录，下次打开就是 ${shown}。`,
      { title: "让 Grok Bot 改登这个号？", okLabel: running ? "重启并改登" : "改登", danger: running },
    );
    if (!ok) return;
    await act(
      "client",
      async () => {
        await grokbot.switchClient(account.id);
        setIdentity(await grokbot.identify());
      },
      { ok: `Grok Bot 客户端已改登 ${shown}`, error: "没能让 Grok Bot 改登这个号" },
    );
  }

  if (loadError != null) {
    return (
      <Banner
        tone="bad"
        title="读不到 Grok Bot 的状态"
        hint={errorText(loadError)}
        action={
          <button type="button" className="btn btn-sm" onClick={firstLoad}>
            重试
          </button>
        }
      />
    );
  }

  if (!st) {
    return (
      <p className="cdr-wait">
        <Spinner />
        正在读 Grok Bot 的状态…
      </p>
    );
  }

  const app = st.app;
  const activeEmail = (identity?.email ?? st.activeEmail)?.toLowerCase() ?? null;
  const clientIsThis = activeEmail === mine;
  /** 别的号的邮箱：等宽字，跟全局打码走。 */
  const other = (e: string) => <span className="mono">{shownEmail(e, masked)}</span>;

  async function runProbe() {
    setBusy("probe");
    let r: GrokBotCuaProbe;
    try {
      r = await grokbot.cuaProbe(account.id);
    } catch (err) {
      toast.error("没测成 4.7 灰度", { detail: err });
      setBusy(null);
      return;
    }
    setProbe(r);
    setBusy(null);
    if (r.hasGrok47) toast.ok("这个号有 Grok 4.7");
    else if (r.resolvedModel) toast.ok(`这个号没有 4.7，落到 ${r.resolvedModel}`);
    else toast.error("没测出落到哪个模型", { detail: r.error ?? undefined });
  }

  const useTitle = !canUse
    ? account.status === "dead"
      ? "这个号已失效"
      : account.hasAccess
        ? "session token 已过期，到凭证页粘一份新的"
        : "需要 refresh token"
    : armed
      ? `${HOT_SWITCH_ARM_MS / 1000} 秒内再点一下执行`
      : willSwitch
        ? [
            "换成这个号的 Grok 额度，并把 Cursor 切到它。",
            plan ? switchConsequence(plan.kind, plan.cursorRunning) : "",
            plan?.kind === "hot" ? "点两下执行。" : "",
          ].join("")
        : "换成这个号的 Grok 额度，下一发生效；不用重启 Cursor";

  const useKey = (
    <button
      type="button"
      className={`btn btn-sm cdr-arm${armed ? " is-armed" : ""}`}
      disabled={busy !== null || !canUse}
      title={useTitle}
      aria-live="polite"
      onClick={() => void useThis()}
    >
      {busy === "use" ? <Spinner /> : null}
      {armed ? "确认热切？" : willSwitch ? "用这个号并切 Cursor" : "用这个号"}
    </button>
  );

  const probeAgo = probe ? agoText(new Date(probe.probedAtMs).toISOString()) : "";
  const probeState: RowState = probe?.hasGrok47 ? "live" : probe?.resolvedModel ? "in" : probe ? "warn" : "none";

  return (
    <div className="cdr-pane">
      {tccBlocked ? (
        <Banner
          tone="warn"
          title="需要 macOS「完全磁盘访问权限」才能读取 Grok Bot 登录态"
          hint="检测到 Operation not permitted (os error 1)。点右侧打开系统设置，勾选 AetherHub（若已勾选，先取消再重新勾选），然后重试。"
          action={
            <button
              type="button"
              className="btn btn-sm btn-primary"
              onClick={() => void perms.openSettings("full_disk_access")}
            >
              <Icon name="external" size={13} />
              打开完全磁盘访问权限
            </button>
          }
        />
      ) : null}
      <DrawerSection title="Grok 额度" aside="换凭证下一发生效，不用重启 Cursor">
        <div className="cdr-rows">
          <StatusRow
            label="Bot 通道"
            value={
              directIsMine
                ? direct!.expired
                  ? "这个号 · 下一发自动续"
                  : `这个号 · ${timeUntil(direct!.expiresAtMs)}续`
                : directOk
                  ? direct!.accountEmail
                    ? other(direct!.accountEmail)
                    : "另一个号"
                  : "未设置"
            }
            state={directIsMine ? "live" : directOk ? "in" : "none"}
            action={
              directIsMine ? (
                direct!.canRenew ? (
                  <button
                    type="button"
                    className="btn btn-sm btn-quiet"
                    disabled={busy !== null}
                    onClick={() => void act("renew", () => grokbot.renewDirect(), { ok: "Bot 通道凭证已续上", error: "没续上 Bot 通道凭证" })}
                  >
                    {busy === "renew" ? <Spinner /> : "续一次"}
                  </button>
                ) : null
              ) : (
                useKey
              )
            }
          />
          <StatusRow
            label="Cursor 登录"
            value={cursorIsMine ? "这个号" : cursorEmail ? other(cursorEmail) : "未登录"}
            state={cursorIsMine ? "live" : cursorEmail ? "in" : "none"}
            action={
              cursorIsMine ? null : !canAddToSwitchPool(account) ? (
                <span
                  className="cdr-row-note"
                  title={account.hasRefresh ? "这个号已失效" : "只有 session token 的号不写 Cursor 登录态：续期会失败并掉登录。Grok 额度仍能换。"}
                >
                  不可切
                </span>
              ) : switchBlocked ? (
                <span className="cdr-row-note" title={switchBlocked}>
                  现在切不了
                </span>
              ) : (
                <label className="cdr-check">
                  <input type="checkbox" className="tick" checked={switchToo} disabled={busy !== null} onChange={(e) => toggleSwitchToo(e.target.checked)} />
                  同时切 Cursor
                </label>
              )
            }
          />
          <StatusRow
            label="客户端登录"
            value={
              !app.installed
                ? "未安装"
                : clientIsThis
                  ? "这个号"
                  : activeEmail
                    ? other(activeEmail)
                    : app.signedIn === false
                      ? "未登录"
                      : "未识别"
            }
            state={clientIsThis ? "live" : activeEmail ? "in" : "none"}
            action={
              clientIsThis ? null : (
                <button
                  type="button"
                  className="btn btn-sm"
                  disabled={busy !== null || !app.installed || !canLoginGrokBotClient(account)}
                  title={
                    !app.installed
                      ? "先安装 Grok Bot"
                      : account.status === "dead"
                        ? "这个号已失效"
                        : account.hasRefresh
                          ? "退出并重启 Grok Bot，让客户端改登这个号"
                          : account.accessTokenType === "web"
                            ? "网站会话不能直接登进 Grok Bot。先到「凭证与配置」换成桌面 session，或授权一次拿到 refresh_token"
                            : hasLiveAccess(account)
                              ? "退出并重启 Grok Bot。仅会话的桌面 token 会同时写进 refresh 那一格"
                              : "需要 refresh_token，或一把还没过期的桌面 session"
                  }
                  onClick={() => void loginClient()}
                >
                  {busy === "client" ? <Spinner /> : null}
                  登录这个号
                </button>
              )
            }
          />
          <StatusRow
            label="4.7 灰度"
            value={
              probe == null ? (
                "未检测"
              ) : probe.hasGrok47 ? (
                <>
                  有 · <span className="mono">{probe.resolvedModel ?? "grok-4.7"}</span> · {probeAgo}
                </>
              ) : probe.resolvedModel ? (
                <>
                  没有，落到 <span className="mono">{probe.resolvedModel}</span> · {probeAgo}
                </>
              ) : (
                `没测出来 · ${probeAgo}`
              )
            }
            state={probeState}
            title={probe?.error ?? undefined}
            action={
              <button
                type="button"
                className="btn btn-sm btn-quiet"
                disabled={busy !== null || !canUse}
                title={
                  canUse
                    ? "打一发 sand-cua，等到真正的落点（4.7 / luna）再挂断。不覆盖本机正在用的凭证；会唤醒这个号的 Box。"
                    : account.status === "dead"
                      ? "这个号已失效"
                      : "需要 refresh token 或未过期的 session"
                }
                onClick={() => void runProbe()}
              >
                {busy === "probe" ? <Spinner /> : probe ? "再测" : "检测"}
              </button>
            }
          />
        </div>
      </DrawerSection>

      {/* 备路：没有 refresh 的号才常用到，平时收成一枚轻键。 */}
      {!canUse || showClient ? (
        <DrawerSection title="从 Grok Bot 客户端取" aside="给没有 refresh_token 的号兜底">
          <p className="cgp-none">
            用 Grok Bot 客户端此刻登着的号生成 Bot 通道凭证，客户端登着的得是这个号。不确定就先「识别」一下，首次会弹系统授权。
          </p>
          <div className="cdr-acts">
            {app.installed && app.signedIn !== false ? (
              <button
                type="button"
                className="btn btn-sm"
                disabled={busy !== null}
                title="读取系统凭证存储（macOS 钥匙串 / Windows DPAPI）看客户端登着谁；首次可能弹系统授权"
                onClick={() =>
                  void act(
                    "identify",
                    async () => {
                      const id = await grokbot.identify();
                      setIdentity(id);
                      return id;
                    },
                    { ok: (id) => (id.email ? `客户端登着 ${shownEmail(id.email, masked)}` : "客户端没登着号"), error: "没能识别客户端登着谁" },
                  )
                }
              >
                {busy === "identify" ? <Spinner /> : null}
                识别
              </button>
            ) : null}
            {clientIsThis ? (
              <button
                type="button"
                className="btn btn-sm"
                disabled={busy !== null}
                title="用客户端登着的这个号生成凭证"
                onClick={() => void act("mint", () => grokbot.mintDirect(), { ok: "已用客户端登着的号生成 Bot 通道凭证", error: "没能从客户端生成凭证" })}
              >
                {busy === "mint" ? <Spinner /> : null}
                生成凭证
              </button>
            ) : (
              <button
                type="button"
                className="btn btn-sm btn-quiet"
                disabled={busy !== null}
                title={app.installed ? "打开 Grok Bot" : "到 x.ai/bot 下载"}
                onClick={() =>
                  void act("launch", () => grokbot.launch(), {
                    ok: app.installed ? "已打开 Grok Bot" : "已打开 Grok Bot 的下载页",
                    error: "没能打开 Grok Bot",
                  })
                }
              >
                {busy === "launch" ? <Spinner /> : <Icon name="external" size={13} />}
                {app.installed ? "打开 Grok Bot" : "下载 Grok Bot"}
              </button>
            )}
          </div>
        </DrawerSection>
      ) : (
        <div className="cdr-acts">
          <button type="button" className="btn btn-sm btn-quiet" onClick={() => setShowClient(true)}>
            从 Grok Bot 客户端取…
          </button>
        </div>
      )}
    </div>
  );
}
