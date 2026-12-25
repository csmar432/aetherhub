/**
 * 设置。
 *
 * 这一页承担一个具体职责：**当别的页面出问题时，答案在这里。** Cursor 找不到、
 * 凭证存不住、切号降级为只读 —— 原因和处置都摆在这一屏最上面，不管停在哪个页签。
 *
 * 五个页签按「常改 → 少改 → 只看」排：通用（外观、切号）、权限、高级（路径、备份）、
 * 日志、关于。页签在地址里（`#settings/advanced`），别的页能直达。
 *
 * 版式只有一种：左边一枚图标、中间一个名字、右边控件（`.opt`），一节里的行只用发丝线隔开，
 * 不再每节套一张卡（样式在 `settings/settings.css`）。图标替掉解释 —— 一行设置该靠名字和图标
 * 说清楚自己是什么。留下的说明只有两类：动作的后果（「会重启 Cursor」），出错后的下一步。
 *
 * 每次改动的结果都走 toast：成功一句「已保存」，失败带原因。页顶的 ErrorNote 只留给「状态读不出来」
 * 这种整页级的错 —— 一次保存失败不该在页顶挂一条常驻横幅。
 */
import { openUrl } from "@tauri-apps/plugin-opener";
import { relaunch } from "@tauri-apps/plugin-process";
import { check as checkUpdate, type Update } from "@tauri-apps/plugin-updater";
import { useCallback, useEffect, useMemo, useRef, useState, type KeyboardEvent, type ReactNode } from "react";
import { app, errorText, gateway, switcher } from "../ipc/api";
import type { ActivityEntry, AppStatus, LatestReleaseInfo } from "../ipc/types";
import { go, SETTINGS_TABS, type Route, type SettingsTab } from "../shell/nav";
import { confirm } from "../ui/confirm";
import { timeAgo } from "../ui/format";
import { Mark } from "../ui/Mark";
import { IS_WEB_ADMIN, logoutWebAdmin } from "../ui/platform";
import { Banner, Empty, ErrorNote, Health, Icon, Modal, Opt, Spinner, Switch } from "../ui/primitives";
import { shownEmail, useEmailMask } from "../ui/privacy";
import { Segmented } from "../ui/Segmented";
import { toast } from "../ui/toast";
import { Appearance } from "./settings/Appearance";
import { LocalBackups } from "./settings/LocalBackups";
import { leadDenied, PermissionList, pendingItems, usePermissions } from "./settings/Permissions";
import "./settings/settings.css";

type SettingsPatch = Parameters<typeof app.updateSettings>[0];
/** 存一项设置；`ok` / `okDetail` 是成功那条 toast 的话，缺省「已保存」。 */
type SaveFn = (patch: SettingsPatch, ok?: string, okDetail?: string) => Promise<boolean>;

let cachedAppStatus: AppStatus | null = null;

export function getCachedAppStatus(): AppStatus | null {
  return cachedAppStatus;
}

export function setCachedAppStatus(next: AppStatus | null): void {
  if (next) cachedAppStatus = next;
}

