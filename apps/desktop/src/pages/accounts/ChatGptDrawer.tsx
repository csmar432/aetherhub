/**
 * ChatGPT 账号详情抽屉（`AccountInspector` 打开它）。
 *
 * 标题区：身份、档位、健康度、备注，和三件最常按的事 —— 刷新用量、重新授权、「用这个」。
 * 下面先答「网关会不会用它」（通道一节，能就地放进 / 拿出来），再分两页：
 * - 概览与用量：Codex / Spark 各窗口用了多少、几时重置，本地网关的账本，订阅到期与续费；
 * - 凭证与配置：工作区、用户 / 账号 ID，refresh / access token 的状态。
 * 页脚：什么时候加的；暂停 / 启用；两步删除。
 *
 * 动作直接调 API，不走 Inspector 传进来的那几个回调：那几个把错误收进 `actionError` 再画成
 * 横幅，这里要按结果给一句 toast（成功一句话、失败带原因）。做完照旧调 `onReload` 让页面重读。
 * 没有标价和发票：Codex OAuth 打不开 ChatGPT 的 Stripe 门户。
 */
import { useEffect, useRef, useState } from "react";
import type { ChatGptAccountView } from "../../accounts/model";
import { channelsOfAccount, isCurrentIn } from "./channelPlacement";
import { chatgpt as chatgptApi } from "../../ipc/api";
import type { ChatGptAccount, CodexDeviceIds, CodexSwitchStatus } from "../../ipc/types";
import { gatewayChanged } from "../../relay/gatewayBus";
import { useRelay } from "../../relay/useRelay";
import { VendorLogo } from "../../relay/VendorLogo";
import { confirm } from "../../ui/confirm";
import { timeUntil } from "../../ui/format";
import { CopyButton, Drawer, Health, Icon, Spinner, Banner } from "../../ui/primitives";
import { shownEmail, useEmailMask } from "../../ui/privacy";
import { Tabs } from "../../ui/Segmented";
import { toast } from "../../ui/toast";
import { meterColor, meterWidth, pctText, shortDateTime } from "../../ui/usage";
import { NoteLine } from "./AccountDrawer";
import { AccountRiskSection } from "./AccountRiskSection";
import { agoText, DrawerChannels, DrawerFoot, DrawerSection } from "./ChatGptProviderParts";
import { exportAccountsJson } from "./jsonExport";
import { accountsChanged } from "./platformCounts";
import {
  chatgptActiveText,
  chatgptExpiresMs,
  chatgptHasCredits,
  chatgptOrgLabel,
  chatgptPeriodLabel,
  chatgptPlanLabel,
  chatgptProblem,
  chatgptRenewText,
  chatgptSubscriptionExpired,
  chatgptSubscriptionText,
  chatgptTrafficText,
  chatgptUsable,
  chatgptWindowViews,
  labelOf,
  planClass,
} from "./chatgpt";
import "./acct-chatgpt-provider.css";

type Tab = "usage" | "creds";

const TABS: Array<{ value: Tab; label: string }> = [
  { value: "usage", label: "概览与用量" },
  { value: "creds", label: "凭证与配置" },
];

