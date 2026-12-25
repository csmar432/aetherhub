/**
 * Grok Bot 客户端切号 / 注入页 —— 直接把 Cursor 账号库中的号写入本机 Grok Bot 客户端并重启登录。
 *
 * 复用统一 `AccountCard`（含 Bot 周额与重置倒计时），不包含已淘汰的「Bot 通道」与「4.7 灰度」。
 */
import { useCallback, useEffect, useMemo, useState } from "react";
import { AccountCard } from "../../accounts/AccountCard";
import { AccountInspector } from "../../accounts/AccountInspector";
import { createCursorAccountView } from "../../accounts/model";
import { accounts, grokbot, switcher } from "../../ipc/api";
import type { Account, GrokBotIdentity, GrokBotStatus } from "../../ipc/types";
import { go, type Route } from "../../shell/nav";
import { hasLiveAccess } from "../../ui/accounts";
import { confirm } from "../../ui/confirm";
import { Banner, Empty, ErrorNote, Icon, Spinner } from "../../ui/primitives";
import { shownEmail, useEmailMask } from "../../ui/privacy";
import { toast } from "../../ui/toast";
import { accountsChanged } from "./platformCounts";
import "../cursor.css";

function canLoginGrokBotClient(account: Account): boolean {
  if (account.status === "dead" || account.archivedAt) return false;
  if (account.hasRefresh) return true;
  return hasLiveAccess(account) && account.accessTokenType === "session";
}

function blockReason(account: Account, installed: boolean): string | null {
  if (!installed) return "本机未安装 Grok Bot 客户端";
  if (account.status === "dead") return "这个号已失效";
  if (account.hasRefresh) return null;
  if (hasLiveAccess(account) && account.accessTokenType === "session") return null;
  if (account.accessTokenType === "web") {
    return "网站会话（type=web）不能直接登录 Grok Bot，请先在 IDE 切号转为桌面会话或授权";
  }
  return "需要 refresh_token，或一把尚未过期的桌面 session";
}