export function SettingsPage({ route, onGo }: { route: Route; onGo: (r: Route) => void }) {
  const tab: SettingsTab = route.tab ?? "general";
  const [status, setStatus] = useState<AppStatus | null>(() => cachedAppStatus);
  const [error, setError] = useState<unknown>(null);
  const [busy, setBusy] = useState(false);
  // 权限提在页面这一层：页签上的角标和页签里的清单是同一份数据。
  const perms = usePermissions();
  const pending = pendingItems(perms.report);

  const reload = useCallback(async () => {
    try {
      const next = await app.status();
      cachedAppStatus = next;
      setStatus(next);
      setError(null);
    } catch (err) {
      setError(err);
    }
  }, []);

  useEffect(() => {
    void reload();
  }, [reload]);

  const save: SaveFn = async (patch, ok = "已保存", okDetail) => {
    setBusy(true);
    try {
      const next = await app.updateSettings(patch);
      cachedAppStatus = next;
      setStatus(next);
      toast.ok(ok, okDetail ? { detail: okDetail } : undefined);
      return true;
    } catch (err) {
      toast.error("保存失败", { detail: err });
      return false;
    } finally {
      setBusy(false);
    }
  };

  const goTab = (t: SettingsTab) => onGo(go("settings", { tab: t }));

  if (!status) {
    return (
      <div className="set-page">
        <ErrorNote error={error} onRetry={() => void reload()} />
        {!error ? <Spinner /> : null}
      </div>
    );
  }

  const isServer = IS_WEB_ADMIN || status.runtimeMode === "server";
  const visibleTabs = isServer ? SETTINGS_TABS.filter((t) => t.id !== "permissions") : SETTINGS_TABS;
  const activeTab: SettingsTab = isServer && tab === "permissions" ? "general" : tab;
  // Rust 算好的（`SchemaCheck::writable`）。这里曾经自己拼一遍，还漏了「没人登着就该放行」
  // 那一支 —— 于是一台刚装好、还没登录的 Cursor 一进设置页就顶着「格式与预期不符」。
  const writable = status.cursor.writable;

  return (
    <div className="set-page">
      <div className="page-head">
        <h1>设置</h1>
      </div>

      <ErrorNote error={error} onRetry={() => void reload()} />

      {/* 只在桌面端真出事时说话；服务端无头运行本来就不装 Cursor。 */}
      {!isServer && !writable ? (
        <div className="set-banner">
          <Banner
            tone="warn"
            title={
              status.cursor.dbPresent
                ? "Cursor 的登录态格式与预期不符，切号已降级为只读"
                : "没找到 Cursor，切号已降级为只读"
            }
            hint={status.cursor.blockedReason ?? undefined}
            action={
              activeTab !== "advanced" ? (
                <button type="button" className="btn btn-sm" onClick={() => goTab("advanced")}>
                  指定目录
                </button>
              ) : undefined
            }
          />
        </div>
      ) : null}
      <div className="tabs set-tabs" role="tablist" aria-label="设置">
        {visibleTabs.map((t) => (
          <button
            key={t.id}
            type="button"
            role="tab"
            className="tab"
            aria-selected={activeTab === t.id}
            onClick={() => goTab(t.id)}
          >
            <Icon name={t.icon} size={13} className="tab-ico" />
            {t.label}
            {t.id === "permissions" && pending.length > 0 ? <span className="tab-n is-hot">{pending.length}</span> : null}
          </button>
        ))}
      </div>

      {activeTab === "general" ? <GeneralTab status={status} busy={busy} isServer={isServer} onSave={save} onReload={reload} /> : null}
      {activeTab === "permissions" ? <PermissionsTab perms={perms} pendingCount={pending.length} /> : null}
      {activeTab === "advanced" ? <AdvancedTab status={status} busy={busy} isServer={isServer} onSave={save} /> : null}
      {activeTab === "log" ? <LogTab /> : null}
      {activeTab === "about" ? <AboutTab status={status} writable={writable} isServer={isServer} /> : null}
    </div>
  );
}

/* ── 骨架 ───────────────────────────────────────────────────────────────── */

function Sect({ icon, title, actions, sub, children }: { icon: string; title: string; actions?: ReactNode; sub?: ReactNode; children: ReactNode }) {
  return (
    <section className="set-sect">
      <header className="set-sect-head">
        <Icon name={icon} size={14} className="set-sect-ico" />
        <h2>{title}</h2>
        {actions ? <span className="set-sect-acts">{actions}</span> : null}
      </header>
      {sub ? <p className="set-sect-sub">{sub}</p> : null}
      {children}
    </section>
  );
}

/* ── 通用 ───────────────────────────────────────────────────────────────── */

/** 登录态备份保留份数的上下限，和输入框的 min / max 一致。 */
export const KEEP_MIN = 1;
export const KEEP_MAX = 200;

/**
 * 把输入框里的字收成一个合法份数。空的、不是数的回 null（当没改，退回原值）；小数四舍五入；
 * 超出 1–200 夹回边界并标上 `clamped`，好让调用方说一句「按 200 份存的」—— 数字悄悄变了却不说，
 * 用户会以为自己没输进去。
 */
export function clampKeep(raw: string): { value: number; clamped: boolean } | null {
  const text = raw.trim();
  if (!text) return null;
  const n = Number(text);
  if (!Number.isFinite(n)) return null;
  const rounded = Math.round(n);
  const value = Math.min(KEEP_MAX, Math.max(KEEP_MIN, rounded));
  return { value, clamped: value !== rounded };
}