export function ChatGptDrawer({
  view,
  refreshing,
  actionError,
  onClose,
  onRefresh: _onRefresh,
  onAuthorize,
  onSaveNote: _onSaveNote,
  onEnable: _onEnable,
  onUse: _onUse,
  onRemove: _onRemove,
  onReload,
}: {
  view: ChatGptAccountView;
  refreshing: boolean;
  actionError?: unknown;
  onClose: () => void;
  onRefresh: () => void;
  onAuthorize: () => void;
  onSaveNote: (note: string) => Promise<void>;
  onEnable: (on: boolean) => Promise<void>;
  onUse: () => Promise<void>;
  onRemove: () => Promise<void>;
  onReload: () => Promise<void>;
}) {
  const [tab, setTab] = useState<Tab>("usage");
  const [busy, setBusy] = useState<"refresh" | "use" | "codex" | "restore" | null>(null);
  const [codexStatus, setCodexStatus] = useState<CodexSwitchStatus | null>(null);
  const [deviceIds, setDeviceIds] = useState<CodexDeviceIds | null>(null);
  const [masked] = useEmailMask();
  // 通道成员和「正在用」都看网关快照。抽屉开着时网关还在接请求，跟着轮询，别让绿点停在打开那一刻。
  const relay = useRelay({ pollMs: 5000 });
  const status = relay.gateway;
  const account = view.managed;
  const shown = shownEmail(view.label, masked);
  const usable = chatgptUsable(account);
  const problem = chatgptProblem(account);
  const plan = chatgptPlanLabel(account.planType);
  const planCls = planClass(account.planType);
  const remain = chatgptSubscriptionText(account.billing);
  const mine = channelsOfAccount(status, "chatgpt", account.id);
  const isLive = mine.some((c) => isCurrentIn(c, account.id));
  const refreshingNow = refreshing || busy === "refresh";

  // 外层控制器的错误（现在只剩 onReload 那一条路会写它）照样说出来，不吞。
  useEffect(() => {
    if (actionError) toast.error("操作没成功", { detail: actionError });
  }, [actionError]);

  const activeAccountIdRef = useRef(account.id);
  activeAccountIdRef.current = account.id;

  async function loadCodexState(targetId = account.id) {
    try {
      const [st, dev] = await Promise.all([
        chatgptApi.codexStatus(),
        chatgptApi.codexDeviceIds(targetId),
      ]);
      if (activeAccountIdRef.current !== targetId) return;
      setCodexStatus(st);
      setDeviceIds(dev);
    } catch {
      if (activeAccountIdRef.current === targetId) {
        setDeviceIds(null);
      }
    }
  }

  useEffect(() => {
    setDeviceIds(null);
    void loadCodexState(account.id);
  }, [account.id, account.updatedAt]);

  const isCodexActive =
    Boolean(codexStatus?.activeAccountRef) &&
    codexStatus?.activeAccountRef === account.accountRef;

  async function switchCodex(options?: { forceRefresh?: boolean; rotateDeviceId?: boolean }) {
    if (options?.rotateDeviceId) {
      const ok = await confirm(
        "将为该账号生成并绑定一套全新的固定机器码（CLI installation_id + Codex 桌面端执行器 ID），并自动刷新 Token 与备份当前 auth.json。",
        { title: `重置 ${shown} 的固定机器码并切号？`, okLabel: "重置并切号" },
      );
      if (!ok) return;
    }
    setBusy("codex");
    try {
      const targetId = account.id;
      const out = await chatgptApi.codexSwitch(targetId, {
        forceRefresh: options?.forceRefresh ?? true,
        rotateDeviceId: options?.rotateDeviceId ?? false,
        clearModelsCache: true,
        autoRestartDesktop: true,
      });
      await loadCodexState(targetId);
      await onReload();
      const shortId = out.deviceIds.installationId.slice(0, 8);
      const restartedTxt = out.desktopRestarted ? " · 已冷切并重启桌面端" : "";
      if (out.warning) {
        toast.info(`已冷切本机 Codex（机器码 ${shortId}…${restartedTxt}）`, { detail: out.warning });
      } else {
        toast.ok(
          `已冷切本机 Codex：${shown}（${out.refreshedToken ? "已刷新 Token · " : ""}机器码 ${shortId}…${restartedTxt}）`,
        );
      }
    } catch (err) {
      toast.error("切到本机 Codex 失败", { detail: err });
    } finally {
      setBusy(null);
    }
  }

  async function restoreCodex() {
    const ok = await confirm(
      "将恢复首次切号前保存的原始 ~/.codex/auth.json 与原始机器码（不动 config.toml 与历史会话）。",
      { title: "还原切号前的原始 Codex 状态？", okLabel: "还原" },
    );
    if (!ok) return;
    setBusy("restore");
    try {
      const st = await chatgptApi.codexRestore();
      setCodexStatus(st);
      toast.ok("已还原切号前的原始 Codex 登录态与机器码");
    } catch (err) {
      toast.error("还原失败", { detail: err });
    } finally {
      setBusy(null);
    }
  }

  async function statusChanged() {
    await relay.reload();
    gatewayChanged();
  }

  async function refreshUsage() {
    setBusy("refresh");
    try {
      await chatgptApi.refreshUsage(account.id);
      await onReload();
      toast.ok("已刷新用量");
    } catch (err) {
      toast.error("用量没刷成", { detail: err });
    } finally {
      setBusy(null);
    }
  }

  async function useIt() {
    setBusy("use");
    try {
      const next = await chatgptApi.setCurrent(labelOf(account));
      gatewayChanged();
      await onReload();
      if (channelsOfAccount(next, "chatgpt", account.id).some((c) => isCurrentIn(c, account.id))) {
        toast.ok(`网关现在用 ${shown}`);
      } else {
        toast.info("网关这会儿还在用别的号", { detail: "它此刻接不了请求（暂停、冷却或额度到线），恢复后才会轮到它。" });
      }
    } catch (err) {
      toast.error("没能让网关改用它", { detail: err });
    } finally {
      setBusy(null);
    }
  }

  async function saveNote(note: string) {
    try {
      await chatgptApi.setNote(account.id, note || null);
      await onReload();
      toast.ok(note ? "备注已保存" : "已清空备注");
    } catch (err) {
      toast.error("备注没保存上", { detail: err });
    }
  }

  async function setEnabled(on: boolean) {
    if (!on && isLive) {
      const ok = await confirm("网关正在用它。暂停后下一个请求会换号，进行中的对话会丢上游缓存。", {
        title: `暂停 ${shown}？`,
        okLabel: "暂停",
        danger: true,
      });
      if (!ok) return;
    }
    try {
      await chatgptApi.setEnabled(account.id, on);
      gatewayChanged();
      await onReload();
      // 「回到接力里」只对已经在通道里的号成立；没进通道的启用了网关也还不会用它。
      toast.ok(on ? (mine.length ? "已启用，它回到接力里了" : "已启用") : "已暂停，网关不会再用它");
    } catch (err) {
      toast.error(on ? "没能启用" : "没能暂停", { detail: err });
    }
  }

  async function remove() {
    try {
      await chatgptApi.remove(account.id);
    } catch (err) {
      toast.error("没能删除", { detail: err });
      throw err;
    }
    toast.ok(`已删除 ${shown}`);
    accountsChanged();
    gatewayChanged();
    onClose();
    await onReload();
  }

  const useKey = !usable ? null : isLive ? (
    <button type="button" className="btn btn-sm dr-cta" disabled title="网关此刻正用着这个号">
      <Icon name="gateway" size={13} />
      网关正在用
    </button>
  ) : (
    <button
      type="button"
      className="btn btn-sm btn-primary dr-cta"
      disabled={busy !== null || !account.enabled || mine.length === 0}
      title={
        !account.enabled
          ? "它暂停着：先在页脚启用"
          : mine.length === 0
            ? "先把它放进一条通道"
            : "让网关在它所在的通道里先用它"
      }
      onClick={() => void useIt()}
    >
      {busy === "use" ? <Spinner /> : <Icon name="gateway" size={13} />}
      用这个
    </button>
  );

  const head = (
    <div className="dr-id">
      <div className="dr-title">
        <VendorLogo vendor="openai" size={18} />
        <span className="dr-email selectable truncate" title={shown}>
          {shown}
        </span>
        <CopyButton value={view.label} icon label="复制账号" />
      </div>
      <div className="dr-badges">
        {plan && planCls ? <span className={planCls}>{plan}</span> : null}
        <span className="dr-meta">
          {problem ? <Health tone={problem.tone}>{problem.label}</Health> : null}
          {!account.enabled ? <span>已暂停</span> : null}
          <span>{chatgptOrgLabel(account.organizationTitle)}</span>
          {remain ? <span>{remain}</span> : null}
        </span>
      </div>
      <NoteLine key={account.id} note={account.note ?? ""} onSave={saveNote} />
      <div className="dr-actions">
        {usable ? (
          <>
            <button
              type="button"
              className="btn btn-sm btn-icon btn-soft"
              data-tip={refreshingNow ? "刷新中…" : "刷新用量"}
              aria-label="刷新用量"
              disabled={refreshingNow}
              onClick={() => void refreshUsage()}
            >
              <Icon name="refresh" size={14} className={refreshingNow ? "is-spinning" : undefined} />
            </button>
            <button type="button" className="btn btn-sm btn-soft" onClick={onAuthorize}>
              <Icon name="external" size={13} />
              重新授权
            </button>
            <button
              type="button"
              className="btn btn-sm btn-soft"
              disabled={busy !== null || !account.enabled}
              title={
                !account.enabled
                  ? "账号已暂停：先在页脚启用后再切号"
                  : isCodexActive
                    ? "本机 ~/.codex/auth.json 当前已是此号；点击可刷新 Token 并同步其固定机器码"
                    : "自动刷新 Token、备份原状态、写入 ~/.codex/auth.json 并应用该号专属固定机器码"
              }
              onClick={() => void switchCodex({ forceRefresh: true })}
            >
              {busy === "codex" ? <Spinner /> : <Icon name="switch" size={13} />}
              {isCodexActive ? "刷新并冷切 Codex" : "冷切本机 Codex"}
            </button>
            <button
              type="button"
              className="btn btn-sm btn-soft"
              title="导出为 Codex CLI ~/.codex/auth.json"
              onClick={() =>
                void exportAccountsJson({
                  platform: "chatgpt",
                  ids: [account.id],
                  format: "codex_auth",
                  filenamePrefix: `codex-${view.label}`,
                })
              }
            >
              <Icon name="export" size={13} />
              导出 JSON
            </button>
          </>
        ) : (
          // 用不了的号，这一屏要它做的只有一件事：重新授权。
          <button type="button" className="btn btn-sm btn-primary dr-cta" onClick={onAuthorize}>
            <Icon name="external" size={13} />
            {account.hasRefresh ? "重新授权" : "授权"}
          </button>
        )}
        {useKey}
      </div>
    </div>
  );

  const foot = (
    <DrawerFoot
      meta={`${agoText(account.createdAt)}添加`}
      enabled={account.enabled}
      onToggle={setEnabled}
      deleteWarning={
        isLive
          ? "会连同 refresh_token 一起从本机清除，不可恢复。网关正在用它，进行中的对话会换号并丢上游缓存。"
          : "会连同 refresh_token 一起从本机清除，不可恢复。"
      }
      onDelete={remove}
    />
  );

  return (
    <Drawer label={`账号详情 ${shown}`} onClose={onClose} head={head} footer={foot}>
      <div className="dr-body">
        {account.lastError && account.status !== "active" ? (
          <Banner tone="warn" title="上次出错" hint={account.lastError} />
        ) : null}

        <DrawerChannels
          status={status}
          platform="chatgpt"
          platformLabel="ChatGPT"
          accountId={account.id}
          enabled={account.enabled}
          addable={account.enabled && usable}
          onChanged={statusChanged}
        />

        <Tabs<Tab> size="sm" value={tab} items={TABS} onChange={setTab} label="账号详情分页" className="cgp-tabs" />

        {tab === "usage" ? (
          <div className="cgp-pane">
            <UsageSections account={account} refreshing={refreshingNow} onRefresh={() => void refreshUsage()} />
            <SubscriptionSection account={account} onReload={onReload} />
          </div>
        ) : (
          <div className="cgp-pane">
            <CredentialSections
              account={account}
              label={view.label}
              shown={shown}
              codexStatus={codexStatus}
              deviceIds={deviceIds}
              isCodexActive={isCodexActive}
              busy={busy}
              onSwitch={switchCodex}
              onRestore={restoreCodex}
            />
          </div>
        )}
      </div>
    </Drawer>
  );
}