export function GrokBotSwitchPage({ onGo }: { onGo: (r: Route) => void }) {
  const [masked] = useEmailMask();
  const show = (e: string) => shownEmail(e, masked);

  const [list, setList] = useState<Account[]>([]);
  const [inCursor, setInCursor] = useState<string | null>(null);
  const [status, setStatus] = useState<GrokBotStatus | null>(null);
  const [identity, setIdentity] = useState<GrokBotIdentity | null>(null);
  const [loaded, setLoaded] = useState(false);
  const [error, setError] = useState<unknown>(null);
  const [busyId, setBusyId] = useState<string | null>(null);
  const [busyAction, setBusyAction] = useState<null | "identify" | "launch" | "import">(null);
  const [openId, setOpenId] = useState<string | null>(null);

  const reload = useCallback(async () => {
    try {
      const [accts, gbStatus, ov] = await Promise.all([
        accounts.list(),
        grokbot.status().catch(() => null),
        switcher.overview().catch(() => null),
      ]);
      setList(accts.filter((a) => !a.archivedAt));
      setStatus(gbStatus);
      setInCursor(ov?.current?.email?.toLowerCase() ?? null);
      setError(null);
    } catch (err) {
      setError(err);
    } finally {
      setLoaded(true);
    }
  }, []);

  useEffect(() => {
    void reload();
  }, [reload]);

  const activeClientEmail = (identity?.email ?? status?.activeEmail ?? null)?.toLowerCase() ?? null;
  const installed = status?.app.installed ?? false;
  const running = status?.app.running ?? false;

  const sortedList = useMemo(() => {
    return [...list].sort((a, b) => {
      const aCur = activeClientEmail != null && a.email.toLowerCase() === activeClientEmail ? 0 : 1;
      const bCur = activeClientEmail != null && b.email.toLowerCase() === activeClientEmail ? 0 : 1;
      if (aCur !== bCur) return aCur - bCur;
      const aCan = canLoginGrokBotClient(a) ? 0 : 1;
      const bCan = canLoginGrokBotClient(b) ? 0 : 1;
      if (aCan !== bCan) return aCan - bCan;
      const aBot = a.usage?.bot?.access === "blocked" ? 102 : (a.usage?.bot?.percentUsed ?? 101);
      const bBot = b.usage?.bot?.access === "blocked" ? 102 : (b.usage?.bot?.percentUsed ?? 101);
      if (aBot !== bBot) return aBot - bBot;
      return a.email.localeCompare(b.email);
    });
  }, [list, activeClientEmail]);

  const openAccount = useMemo(
    () => (openId ? list.find((a) => a.id === openId) ?? null : null),
    [list, openId],
  );

  async function handleIdentify() {
    setBusyAction("identify");
    try {
      const id = await grokbot.identify();
      setIdentity(id);
      if (id.email) {
        toast.ok(`Grok Bot 当前登着 ${show(id.email)}`);
      } else {
        toast.info("本机 Grok Bot 客户端当前未登录账号");
      }
      await reload();
    } catch (err) {
      toast.error("识别 Grok Bot 当前登录失败", { detail: err });
    } finally {
      setBusyAction(null);
    }
  }

  async function handleLaunch() {
    setBusyAction("launch");
    try {
      await grokbot.launch();
      toast.ok(installed ? "已打开 Grok Bot 客户端" : "已打开 Grok Bot 下载页");
      await reload();
    } catch (err) {
      toast.error("没能打开 Grok Bot 客户端", { detail: err });
    } finally {
      setBusyAction(null);
    }
  }

  async function handleImportActive() {
    setBusyAction("import");
    try {
      const imported = await grokbot.importActiveAccount();
      accountsChanged();
      toast.ok(`已从 Grok Bot 导入 ${show(imported.email)}`);
      await reload();
    } catch (err) {
      toast.error("从 Grok Bot 导入账号失败", { detail: err });
    } finally {
      setBusyAction(null);
    }
  }

  async function handleLoginClient(account: Account) {
    const reason = blockReason(account, installed);
    if (reason) {
      toast.error("暂时不能登录到 Grok Bot", { detail: reason });
      return;
    }
    const ok = await confirm(
      `会把本机 Grok Bot 客户端的当前登录替换为 ${show(account.email)}。${
        running ? "Grok Bot 正在运行，将先退出再重新拉起。" : "写入完成后将自动拉起 Grok Bot。"
      }`,
      {
        title: "登录到 Grok Bot 客户端",
        okLabel: "立即登录并启动",
        danger: true,
      },
    );
    if (!ok) return;

    setBusyId(account.id);
    try {
      await grokbot.switchClient(account.id);
      setIdentity({ email: account.email, name: null, subject: null, hasRefresh: account.hasRefresh });
      toast.ok(`Grok Bot 已切换登录：${show(account.email)}`);
      await reload();
    } catch (err) {
      toast.error("注入登录 Grok Bot 客户端失败", { detail: err });
    } finally {
      setBusyId(null);
    }
  }

  const busy = busyId !== null || busyAction !== null;

  return (
    <div className="cx">
      <div className="section-head" style={{ marginTop: 0 }}>
        <div className="page-title-line">
          <h2>Grok Bot 客户端切号</h2>
          {loaded ? <span className="page-title-meta">{sortedList.length} 个可用候选</span> : null}
        </div>
        <div className="row" style={{ gap: 8 }}>
          <button
            type="button"
            className="btn btn-sm"
            disabled={busy || !installed}
            title="读取系统凭证存储（macOS 钥匙串 / Windows DPAPI）识别当前登着哪个号；首次可能弹系统授权"
            onClick={() => void handleIdentify()}
          >
            {busyAction === "identify" ? <Spinner /> : <Icon name="refresh" size={13} />}
            识别当前登录
          </button>
          <button
            type="button"
            className="btn btn-sm"
            disabled={busy || !installed}
            title="将本机 Grok Bot 客户端当前已登录账号导入到 Cursor 账号库"
            onClick={() => void handleImportActive()}
          >
            {busyAction === "import" ? <Spinner /> : <Icon name="download" size={13} />}
            导入当前号
          </button>
          <button
            type="button"
            className="btn btn-sm"
            disabled={busy}
            onClick={() => void handleLaunch()}
          >
            {busyAction === "launch" ? <Spinner /> : <Icon name="external" size={13} />}
            {installed ? "打开 Grok Bot" : "下载 Grok Bot"}
          </button>
        </div>
      </div>

      <ErrorNote error={error} onRetry={() => void reload()} />

      {loaded && !installed ? (
        <div style={{ marginBottom: 14 }}>
          <Banner
            tone="warn"
            title="本机尚未检测到 Grok Bot 客户端"
            hint="安装 Grok Bot 桌面客户端后，即可在这里把任意 Cursor 账号直接注入登录到 Grok Bot。"
            action={
              <button type="button" className="btn btn-sm" onClick={() => void handleLaunch()}>
                前往下载
              </button>
            }
          />
        </div>
      ) : null}

      <section className="cx-id" aria-label="Grok Bot 客户端当前登录">
        <div className="cx-id-main">
          <div className="cx-id-cap">
            <span>Grok Bot 客户端</span>
            {status ? (
              <span className={`cx-live${running ? " is-on" : ""}`}>
                <i aria-hidden />
                {!installed
                  ? "未安装"
                  : running
                    ? `运行中${status.app.appVersion ? ` · v${status.app.appVersion}` : ""}`
                    : `未运行${status.app.appVersion ? ` · v${status.app.appVersion}` : ""}`}
              </span>
            ) : null}
          </div>
          <div className="cx-id-line">
            {activeClientEmail ? (
              <span className="cx-id-email mono selectable">{show(activeClientEmail)}</span>
            ) : (
              <span className="cx-id-email is-none">
                {!loaded
                  ? "—"
                  : !installed
                    ? "未检测到 Grok Bot.app"
                    : status?.app.signedIn === false
                      ? "Grok Bot 当前未登录"
                      : "未识别（点右上角「识别当前登录」查看，或直接点击下方账号注入）"}
              </span>
            )}
          </div>
        </div>
      </section>

      {!loaded ? (
        <div className="accts">
          <div className="skeleton" style={{ height: 120 }} />
          <div className="skeleton" style={{ height: 120 }} />
        </div>
      ) : sortedList.length === 0 ? (
        <Empty
          title="暂无 Cursor 账号"
          action={
            <button type="button" className="btn btn-sm btn-primary" onClick={() => onGo(go("accounts"))}>
              <Icon name="plus" size={13} />
              前往账号库添加
            </button>
          }
        >
          在「账号库」导入或授权 Cursor 账号后，就能在这里一键注入登录到本机 Grok Bot 客户端。
        </Empty>
      ) : (
        <div className="accts">
          {sortedList.map((account) => {
            const isCurrent = activeClientEmail != null && account.email.toLowerCase() === activeClientEmail;
            const reason = blockReason(account, installed);
            const isRowBusy = busyId === account.id;
            return (
              <AccountCard
                key={account.id}
                view={createCursorAccountView({
                  label: account.email,
                  displayLabel: show(account.email),
                  managed: account,
                  placement: { kind: "switcher", label: "Grok Bot 切号" },
                })}
                current={isCurrent}
                currentLabel="Bot 当前登录"
                highlighted={openId === account.id}
                dimmed={reason !== null && !isCurrent}
                onOpen={() => setOpenId(account.id)}
                actions={
                  isCurrent ? (
                    <button type="button" className="btn btn-sm" disabled>
                      当前登录
                    </button>
                  ) : (
                    <button
                      type="button"
                      className="btn btn-sm"
                      disabled={busy || reason !== null}
                      title={reason ?? "写入该账号登录态到本机 Grok Bot 客户端并重启"}
                      onClick={(e) => {
                        e.stopPropagation();
                        void handleLoginClient(account);
                      }}
                    >
                      {isRowBusy ? <Spinner /> : null}
                      登录到 Grok Bot
                    </button>
                  )
                }
              />
            );
          })}
        </div>
      )}

      {openAccount ? (
        <AccountInspector
          view={createCursorAccountView({
            label: openAccount.email,
            displayLabel: show(openAccount.email),
            managed: openAccount,
            placement: { kind: "switcher", label: "Grok Bot 切号" },
          })}
          inCursor={inCursor != null && openAccount.email.toLowerCase() === inCursor}
          onClose={() => setOpenId(null)}
          onChanged={async () => {
            setIdentity(null);
            await reload();
          }}
        />
      ) : null}
    </div>
  );
}