function GeneralTab({
  status,
  busy,
  isServer,
  onSave,
  onReload,
}: {
  status: AppStatus;
  busy: boolean;
  isServer: boolean;
  onSave: SaveFn;
  onReload: () => Promise<void>;
}) {
  const [restoring, setRestoring] = useState(false);

  async function restoreMachine() {
    const ok = await confirm("会把 Cursor 的机器码写回第一次切号前的那份，也就是这台电脑原本的机器码。", {
      title: "还原本机原始机器码？",
      okLabel: "还原",
      danger: true,
    });
    if (!ok) return;
    setRestoring(true);
    try {
      const ids = await switcher.restoreMachine(false);
      toast.ok("已还原本机原始机器码", ids ? { detail: <span className="mono">{ids}</span> } : undefined);
      await onReload();
    } catch (err) {
      toast.error("还原机器码失败", { detail: err });
    } finally {
      setRestoring(false);
    }
  }

  return (
    <>
      <Sect icon="contrast" title="外观">
        <div className="opts">
          <Opt icon="contrast" title="主题">
            <Appearance />
          </Opt>
        </div>
      </Sect>

      {IS_WEB_ADMIN ? (
        <Sect icon="shield" title="管理会话">
          <div className="opts">
            <Opt icon="lock" title="当前浏览器会话" desc="清除本浏览器的管理后台登录凭证">
              <button type="button" className="btn btn-sm" onClick={() => logoutWebAdmin()}>
                退出登录
              </button>
            </Opt>
          </div>
        </Sect>
      ) : null}

      {!isServer ? (
        <Sect icon="switcher" title="切号">
          <div className="opts">
            <Opt icon="cpu" title="切号时重置机器码" desc="切号时会退出并重启 Cursor">
              <Switch
                label="切号时重置机器码"
                checked={status.switchMachineIds}
                disabled={busy}
                onChange={(next) => void onSave({ switchMachineIds: next })}
              />
            </Opt>
            <Opt icon="layers" title="登录态备份保留" desc={`切号前自动留的份数，${KEEP_MIN}–${KEEP_MAX}`}>
              <KeepInput saved={status.backupKeep} busy={busy} onSave={onSave} />
            </Opt>
            <Opt icon="undo" title="本机原始机器码" desc="还原到第一次切号前的那份">
              <button type="button" className="btn btn-sm" disabled={busy || restoring} onClick={() => void restoreMachine()}>
                {restoring ? "还原中…" : "还原"}
              </button>
            </Opt>
          </div>
        </Sect>
      ) : null}
    </>
  );
}

/** 保留份数：失焦或回车才存，Esc 退回原值。 */
function KeepInput({ saved, busy, onSave }: { saved: number; busy: boolean; onSave: SaveFn }) {
  const [text, setText] = useState(String(saved));
  useEffect(() => {
    setText(String(saved));
  }, [saved]);

  async function commit() {
    const next = clampKeep(text);
    if (!next) {
      setText(String(saved));
      return;
    }
    setText(String(next.value));
    const range = `份数限定 ${KEEP_MIN}–${KEEP_MAX}`;
    if (next.value === saved) {
      // 夹回来正好是原值：没东西可存，但数字变了得说一声为什么。
      if (next.clamped) toast.info(`${range}，已改回 ${next.value} 份`);
      return;
    }
    const ok = next.clamped
      ? await onSave({ backupKeep: next.value }, `已保存为 ${next.value} 份`, range)
      : await onSave({ backupKeep: next.value });
    if (!ok) setText(String(saved));
  }

  return (
    <input
      className="input num opt-num mono"
      type="number"
      min={KEEP_MIN}
      max={KEEP_MAX}
      step={1}
      aria-label="登录态备份保留份数"
      value={text}
      disabled={busy}
      onChange={(e) => setText(e.target.value)}
      onBlur={() => void commit()}
      onKeyDown={(e) => {
        if (e.key === "Enter") e.currentTarget.blur();
        if (e.key === "Escape") {
          e.preventDefault();
          setText(String(saved));
        }
      }}
    />
  );
}