/* ── 概览与用量 ─────────────────────────────────────────────────────────── */

function UsageSections({
  account,
  refreshing,
  onRefresh,
}: {
  account: ChatGptAccount;
  refreshing: boolean;
  onRefresh: () => void;
}) {
  const u = account.usage;
  if (!u) {
    return (
      <DrawerSection title="用量">
        <div className="cgp-line">
          <span className="cgp-none">{chatgptUsable(account) ? "还没查过这个号的用量。" : "重新授权之后才能查用量。"}</span>
          {chatgptUsable(account) ? (
            <button type="button" className="btn btn-sm" disabled={refreshing} onClick={onRefresh}>
              {refreshing ? <Spinner /> : <Icon name="refresh" size={12} />}
              查一次
            </button>
          ) : null}
        </div>
      </DrawerSection>
    );
  }

  const groups: Array<{ name: string; rows: ReturnType<typeof chatgptWindowViews> }> = [];
  for (const row of chatgptWindowViews(u)) {
    const last = groups.at(-1);
    if (last && last.name === row.group) last.rows.push(row);
    else groups.push({ name: row.group, rows: [row] });
  }

  const traffic = chatgptTrafficText(account.traffic);
  const credits = u.credits;
  const showCredits = chatgptHasCredits(credits);
  const resets = credits?.resetAvailable != null && credits.resetAvailable > 0 ? credits.resetAvailable : null;

  return (
    <>
      {groups.map((g, i) => (
        <DrawerSection key={g.name} title={g.name} aside={i === 0 ? `${agoText(u.checkedAt)}更新` : undefined}>
          <div className="cgp-wins">
            {g.rows.map((w) => (
              <div key={w.key} className="cgp-win" title={w.hint}>
                <div className="cgp-win-head">
                  <span className="cgp-win-k">{w.span}</span>
                  {w.resetAt ? (
                    <span className="cgp-win-reset" title={`${shortDateTime(w.resetAt)} 重置`}>
                      {w.resetText}
                    </span>
                  ) : null}
                  <span className="cgp-win-v">{pctText(w.percent)}</span>
                </div>
                <span className="gauge-track">
                  <i
                    style={{
                      width: `${meterWidth(w.percent)}%`,
                      background: w.percent != null ? meterColor(w.percent) : "transparent",
                    }}
                  />
                </span>
              </div>
            ))}
          </div>
        </DrawerSection>
      ))}
      {traffic || showCredits || resets || u.limitReached ? (
        <DrawerSection title="账本">
          <div className="kv">
            {traffic ? (
              <Row
                label={`本地 ${account.traffic?.days ?? 90} 天`}
                value={traffic}
                hint="只算经过本机网关的请求，不是 ChatGPT 网页上的终身用量"
              />
            ) : null}
            {showCredits ? <Row label="点数" value={credits?.unlimited ? "不限" : (credits?.balance ?? "—")} /> : null}
            {resets ? <Row label="可重置" value={`${resets} 次`} /> : null}
            {u.limitReached ? <Row label="主窗口" value="上游已打满" tone="bad" /> : null}
          </div>
        </DrawerSection>
      ) : null}
    </>
  );
}