/* ── 权限 ───────────────────────────────────────────────────────────────── */

function PermissionsTab({ perms, pendingCount }: { perms: ReturnType<typeof usePermissions>; pendingCount: number }) {
  // 一屏只亮一枚主键：有被拒的项时，主键是那一行的「打开系统设置」，「一次申请」退成普通键。
  const lead = leadDenied(perms.report);
  return (
    <Sect
      icon="shield"
      title="权限"
      actions={
        <>
          <button
            type="button"
            className="btn btn-sm btn-icon btn-soft tip-end"
            data-tip="重新检测"
            aria-label="重新检测"
            disabled={perms.busy != null}
            onClick={() => void perms.check(true)}
          >
            <Icon name="refresh" size={13} />
          </button>
          {/* 只剩一项时行内那个键就够了，标题栏不再重复一个。 */}
          {pendingCount > 1 ? (
            <button
              type="button"
              className={lead ? "btn btn-sm" : "btn btn-sm btn-primary"}
              disabled={perms.busy != null}
              onClick={() => void perms.request()}
            >
              {perms.busy === "all" ? "申请中…" : `一次申请 ${pendingCount} 项`}
            </button>
          ) : null}
        </>
      }
    >
      <PermissionList
        report={perms.report}
        busy={perms.busy}
        error={perms.error}
        lead={lead}
        onRequest={(id) => void perms.request(id)}
        onOpenSettings={(id) => void perms.openSettings(id)}
      />
    </Sect>
  );
}

/* ── 高级 ───────────────────────────────────────────────────────────────── */

function AdvancedTab({ status, busy, isServer, onSave }: { status: AppStatus; busy: boolean; isServer: boolean; onSave: SaveFn }) {
  return (
    <>
      {isServer ? (
        status.dataDir ? (
          <Sect icon="folder" title="服务端存储">
            <div className="opts">
              <Opt icon="folder" title="数据目录" desc={<span className="mono selectable">{status.dataDir}</span>}>
                <Health tone="ok">SQLite 0600</Health>
              </Opt>
            </div>
          </Sect>
        ) : null
      ) : (
        <Sect icon="folder" title="路径">
          <div className="opts">
            <PathOpt
              icon="folder"
              title="Cursor 数据目录"
              desc="登录态所在，切号读写它"
              saved={status.cursorUserDir}
              busy={busy}
              folder
              state={
                status.cursor.writable ? (
                  <Health tone="ok">已找到</Health>
                ) : (
                  <Health tone="warn">{status.cursor.blockedReason ?? "未找到"}</Health>
                )
              }
              onSave={(v, ok) => onSave({ cursorUserDir: v }, ok)}
            />
            <PathOpt
              icon="box"
              title="Cursor 安装目录"
              desc="程序本体，启动与补丁要它"
              saved={status.cursorAppDirSetting || status.cursorAppDir || ""}
              placeholder="留空则自动探测"
              busy={busy}
              folder
              state={
                status.cursorAppDir ? (
                  <Health tone="ok">{status.cursorVersion ? `已找到 · ${status.cursorVersion}` : "已找到"}</Health>
                ) : status.cursorAppDirSetting.trim() ? (
                  <Health tone="warn">这个目录里没有 Cursor</Health>
                ) : (
                  <Health tone="warn">未检测到</Health>
                )
              }
              onSave={(v, ok) => onSave({ cursorAppDir: v }, ok)}
            />
          </div>
        </Sect>
      )}

      <LocalBackups isServer={isServer} />
    </>
  );
}

/**
 * 一条路径设置：标题一行，输入框铺在下面一整行。
 * 文件夹那两格带浏览 / 重新探测；保存立刻生效，不用重启客户端。保存的结果走 toast，
 * 生效与否看右上角的状态点（已找到 / 未检测到），不再另挂一枚「已生效」标签。
 */