/**
 * 订阅：到期日和会不会续。第一次打开、还没有快照时自动问一次；之后交给标题右边那枚键。
 * 自动那一次失败只在这里留一句（不是用户按的，不弹提示）；手动检查失败给 toast。
 */
function SubscriptionSection({ account, onReload }: { account: ChatGptAccount; onReload: () => Promise<void> }) {
  const [busy, setBusy] = useState(false);
  const [autoError, setAutoError] = useState<string | null>(null);
  const tried = useRef(false);
  const b = account.billing;
  const can = chatgptUsable(account);

  async function check(manual: boolean) {
    setBusy(true);
    setAutoError(null);
    try {
      await chatgptApi.refreshBilling(account.id);
      await onReload();
      if (manual) toast.ok("已更新订阅信息");
    } catch (err) {
      if (manual) toast.error("没查到订阅", { detail: err });
      else setAutoError(err && typeof err === "object" && "message" in err ? String((err as { message: unknown }).message) : String(err));
    } finally {
      setBusy(false);
    }
  }

  useEffect(() => {
    if (tried.current || b || !can) return;
    tried.current = true;
    void check(false);
    // 只在第一次打开、还没有快照时自动查一次。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [account.id]);

  const key = can ? (
    <button
      type="button"
      className="ibtn"
      data-tip={busy ? "正在读订阅…" : "检查订阅"}
      aria-label="检查订阅"
      disabled={busy}
      onClick={() => void check(true)}
    >
      <Icon name="refresh" size={13} className={busy ? "is-spinning" : undefined} />
    </button>
  ) : null;

  if (!b) {
    return (
      <DrawerSection title="订阅" aside={key}>
        <p className="cgp-none">
          {busy
            ? "正在读 ChatGPT 订阅…"
            : !can
              ? "要一把还活着的 refresh token 才能查订阅。"
              : autoError
                ? `没查到订阅：${autoError}`
                : "还没查过。用手里的 Codex 凭证问到期日和会不会续。"}
        </p>
      </DrawerSection>
    );
  }

  const planText = [chatgptPlanLabel(b.planType ?? account.planType), chatgptPeriodLabel(b.billingPeriod)].filter(Boolean).join(" · ");
  const expiresMs = chatgptExpiresMs(b.expiresAt);
  const expired = chatgptSubscriptionExpired(b);
  const remain = chatgptSubscriptionText(b);

  return (
    <DrawerSection title="订阅" aside={<>{b.checkedAt ? <span>{agoText(b.checkedAt)}更新</span> : null}{key}</>}>
      <div className="kv">
        <Row label="状态" value={chatgptActiveText(b.hasActiveSubscription, expired)} tone={expired ? "bad" : undefined} />
        <Row label="套餐" value={planText || "—"} />
        <Row label="到期" value={expiresMs != null ? `${shortDateTime(expiresMs)}${remain ? ` · ${remain.replace(/^订阅/, "")}` : ""}` : "—"} />
        <Row label="续费" value={chatgptRenewText(b.willRenew)} />
      </div>
      <p className="cgp-none">没有标价和发票：Codex 凭证读不到 ChatGPT 网页账单里的 Stripe 门户。</p>
    </DrawerSection>
  );
}

/* ── 凭证与配置 ─────────────────────────────────────────────────────────── */

function CredentialSections({
  account,
  label,
  shown,
  codexStatus,
  deviceIds,
  isCodexActive,
  busy,
  onSwitch,
  onRestore,
}: {
  account: ChatGptAccount;
  label: string;
  shown: string;
  codexStatus: CodexSwitchStatus | null;
  deviceIds: CodexDeviceIds | null;
  isCodexActive: boolean;
  busy: "refresh" | "use" | "codex" | "restore" | null;
  onSwitch: (opts?: { forceRefresh?: boolean; rotateDeviceId?: boolean }) => Promise<void>;
  onRestore: () => Promise<void>;
}) {
  const accessMs = account.accessExpiresAt ? Date.parse(account.accessExpiresAt) : null;
  const statusText =
    account.status === "dead" ? "已失效" : chatgptUsable(account) ? "正常" : "需要重新授权";
  return (
    <>
      <DrawerSection title="身份">
        <div className="kv">
          <Row label="账号" value={shown} copy={label} mono />
          <Row label="工作区" value={chatgptOrgLabel(account.organizationTitle)} />
          {account.userId ? <Row label="用户 ID" value={account.userId} copy={account.userId} mono /> : null}
          <Row label="账号 ID" value={account.accountRef} copy={account.accountRef} mono />
        </div>
      </DrawerSection>
      <DrawerSection
        title="Codex 本机切号与固定机器码"
        aside={isCodexActive ? "当前本机激活中" : codexStatus ? `已备份 ${codexStatus.backupCount} 份` : undefined}
      >
        <div className="kv">
          <Row
            label="本机 Codex 状态"
            value={
              isCodexActive
                ? "当前 ~/.codex/auth.json 正是此号"
                : codexStatus?.activeEmail
                  ? `当前为 ${codexStatus.activeEmail}`
                  : "未检测到激活账号"
            }
          />
          <Row
            label="本号固定机器码"
            value={deviceIds ? deviceIds.installationId : "首次切号时自动生成并永久固定"}
            copy={deviceIds?.installationId}
            mono={Boolean(deviceIds)}
            faint={!deviceIds}
          />
          {deviceIds ? (
            <Row
              label="桌面端执行器 ID"
              value={deviceIds.executorInstallationId}
              copy={deviceIds.executorInstallationId}
              mono
            />
          ) : null}
          {codexStatus?.codexDesktopRunning ? (
            <Row
              label="桌面端提示"
              value="Codex 桌面端运行中：CLI 即时生效，桌面端需重启生效"
            />
          ) : null}
        </div>
        <div className="dr-actions" style={{ marginTop: 10 }}>
          <button
            type="button"
            className="btn btn-sm btn-soft"
            disabled={busy !== null || !chatgptUsable(account) || !account.enabled}
            onClick={() => void onSwitch({ forceRefresh: true, rotateDeviceId: false })}
          >
            {busy === "codex" ? <Spinner /> : <Icon name="switch" size={13} />}
            刷新并切到本机
          </button>
          <button
            type="button"
            className="btn btn-sm btn-soft"
            disabled={busy !== null || !chatgptUsable(account) || !account.enabled}
            onClick={() => void onSwitch({ forceRefresh: true, rotateDeviceId: true })}
          >
            重置本号机器码并切号
          </button>
          {codexStatus?.hasOriginalBackup ? (
            <button
              type="button"
              className="btn btn-sm btn-soft"
              disabled={busy !== null}
              onClick={() => void onRestore()}
            >
              {busy === "restore" ? <Spinner /> : null}
              还原出厂状态
            </button>
          ) : null}
        </div>
      </DrawerSection>
      <DrawerSection title="凭证" aside={account.lastCheckedAt ? `${agoText(account.lastCheckedAt)}检查过` : undefined}>
        <div className="kv">
          <Row label="状态" value={statusText} tone={chatgptUsable(account) ? undefined : "bad"} />
          <Row
            label="refresh token"
            value={account.hasRefresh ? "有，到期前自动续期" : "没有，重新授权才能续期"}
            tone={account.hasRefresh ? undefined : "bad"}
          />
          <Row
            label="access token"
            value={accessMs != null && Number.isFinite(accessMs) ? (accessMs > Date.now() ? `${timeUntil(accessMs)}到期` : "已过期") : "—"}
            faint={accessMs == null}
          />
          {/* 号坏了时那句错误已经在抽屉最上面了；这里只补「还能用、但上次出过错」的那种。 */}
          {account.lastError && account.status === "active" ? <Row label="上次出错" value={account.lastError} tone="bad" /> : null}
        </div>
      </DrawerSection>
      <AccountRiskSection platform="chatgpt" accountId={account.id} accountLabel={label} />
    </>
  );
}

function Row({
  label,
  value,
  copy,
  hint,
  mono,
  tone,
  faint,
}: {
  label: string;
  value: string;
  /** 给了就在值后面放一枚复制键，复制的是它（打码时显示的和复制的不一样）。 */
  copy?: string;
  hint?: string;
  mono?: boolean;
  tone?: "bad";
  faint?: boolean;
}) {
  return (
    <div className="kv-row" title={hint}>
      <span className="kv-k">{label}</span>
      <span className="kv-v">
        <span
          className={`truncate${mono ? " mono" : ""}${tone === "bad" ? " cgp-v-bad" : ""}${faint ? " cgp-v-faint" : ""}`}
          title={value}
        >
          {value}
        </span>
        {copy ? <CopyButton value={copy} icon label={`复制${label}`} /> : null}
      </span>
    </div>
  );
}