function PathOpt({
  icon,
  title,
  desc,
  saved,
  placeholder,
  busy,
  folder,
  state,
  onSave,
}: {
  icon: string;
  title: string;
  desc?: string;
  saved: string;
  placeholder?: string;
  busy: boolean;
  folder?: boolean;
  state?: ReactNode;
  onSave: (value: string, ok?: string) => Promise<boolean>;
}) {
  const [value, setValue] = useState(saved);
  useEffect(() => {
    setValue(saved);
  }, [saved]);
  const dirty = value !== saved;

  async function commit(next = value.trim(), ok?: string) {
    if (busy) return false;
    return onSave(next, ok);
  }

  async function browse() {
    if (busy) return;
    try {
      const dir = await app.pickDir();
      if (!dir) return;
      setValue(dir);
      await commit(dir);
    } catch (err) {
      toast.error("选择目录失败", { detail: err });
    }
  }

  function onKey(e: KeyboardEvent<HTMLInputElement>) {
    if (e.key === "Enter") void commit();
    if (e.key === "Escape") {
      e.preventDefault();
      setValue(saved);
    }
  }

  return (
    <Opt
      icon={icon}
      title={title}
      desc={desc}
      body={
        <>
          <input
            className="input mono"
            aria-label={title}
            value={value}
            placeholder={placeholder}
            spellCheck={false}
            onChange={(e) => setValue(e.target.value)}
            onKeyDown={onKey}
          />
          {folder ? (
            <span className="opt-acts">
              <button
                type="button"
                className="btn btn-sm btn-icon btn-soft tip-end"
                data-tip="浏览"
                aria-label="浏览"
                disabled={busy}
                onClick={() => void browse()}
              >
                <Icon name="folder" size={13} />
              </button>
              <button
                type="button"
                className="btn btn-sm btn-icon btn-soft tip-end"
                data-tip="重新探测"
                aria-label="重新探测"
                disabled={busy}
                onClick={() => void commit("", "已改回自动探测")}
              >
                <Icon name="refresh" size={13} />
              </button>
            </span>
          ) : null}
          <button
            type="button"
            className={`btn btn-sm btn-icon btn-soft opt-save${dirty ? "" : " is-idle"}`}
            aria-label="保存"
            disabled={busy || !dirty}
            onClick={() => void commit()}
          >
            <Icon name="check" size={13} />
          </button>
        </>
      }
    >
      {state}
    </Opt>
  );
}

/* ── 日志 ───────────────────────────────────────────────────────────────── */

/** 日志的「范围」是后端的模块名，界面上换成人话；没登记的原样给，至少不吞信息。 */
const SCOPE_LABEL: Record<string, string> = {
  gateway: "网关",
  switcher: "切号",
  accounts: "账号",
  crsr: "CRSR",
};

export function scopeLabel(scope: string): string {
  return SCOPE_LABEL[scope] ?? scope;
}

export type LogFilter = "all" | "warn";

/** 「警告」这一档把出错的也算进去：比警告更该看的，没理由被筛掉。 */
export function isAlert(e: ActivityEntry): boolean {
  return e.level === "warn" || e.level === "error";
}

/**
 * 按级别和搜索词筛。搜的是**界面上显示的那几列**（内容、范围的中文名和原名、账号）：
 * 邮箱打着码时只搜打码后的样子，免得用搜索框试出藏起来的邮箱。
 */
export function filterLog(list: ActivityEntry[], filter: LogFilter, query: string, masked = false): ActivityEntry[] {
  const q = query.trim().toLowerCase();
  return list.filter((e) => {
    if (filter === "warn" && !isAlert(e)) return false;
    if (!q) return true;
    return [e.message, e.scope, scopeLabel(e.scope), shownEmail(e.email, masked)].some((s) => s.toLowerCase().includes(q));
  });
}

/** 相对时间。一分钟内写「刚刚」，不写「0 秒前」。 */
export function relTime(iso: string, now = Date.now()): string {
  const t = Date.parse(iso);
  if (Number.isFinite(t) && now - t < 60_000) return "刚刚";
  return timeAgo(iso, now);
}

/** 完整时刻，悬停看：「2026/11/3 14:05:09」。 */
function fullTime(iso: string): string {
  const t = Date.parse(iso);
  return Number.isFinite(t) ? new Date(t).toLocaleString("zh-CN", { hour12: false }) : iso;
}

function LogTab() {
  const [log, setLog] = useState<ActivityEntry[] | null>(null);
  const [error, setError] = useState<unknown>(null);
  const [filter, setFilter] = useState<LogFilter>("all");
  const [query, setQuery] = useState("");
  const [masked] = useEmailMask();

  const reload = useCallback(async () => {
    try {
      setLog(await app.activity(200));
      setError(null);
    } catch (err) {
      setError(err);
    }
  }, []);

  useEffect(() => {
    void reload();
  }, [reload]);

  const rows = useMemo(() => (log ? filterLog(log, filter, query, masked) : []), [log, filter, query, masked]);
  const alerts = useMemo(() => (log ? log.filter(isAlert).length : 0), [log]);

  return (
    <Sect
      icon="list"
      title="活动日志"
      actions={
        <>
          {/* 一条都没有时，筛选和搜索都无从谈起：头上只留刷新。 */}
          {log && log.length > 0 ? (
            <>
              <Segmented<LogFilter>
                size="sm"
                label="按级别筛选"
                value={filter}
                onChange={setFilter}
                items={[
                  { value: "all", label: "全部", count: log.length },
                  { value: "warn", label: "警告", count: alerts },
                ]}
              />
              <label className="ti-search set-log-search">
                <Icon name="search" size={13} />
                <input
                  value={query}
                  placeholder="搜索内容、范围或账号"
                  aria-label="搜索日志"
                  spellCheck={false}
                  onChange={(e) => setQuery(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.key === "Escape" && query) {
                      e.preventDefault();
                      setQuery("");
                    }
                  }}
                />
                {query ? (
                  <button type="button" className="ti-search-x" aria-label="清空" onClick={() => setQuery("")}>
                    <Icon name="close" size={10} />
                  </button>
                ) : null}
              </label>
            </>
          ) : null}
          <button
            type="button"
            className="btn btn-sm btn-icon btn-soft tip-end"
            data-tip="刷新"
            aria-label="刷新"
            onClick={() => void reload()}
          >
            <Icon name="refresh" size={13} />
          </button>
        </>
      }
    >
      <ErrorNote error={error} onRetry={() => void reload()} />
      {log === null ? (
        !error ? <div className="skeleton set-log-skel" /> : null
      ) : log.length === 0 ? (
        <Empty>还没有记录</Empty>
      ) : rows.length === 0 ? (
        <p className="set-log-none">没有匹配的记录</p>
      ) : (
        // 整张表可选中：排查时要的就是把那一行原文拷出来贴给别人。
        <table className="set-log selectable">
          <colgroup>
            <col className="c-time" />
            <col className="c-scope" />
            <col />
            <col className="c-who" />
          </colgroup>
          <thead>
            <tr>
              <th scope="col">时间</th>
              <th scope="col">范围</th>
              <th scope="col">内容</th>
              <th scope="col">账号</th>
            </tr>
          </thead>
          <tbody>
            {rows.map((e) => {
              const who = shownEmail(e.email, masked);
              return (
                <tr key={e.id} className={`is-${e.level}`}>
                  <td className="set-log-time" title={fullTime(e.at)}>
                    <i className="set-log-dot" aria-hidden />
                    {relTime(e.at)}
                  </td>
                  <td className="set-log-scope" title={e.scope}>
                    {scopeLabel(e.scope)}
                  </td>
                  <td className="set-log-msg">{e.message}</td>
                  {/* title 也用打码后的：指上去不能把藏起来的邮箱露出来。 */}
                  <td className="set-log-who mono truncate" title={who || undefined}>
                    {who || "—"}
                  </td>
                </tr>
              );
            })}
          </tbody>
        </table>
      )}
    </Sect>
  );
}

/* ── 关于 ───────────────────────────────────────────────────────────────── */

type UpdateState =
  | { kind: "idle" }
  | { kind: "checking" }
  | { kind: "latest" }
  | { kind: "found"; version: string }
  | { kind: "release"; release: LatestReleaseInfo }
  | { kind: "installing" }
  | { kind: "failed"; during: "check" | "install"; message: string };

/** 项目主页：源码、Issue、Release 都在这。 */
const REPO_URL = "https://github.com/csmar432/aetherhub";
const WECHAT_ID = "ouyzam";

function messageOf(err: unknown): string {
  return errorText(err);
}

function AboutTab({ status, writable, isServer }: { status: AppStatus; writable: boolean; isServer: boolean }) {
  const [upd, setUpd] = useState<UpdateState>({ kind: "idle" });
  const [qrOpen, setQrOpen] = useState(false);
  const found = useRef<Update | null>(null);

  async function lookForUpdate() {
    setUpd({ kind: "checking" });
    found.current = null;
    const proxy = await gateway
      .status()
      .then((s) => s.settings.proxyUrl?.trim() || undefined)
      .catch(() => undefined);
    let checkErr: unknown = null;
    try {
      const u = await checkUpdate({ timeout: 15_000, ...(proxy ? { proxy } : {}) });
      found.current = u;
      if (u) {
        setUpd({ kind: "found", version: u.version });
        toast.info(`有新版本 v${u.version}`);
        return;
      }
    } catch (err) {
      checkErr = err;
    }

    // 签名更新器清单不可用或无更新时，回退查询 GitHub Release：
    // 社区版 / ad-hoc 构建同样能拿到可下载的新版，避免把 updater 报错甩给用户。
    try {
      const release = await app.checkLatestRelease();
      if (release) {
        setUpd({ kind: "release", release });
        toast.info(`有新版本 v${release.version}`);
        return;
      }
      setUpd({ kind: "latest" });
      toast.ok("已是最新版本");
    } catch (releaseErr) {
      const message = messageOf(releaseErr ?? checkErr);
      setUpd({ kind: "failed", during: "check", message });
      toast.error("检查更新失败", { detail: message, action: { label: "重试", onClick: () => void lookForUpdate() } });
    }
  }

  async function install() {
    const u = found.current;
    if (!u) return;
    // 会中断服务：本地网关跟着 AetherHub 一起停，先说清楚再动手。
    const ok = await confirm(`会下载并安装 v${u.version}，装好后 AetherHub 自动重启，本地网关会中断片刻。`, {
      title: "立即更新？",
      okLabel: "下载并重启",
      danger: true,
    });
    if (!ok) return;
    setUpd({ kind: "installing" });
    try {
      await u.downloadAndInstall();
      await relaunch();
    } catch (err) {
      const message = messageOf(err);
      setUpd({ kind: "failed", during: "install", message });
      toast.error("更新失败", { detail: message });
    }
  }

  async function copyWechat() {
    try {
      await navigator.clipboard.writeText(WECHAT_ID);
      toast.ok("已复制微信号");
    } catch (err) {
      toast.error("复制失败", { detail: err });
    }
  }

  // 版本后面跟一句状态，不各自占一枚徽章。失败只说「检查失败 / 更新失败」，原因在 toast 里、
  // 悬停这一行也能看到 —— 同一条错误不在 desc 和 hint 里各写一遍。
  const note =
    upd.kind === "checking"
      ? "正在检查更新"
      : upd.kind === "latest"
        ? "已是最新"
        : upd.kind === "found"
          ? `有新版本 v${upd.version}`
          : upd.kind === "release"
            ? `有新版本 v${upd.release.version}`
            : upd.kind === "installing"
              ? "正在下载更新"
              : upd.kind === "failed"
                ? upd.during === "check"
                  ? "检查失败"
                  : "更新失败"
                : null;

  return (
    <>
      {/* 关于这一行和别的设置行长一个样：品牌标坐进 `.opt` 的图标位里。 */}
      <Sect icon="box" title="关于">
        <div className="opts">
          <Opt
            icon={<Mark size={17} tight />}
            title="AetherHub"
            desc={note ? `v${status.version} · ${note}` : `v${status.version}`}
            hint={
              upd.kind === "failed"
                ? upd.message
                : upd.kind === "release"
                  ? upd.release.notes?.trim() || undefined
                  : undefined
            }
          >
            {!isServer ? (
              upd.kind === "found" || upd.kind === "installing" ? (
                <button type="button" className="btn btn-sm btn-primary" disabled={upd.kind === "installing"} onClick={() => void install()}>
                  {upd.kind === "installing" ? <Spinner /> : <Icon name="download" size={13} />}
                  {upd.kind === "installing" ? "安装中…" : "立即更新"}
                </button>
              ) : upd.kind === "release" ? (
                <button type="button" className="btn btn-sm btn-primary" onClick={() => void openUrl(upd.release.url)}>
                  <Icon name="download" size={13} />
                  前往下载
                </button>
              ) : (
                <>
                  {upd.kind === "failed" && upd.during === "install" ? (
                    <button type="button" className="btn btn-sm btn-primary" onClick={() => void openUrl(`${REPO_URL}/releases/latest`)}>
                      <Icon name="download" size={13} />
                      前往下载
                    </button>
                  ) : null}
                  <button
                    type="button"
                    className="btn btn-sm btn-icon btn-soft tip-end"
                    data-tip={upd.kind === "checking" ? "检查中…" : "检查更新"}
                    aria-label="检查更新"
                    disabled={upd.kind === "checking"}
                    onClick={() => void lookForUpdate()}
                  >
                    {upd.kind === "checking" ? <Spinner /> : <Icon name="download" size={13} />}
                  </button>
                </>
              )
            ) : null}
            <button
              type="button"
              className="btn btn-sm btn-icon btn-soft tip-end"
              data-tip="打开 GitHub 仓库"
              aria-label="打开 GitHub 仓库"
              onClick={() => {
                if (isServer) {
                  window.open(REPO_URL, "_blank", "noopener,noreferrer");
                  return;
                }
                openUrl(REPO_URL).catch((err) => {
                  toast.error("打不开仓库链接", { detail: err });
                });
              }}
            >
              <Icon name="external" size={13} />
            </button>
          </Opt>

          {/* 图标表里没有「对话」这一枚（之前写的 `chat` 画出来是空的），先用「人」代表一群人。 */}
          <Opt
            icon="chat"
            title="AI 探索与技术交流群"
            desc="围绕 AI 前沿应用、Claude Code、Cursor 实战与模型工程心得，交流分享探索经验"
          >
            <button type="button" className="btn btn-sm btn-soft" onClick={() => setQrOpen(true)}>
              扫码加群
            </button>
          </Opt>
        </div>
      </Sect>

      <Sect icon="info" title="环境">
        <div className="opts">
          {isServer ? (
            <Opt icon="server" title="运行模式" desc={<span className="mono">{status.dataDir ?? "Linux Headless Daemon"}</span>}>
              <Health tone="ok">服务端守护模式</Health>
            </Opt>
          ) : (
            <Opt icon="window" title="Cursor" desc={<span className="mono">{status.cursorAppDir ?? status.cursorUserDir}</span>}>
              {status.cursorVersion ? <span className="faint mono tiny">v{status.cursorVersion}</span> : null}
              <Health tone={writable ? "ok" : "bad"}>{writable ? "可切号" : "只读"}</Health>
            </Opt>
          )}
        </div>
      </Sect>

      {/* 交流群二维码弹窗 */}
      {qrOpen ? (
        <Modal
          title="扫码加入 AI 探索与技术交流群"
          onClose={() => setQrOpen(false)}
          compact
          footer={
            <>
              <button type="button" className="btn btn-sm" onClick={() => void copyWechat()}>
                <Icon name="copy" size={13} />
                复制微信号
              </button>
              <button type="button" className="btn btn-sm btn-primary" onClick={() => setQrOpen(false)}>
                知道了
              </button>
            </>
          }
        >
          <div className="set-qr">
            <div className="set-qr-card">
              <img
                src="/wechat_qr.jpg"
                alt="微信二维码"
                onError={(e) => {
                  // 兜底路径：打包后资源相对 index.html。只换一次，兜底也失败就别来回重试。
                  const img = e.currentTarget;
                  if (img.dataset.fallback) return;
                  img.dataset.fallback = "1";
                  img.src = "./wechat_qr.jpg";
                }}
              />
            </div>
            <div className="set-qr-title">微信扫码 · 添加好友进入交流群</div>
            <div className="set-qr-id">
              微信号：<strong className="mono selectable">{WECHAT_ID}</strong>
            </div>
            <div className="set-qr-note">
              备注 <strong>AI 交流</strong> 或 <strong>AetherHub</strong> 邀请进群
              <br />
              分享大模型实操、Cursor / Claude Code 高阶玩法与技术落地心得
            </div>
          </div>
        </Modal>
      ) : null}
    </>
  );
}
