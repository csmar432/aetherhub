/**
 * 账号 · ChatGPT —— 账号页的第二个平台页签。
 *
 * 用用户自己的 ChatGPT 订阅（Plus / Pro / Team）跑 Codex 模型：Codex CLI、Claude Code、OpenAI SDK
 * 指到本机网关，凭证只在这台机器上，请求从这台机器直接到 chatgpt.com。写成 `chatgpt/…` 走这里；
 * 把 ChatGPT 设成默认通道后，裸名或不写模型也走这里。空模型优先这个号目录里的
 * gpt-6-astra，没有就 gpt-5.4。官方 ChatGPT 应用不能改接口地址，接不了本机网关。
 *
 * 进来有三条路，都不用手抄 token：
 *  1. **授权登录** —— 桌面端就在用户机器上，Codex 的回调地址（localhost:1455）我们自己接得住，
 *     浏览器里点完同意就自动完成；1455 被占（`codex login` 在跑）时退回贴地址。
 *  2. **从本机 Codex CLI 导入** —— 读 `~/.codex/auth.json`，一步。
 *  3. **粘贴** —— auth.json / sub2api 的 Codex session JSON（数组、多行、带 credentials 包一层）/
 *     `access----refresh` / 单个 refresh token。可以一次贴多个。
 * 三条路的弹窗底部都有「同时放入通道」：新加的号默认不进任何通道，勾着它加完就直接能用。
 *
 * 页面从工具栏开始（页头由 `AccountsPage` 画）：状态胶囊、搜索、档位筛子、刷新眼前这批号的用量、
 * 「更多」里收着重置接力状态、拉模型目录这类不常按的。卡片负责扫，末行左边是它在哪几条通道里；
 * 暂停 / 删除 / 「用这个」都在抽屉里，不在卡上。
 */
import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { AccountCard } from "../../accounts/AccountCard";
import { AccountInspector } from "../../accounts/AccountInspector";
import { createChatGptAccountView } from "../../accounts/model";
import { laneOf } from "../../gateway/channels";
import { accounts as accountsApi, chatgpt, gateway, onChatGptLogin, onWebviewLoginUpdate } from "../../ipc/api";
import type {
  ChatGptAccount,
  ChatGptImportOutcome,
  ChatGptLoginHandle,
  ChatGptLoginState,
  ChatGptManifestModel,
  GatewayCandidate,
  GatewayStatus,
} from "../../ipc/types";
import { gatewayChanged, onGatewayChanged } from "../../relay/gatewayBus";
import { Banner, CopyButton, Empty, ErrorNote, Icon, Modal, Spinner } from "../../ui/primitives";
import { shownEmail, useEmailMask } from "../../ui/privacy";
import { Segmented } from "../../ui/Segmented";
import { Select } from "../../ui/Select";
import { toast } from "../../ui/toast";
import { AccountsToolbar, FilterRow, type MenuItem, type StatusPillItem } from "./AccountsToolbar";
import { ChannelChips, ChannelPickRow, initialChannelPick, type ChannelPick } from "./ChannelChips";
import { loadAutoPlace, placeAndToast, saveAutoPlace } from "./channelPlacement";
import { eachLimit, SkeletonCards } from "./ChatGptProviderParts";
import { exportAccountsJson } from "./jsonExport";
import { accountsChanged } from "./platformCounts";
import {
  AccountRiskBadges,
  applyIsolationBatch,
  DEFAULT_RISK_PRESELECT,
  RiskPreselectRow,
  useAccountRiskMap,
  type RiskPreselectValue,
} from "./RiskPreselectRow";
import {
  chatgptAttentionDot,
  chatgptBucket,
  chatgptMatches,
  chatgptPlanGroup,
  chatgptUsable,
  compareChatGptPlan,
  importSummary,
  labelOf,
  type ChatGptBucket,
} from "./chatgpt";
import "./acct-chatgpt-provider.css";

type View = "all" | ChatGptBucket;

/** 添加弹窗开在哪条路上；`reauth` 给了就是「重新授权」这个号（不出「同时放入通道」）。 */
type AddTarget = { mode: Mode; reauth?: ChatGptAccount };

/** 一张只有两个 Codex 窗口的 ChatGPT 卡的高度（带 Spark 的约 294）。骨架照它画，加载完不跳。 */
const CARD_HEIGHT = 200;

let cachedChatGptAccounts: ChatGptAccount[] | null = null;
let cachedChatGptManifest: ChatGptManifestModel[] = [];
let cachedChatGptStatus: GatewayStatus | null = null;

export function ChatGptAccounts(_props: { tabs?: ReactNode }) {
  const [masked] = useEmailMask();
  const risk = useAccountRiskMap();
  const [accounts, setAccounts] = useState<ChatGptAccount[] | null>(() => cachedChatGptAccounts);
  const [manifest, setManifest] = useState<ChatGptManifestModel[]>(() => cachedChatGptManifest);
  const [status, setStatus] = useState<GatewayStatus | null>(() => cachedChatGptStatus);
  const [error, setError] = useState<unknown>(null);
  const [adding, setAdding] = useState<AddTarget | null>(null);
  const [openId, setOpenId] = useState<string | null>(null);
  const [refreshing, setRefreshing] = useState<Set<string>>(() => new Set());
  const [bulk, setBulk] = useState(false);
  const [pulling, setPulling] = useState(false);
  const [view, setView] = useState<View>("all");
  const [query, setQuery] = useState("");
  const [plan, setPlan] = useState("all");

  const reloadStatus = useCallback(async () => {
    // 网关状态只为拿通道和接力位置；网关模块坏了不该把账号列表一起拖倒。
    try {
      const next = await gateway.status();
      cachedChatGptStatus = next;
      setStatus(next);
    } catch {
      setStatus(null);
    }
  }, []);

  const reload = useCallback(async () => {
    const [list, models] = await Promise.allSettled([chatgpt.list(), chatgpt.models()]);
    if (list.status === "fulfilled") {
      // 拷一份再放：同一个数组原地改过再递回来时（预览里的假后端就这样），下面那串 useMemo
      // 认不出变化，胶囊上的数会停在旧值。
      const next = [...list.value];
      cachedChatGptAccounts = next;
      setAccounts(next);
      setError(null);
    } else {
      setError(list.reason);
      setAccounts((prev) => prev ?? []);
    }
    // 模型目录只给「更多」里那一句提示用，读不到不算列表出错。
    if (models.status === "fulfilled" && Array.isArray(models.value)) {
      cachedChatGptManifest = models.value;
      setManifest(models.value);
    }
    await reloadStatus();
  }, [reloadStatus]);

  useEffect(() => {
    void reload();
  }, [reload]);

  // 别处动了网关（抽屉里放进 / 拿出通道、侧栏开关网关），卡上的通道小标跟着变。
  useEffect(() => onGatewayChanged(() => void reloadStatus()), [reloadStatus]);

  // 网关开着时接力状态和用量会随请求变，每 5 秒跟一次。
  useEffect(() => {
    if (!status?.running) return;
    const t = window.setInterval(() => void reload(), 5000);
    return () => window.clearInterval(t);
  }, [status?.running, reload]);

  const laneByLabel = useMemo(() => {
    const m = new Map<string, GatewayCandidate>();
    for (const c of laneOf(status, "chatgpt").candidates) m.set(c.label.toLowerCase(), c);
    return m;
  }, [status]);

  const viewOf = useCallback(
    (a: ChatGptAccount) => createChatGptAccountView({ account: a, lane: laneByLabel.get(labelOf(a).toLowerCase()) ?? null }),
    [laneByLabel],
  );

  const list = useMemo(() => accounts ?? [], [accounts]);

  // 每个筛子上的数都是「点下去会剩几个」：别的筛子照旧下着，只跳过自己那一维。
  const searched = useMemo(() => list.filter((a) => chatgptMatches(a, query)), [list, query]);
  const planned = useMemo(
    () => (plan === "all" ? searched : searched.filter((a) => chatgptPlanGroup(a) === plan)),
    [searched, plan],
  );
  const shown = useMemo(() => (view === "all" ? planned : planned.filter((a) => chatgptBucket(a) === view)), [planned, view]);

  const statusItems = useMemo(() => {
    const by: Record<ChatGptBucket, ChatGptAccount[]> = { ok: [], attention: [], paused: [] };
    for (const a of planned) by[chatgptBucket(a)].push(a);
    const items: StatusPillItem<View>[] = [{ value: "all", label: "全部", count: planned.length }];
    // 只在有数时出现；正选着的那一档数到 0 也留着，不然胶囊会在手底下消失。
    if (by.ok.length || view === "ok") items.push({ value: "ok", label: "可用", count: by.ok.length, dot: "long_lived" });
    if (by.attention.length || view === "attention") {
      items.push({
        value: "attention",
        label: "需要处理",
        count: by.attention.length,
        dot: chatgptAttentionDot(by.attention),
        title: "开着却用不了：需要重新授权，或凭证已失效",
      });
    }
    if (by.paused.length || view === "paused") {
      items.push({ value: "paused", label: "已暂停", count: by.paused.length, icon: "power", title: "暂停的号留在通道里，但不接请求" });
    }
    return items;
  }, [planned, view]);

  // 档位下拉：候选是「状态胶囊照旧下着」时的那堆；只有一种档位时这个筛子没意义，不摆。
  const planGroups = useMemo(() => [...new Set(list.map(chatgptPlanGroup))].sort(compareChatGptPlan), [list]);
  const planOptions = useMemo(() => {
    const pool = view === "all" ? searched : searched.filter((a) => chatgptBucket(a) === view);
    const groups = planGroups.includes(plan) || plan === "all" ? planGroups : [...planGroups, plan];
    return [
      { value: "all", label: "全部档位", meta: pool.length },
      ...groups.map((g) => ({ value: g, label: g, meta: pool.filter((a) => chatgptPlanGroup(a) === g).length })),
    ];
  }, [searched, view, plan, planGroups]);

  const narrowed = query.trim() !== "" || plan !== "all" || view !== "all";
  // 刷的是眼前这批：筛子 / 搜索下只动看得见、查得了的号。
  const targets = useMemo(() => shown.filter(chatgptUsable).map((a) => a.id), [shown]);
  const anyUsable = list.some(chatgptUsable);
  const openAccount = list.find((a) => a.id === openId) ?? null;
  const openView = openAccount ? viewOf(openAccount) : null;

  function marking(id: string, on: boolean) {
    setRefreshing((prev) => {
      const next = new Set(prev);
      if (on) next.add(id);
      else next.delete(id);
      return next;
    });
  }

  async function refreshOne(a: ChatGptAccount) {
    marking(a.id, true);
    try {
      await chatgpt.refreshUsage(a.id);
      await reload();
      toast.ok(`已刷新 ${shownEmail(labelOf(a), masked)} 的用量`);
    } catch (err) {
      toast.error("用量没刷成", { detail: err });
    } finally {
      marking(a.id, false);
    }
  }

  async function refreshShown() {
    const ids = targets;
    if (!ids.length) return;
    setBulk(true);
    setRefreshing(new Set(ids));
    const failed: unknown[] = [];
    // 三个一起：一个一个来几十个号要等很久，一下子全发又是几十个请求同时打 chatgpt.com。
    await eachLimit(ids, 3, async (id) => {
      try {
        await chatgpt.refreshUsage(id);
      } catch (err) {
        failed.push(err);
      } finally {
        marking(id, false);
      }
    });
    setBulk(false);
    await reload();
    if (failed.length === 0) toast.ok(ids.length > 1 ? `已刷新 ${ids.length} 个账号的用量` : "已刷新用量");
    else toast.error(failed.length === ids.length ? "用量没刷成" : `${failed.length} 个账号的用量没刷成`, { detail: failed[0] });
  }

  async function pullModels() {
    setPulling(true);
    try {
      const models = await chatgpt.refreshModels();
      const n = Array.isArray(models) ? models.length : 0;
      if (Array.isArray(models)) setManifest(models);
      toast.ok(n ? `已拉取模型目录，共 ${n} 个` : "已拉取模型目录");
    } catch (err) {
      toast.error("没拉到模型目录", { detail: err });
    } finally {
      setPulling(false);
    }
  }

  async function resetLane() {
    try {
      setStatus(await chatgpt.resetLane());
      gatewayChanged();
      toast.ok("已重置接力状态");
    } catch (err) {
      toast.error("没能重置接力状态", { detail: err });
    }
  }

  /** 加好（或重新授权好）之后：重读、页签上的数、一句话，再按「同时放入通道」放进去。 */
  async function afterAdd({ ids, title, pick }: AddResult) {
    await reload();
    accountsChanged();
    toast.ok(title);
    if (pick?.on && ids.length) {
      // 放之前重读一次：放进已有通道是「整份换掉」它的通道集合，拿旧快照会把别处刚加的冲掉。
      const fresh = await gateway.status().catch(() => status);
      await placeAndToast({ status: fresh, platform: "chatgpt", accountIds: ids, target: pick.target, onChanged: reloadStatus });
    }
  }

  const more: MenuItem[] = [
    {
      label: "拉取模型目录",
      hint: !anyUsable
        ? "先加一个能用的号"
        : manifest.length > 0
          ? `现在 ${manifest.length} 个，重拉一次上游目录`
          : "还没拉过，网关先用内置清单",
      icon: "layers",
      disabled: !anyUsable || pulling,
      onSelect: () => void pullModels(),
    },
    {
      label: "导出全部 JSON",
      hint: "导出 Codex / ChatGPT 账号为标准 JSON 文件",
      icon: "export",
      disabled: list.length === 0,
      onSelect: () => void exportAccountsJson({ platform: "chatgpt", format: "nexus" }),
    },
    {
      label: "重置接力状态",
      hint: "清掉耗尽 / 冷却记录，号会重新参与接力",
      icon: "undo",
      sep: true,
      onSelect: () => void resetLane(),
    },
  ];

  const loaded = accounts !== null;
  const showBar = !loaded || list.length > 0;

  return (
    <>
      {showBar ? (
        <AccountsToolbar<View>
          status={loaded ? { value: view, items: statusItems, onChange: setView } : undefined}
          search={{ value: query, onChange: setQuery, placeholder: "搜索邮箱、备注、工作区" }}
          filter={
            planGroups.length > 1 || plan !== "all"
              ? {
                  label: "筛选",
                  active: plan !== "all" ? 1 : 0,
                  onClear: () => setPlan("all"),
                  children: (
                    <FilterRow label="档位">
                      <Select value={plan} options={planOptions} onChange={setPlan} label="档位" size="sm" />
                    </FilterRow>
                  ),
                }
              : undefined
          }
          refresh={
            loaded
              ? {
                  busy: bulk,
                  onClick: () => void refreshShown(),
                  label: narrowed ? `刷新当前 ${targets.length} 个账号的用量` : "刷新用量",
                  disabled: targets.length === 0,
                }
              : undefined
          }
          more={loaded ? more : []}
          add={{ label: "添加账号", onClick: () => setAdding({ mode: "oauth" }) }}
        />
      ) : null}

      <ErrorNote error={error} onRetry={() => void reload()} />

      {!loaded ? (
        <SkeletonCards height={CARD_HEIGHT} />
      ) : list.length === 0 ? (
        // 读失败时上面那条错误已经说了，别再补一句「还没有账号」：那是另一件事。
        error ? null : (
          <Empty
            title="还没有 ChatGPT 账号"
            action={
              <button type="button" className="btn btn-primary" onClick={() => setAdding({ mode: "oauth" })}>
                <Icon name="plus" size={14} />
                添加 ChatGPT 账号
              </button>
            }
          >
            {/* 不换行空格：「Codex CLI」不该在行尾被拆成两半。 */}
            Plus / Pro / Team 订阅都行，凭证只存在这台电脑上，Codex{"\u00a0"}CLI 指到本机网关就能用。
          </Empty>
        )
      ) : shown.length === 0 ? (
        <Empty
          icon={null}
          title="没有对得上的账号"
          action={
            <button
              type="button"
              className="btn btn-sm"
              onClick={() => {
                setQuery("");
                setPlan("all");
                setView("all");
              }}
            >
              清除筛选
            </button>
          }
        >
          换个关键词，或者放宽筛选。
        </Empty>
      ) : (
        <div className="accts">
          {shown.map((a) => {
            const v = viewOf(a);
            const busy = refreshing.has(a.id);
            const usable = chatgptUsable(a);
            return (
              <AccountCard
                key={a.id}
                // 打码只动卡上画的那一行；抽屉、「用这个」拿的仍是原来的身份。
                view={{ ...v, label: shownEmail(v.label, masked) }}
                highlighted={a.id === openId}
                dimmed={!a.enabled || a.status === "dead"}
                onOpen={() => setOpenId(a.id)}
                badges={!a.enabled ? <span className="pill pill-quiet">已暂停</span> : undefined}
                riskBadge={
                  <AccountRiskBadges
                    {...risk.getRiskInfo("chatgpt", a.id, a.email, a.accountRef, labelOf(a))}
                  />
                }
                chips={
                  <ChannelChips
                    status={status}
                    platform="chatgpt"
                    platformLabel="ChatGPT"
                    accountId={a.id}
                    addable={a.enabled && usable}
                    onChanged={reloadStatus}
                  />
                }
                // 用不了的号卡上已经有一句「需要重新授权 · 去授权」，末行不再摆第二个。
                actions={
                  usable ? (
                    <button
                      type="button"
                      className="ibtn"
                      disabled={busy}
                      onClick={() => void refreshOne(a)}
                      aria-label="刷新用量"
                      data-tip={busy ? "刷新中…" : "刷新用量"}
                    >
                      <Icon name="refresh" size={13} className={busy ? "is-spinning" : undefined} />
                    </button>
                  ) : undefined
                }
              />
            );
          })}
        </div>
      )}

      {openView ? (
        <AccountInspector
          view={openView}
          onClose={() => setOpenId(null)}
          onChanged={reload}
          onReauth={() => {
            if (openAccount) setAdding({ mode: "oauth", reauth: openAccount });
          }}
        />
      ) : null}

      {adding ? (
        <AddModal
          key={adding.reauth?.id ?? adding.mode}
          initialMode={adding.mode}
          reauth={adding.reauth ?? null}
          status={status}
          known={list.map((a) => a.id)}
          masked={masked}
          onClose={() => setAdding(null)}
          onDone={async (result, keepOpen) => {
            if (!keepOpen) setAdding(null);
            await afterAdd(result);
          }}
        />
      ) : null}
    </>
  );
}

// ── 添加 / 重新授权 ──────────────────────────────────────────────────────────

type Mode = "oauth" | "cli" | "paste";
type LoginWinMode = "webview" | "incognito";

const MODES: Array<{ value: Mode; label: string }> = [
  { value: "oauth", label: "授权登录" },
  { value: "cli", label: "从本机 Codex CLI" },
  { value: "paste", label: "粘贴 token" },
];

const WIN_MODES: Array<{ value: LoginWinMode; label: string }> = [
  { value: "webview", label: "内置隔离窗口（推荐 · 独立代理防串号）" },
  { value: "incognito", label: "系统无痕浏览器" },
];

interface AddResult {
  /** 这次新进来（或这次碰到）的号：要放进通道的就是它们。 */
  ids: string[];
  /** 成功那句 toast。 */
  title: string;
  /** 「同时放入通道」的取值；重新授权时没有这一行。 */
  pick: ChannelPick | null;
}

/**
 * 三条进来的路放一个弹窗里。默认「授权登录」：一键、最像官方 `codex login`。
 * 授权链接打开后这里只显示等待；回调自动到达就关弹窗。1455 被占时才露出「贴地址」的输入框。
 * 重新授权也用它（OAuth 按 account_ref 覆盖凭证），只是不出「同时放入通道」—— 号早就在库里了。
 */
function AddModal({
  initialMode,
  reauth,
  status,
  known,
  masked,
  onClose,
  onDone,
}: {
  initialMode: Mode;
  reauth: ChatGptAccount | null;
  status: GatewayStatus | null;
  /** 打开时库里已有的号：导入回来的号在不在里面，决定说「已添加」还是「已更新」。 */
  known: string[];
  masked: boolean;
  onClose: () => void;
  /** `keepOpen`：粘贴导入有几条没进去时，弹窗留着把原因摆出来。 */
  onDone: (result: AddResult, keepOpen?: boolean) => Promise<void>;
}) {
  const [mode, setMode] = useState<Mode>(initialMode);
  const [winMode, setWinMode] = useState<LoginWinMode>("webview");
  const [working, setWorking] = useState(false);
  const [handle, setHandle] = useState<ChatGptLoginHandle | null>(null);
  const [waitSecs, setWaitSecs] = useState(0);
  const [callback, setCallback] = useState("");
  const [paste, setPaste] = useState("");
  const [note, setNote] = useState("");
  const [outcome, setOutcome] = useState<ChatGptImportOutcome | null>(null);
  const [pick, setPick] = useState<ChannelPick>(() => initialChannelPick(status, "chatgpt", loadAutoPlace()));
  const riskMap = useAccountRiskMap();
  const [risk, setRisk] = useState<RiskPreselectValue>(() => {
    if (reauth) {
      const bound = riskMap.proxyBindings.find(
        (b) => b.accountId === reauth.id && b.platform.toLowerCase() === "chatgpt",
      );
      if (bound?.nodeId) return { ...DEFAULT_RISK_PRESELECT, proxyNodeId: bound.nodeId };
    }
    return DEFAULT_RISK_PRESELECT;
  });
  const riskTouchedRef = useRef(false);
  const riskRef = useRef(risk);
  riskRef.current = risk;
  const knownRef = useRef(known);
  knownRef.current = known;
  const handleRef = useRef<ChatGptLoginHandle | null>(null);
  handleRef.current = handle;
  const wvSessionRef = useRef<string | null>(null);
  const wvCompletingRef = useRef(false);
  const resolvedProxyRef = useRef<string | null>(null);
  const finishedRef = useRef(false);
  const [wvActive, setWvActive] = useState(false);
  const pickRow = reauth ? null : pick;
  const useIsolatedWebview = winMode === "webview";

  useEffect(() => {
    if (!reauth || riskTouchedRef.current) return;
    const bound = riskMap.proxyBindings.find(
      (b) => b.accountId === reauth.id && b.platform.toLowerCase() === "chatgpt",
    );
    if (bound?.nodeId) {
      setRisk((prev) => (prev.proxyNodeId ? prev : { ...prev, proxyNodeId: bound.nodeId }));
    }
  }, [reauth, riskMap.proxyBindings]);

  const closeWebview = useCallback(() => {
    const sid = wvSessionRef.current;
    if (sid) {
      wvSessionRef.current = null;
      setWvActive(false);
      void gateway.webviewLoginCancel(sid).catch(() => {});
    }
  }, []);

  /** 一个号进来了（授权、导入 CLI、贴回调都走这里）。 */
  const finish = useRef<(a: ChatGptAccount, created: boolean, resolvedProxyNodeId?: string | null) => Promise<void>>(
    async () => undefined,
  );
  finish.current = async (a, created, resolvedProxyNodeId) => {
    if (finishedRef.current) return;
    finishedRef.current = true;
    closeWebview();
    if (!reauth) {
      const effectiveProxy =
        resolvedProxyNodeId?.trim() ||
        resolvedProxyRef.current ||
        riskRef.current.proxyNodeId.trim();
      await applyIsolationBatch("chatgpt", [{ id: a.id, label: labelOf(a) }], {
        ...riskRef.current,
        proxyNodeId: effectiveProxy,
      }).catch(() => {});
    }
    const who = shownEmail(labelOf(a), masked);
    // 重新授权时登进来的未必是同一个号（浏览器里换了账号）：照实说是哪一个、新的还是旧的。
    const title = reauth?.id === a.id ? `已重新授权 ${who}` : created ? `已添加 ${who}` : `已更新 ${who} 的凭证`;
    await onDone({ ids: [a.id], title, pick: pickRow });
  };

  useEffect(() => {
    return () => {
      closeWebview();
      const h = handleRef.current;
      if (h?.callbackListening) void chatgpt.loginCancel(h.sessionId);
    };
  }, [closeWebview]);

  useEffect(() => {
    let unlisten: (() => void) | null = null;
    let alive = true;
    void onChatGptLogin((st: ChatGptLoginState) => {
      const h = handleRef.current;
      if (!h || st.sessionId !== h.sessionId) return;
      if (st.state === "waiting") setWaitSecs(st.elapsedSecs);
      if (st.state === "succeeded") {
        // 先把会话放下：弹窗随后就关，卸载时不该再去取消一个已经成功的登录。
        handleRef.current = null;
        setHandle(null);
        void finish.current(st.account, st.created);
      }
      if (st.state === "failed") {
        closeWebview();
        toast.error("授权没成功", { detail: st.hint ? `${st.message}（${st.hint}）` : st.message });
        setHandle(null);
      }
      if (st.state === "cancelled") {
        closeWebview();
        setHandle(null);
      }
    }).then((u) => {
      if (alive) unlisten = u;
      else u();
    });
    return () => {
      alive = false;
      unlisten?.();
    };
  }, [closeWebview]);

  // 隔离 WebView 拦截到 localhost:1455 回调后自动回填并完成令牌兑换
  useEffect(() => {
    let unlisten: (() => void) | null = null;
    let alive = true;
    void onWebviewLoginUpdate((wv) => {
      if (!alive || !wvSessionRef.current || wv.sessionId !== wvSessionRef.current) return;
      if (wv.proxyNodeId?.trim()) {
        resolvedProxyRef.current = wv.proxyNodeId.trim();
      }
      if (wv.callbackUrl && !wvCompletingRef.current && !finishedRef.current) {
        const h = handleRef.current;
        if (!h) return;
        wvCompletingRef.current = true;
        wvSessionRef.current = null;
        setWvActive(false);
        setWorking(true);
        const proxyNodeId =
          wv.proxyNodeId?.trim() || resolvedProxyRef.current || riskRef.current.proxyNodeId.trim() || null;
        void chatgpt
          .loginComplete(h.sessionId, wv.callbackUrl, proxyNodeId)
          .then(async (a) => {
            handleRef.current = null;
            setHandle(null);
            await finish.current(a, !knownRef.current.includes(a.id), proxyNodeId);
          })
          .catch((err) => {
            wvCompletingRef.current = false;
            toast.error("自动完成 ChatGPT 授权失败", { detail: err });
          })
          .finally(() => {
            if (alive) setWorking(false);
          });
      } else if (wv.status === "failed") {
        wvSessionRef.current = null;
        setWvActive(false);
        toast.error("隔离登录窗口异常", { detail: wv.message });
      } else if (wv.status === "cancelled") {
        wvSessionRef.current = null;
        setWvActive(false);
      }
    }).then((u) => {
      if (alive) unlisten = u;
      else u();
    });
    return () => {
      alive = false;
      unlisten?.();
    };
  }, []);

  async function go(failTitle: string, action: () => Promise<unknown>) {
    setWorking(true);
    try {
      await action();
    } catch (err) {
      toast.error(failTitle, { detail: err });
    } finally {
      setWorking(false);
    }
  }

  async function launchIsolatedWebview(h: ChatGptLoginHandle) {
    closeWebview();
    resolvedProxyRef.current = null;
    const proxyNodeId = riskRef.current.proxyNodeId.trim() || null;
    const wv = await gateway.webviewLoginStart({
      platform: "chatgpt",
      authorizeUrl: h.authorizeUrl,
      proxyNodeId,
      autoPinMachineId: riskRef.current.autoPinMachineId,
      oauthSessionId: h.sessionId,
    });
    if (wv.proxyNodeId?.trim()) {
      resolvedProxyRef.current = wv.proxyNodeId.trim();
    }
    wvSessionRef.current = wv.sessionId;
    setWvActive(true);
  }

  async function startLogin() {
    finishedRef.current = false;
    wvCompletingRef.current = false;
    resolvedProxyRef.current = null;
    const proxyNodeId = risk.proxyNodeId.trim() || null;
    const h = await chatgpt.loginStart(reauth ? undefined : note.trim() || undefined, {
      proxyNodeId,
      openBrowser: false,
    });
    setWaitSecs(0);
    setHandle(h);
    handleRef.current = h;
    if (useIsolatedWebview) {
      await launchIsolatedWebview(h);
    } else {
      await accountsApi.openUrlIncognito(h.authorizeUrl);
    }
  }

  async function completeLogin(h: ChatGptLoginHandle) {
    const effectiveProxyNodeId = resolvedProxyRef.current || risk.proxyNodeId.trim() || null;
    const a = await chatgpt.loginComplete(h.sessionId, callback, effectiveProxyNodeId);
    handleRef.current = null;
    await finish.current(a, !known.includes(a.id), effectiveProxyNodeId);
  }

  async function importCli() {
    resolvedProxyRef.current = null;
    const a = await chatgpt.importCodexCli({
      proxyNodeId: risk.proxyNodeId.trim() || null,
      autoPinMachineId: risk.autoPinMachineId,
    });
    await finish.current(a, !known.includes(a.id));
  }

  async function importPaste() {
    // 粘贴导入只回一份计数，不回是哪几个号：导入前后各读一次列表，差出来的就是新进来的。
    const before = new Set((await chatgpt.list().catch(() => [] as ChatGptAccount[])).map((a) => a.id));
    const next = await chatgpt.importText(paste, reauth ? undefined : note.trim() || undefined, {
      proxyNodeId: risk.proxyNodeId.trim() || null,
      autoPinMachineId: risk.autoPinMachineId,
    });
    setOutcome(next);
    if (next.created + next.updated === 0) return;
    const after = await chatgpt.list().catch(() => [] as ChatGptAccount[]);
    const added = after.filter((a) => !before.has(a.id));
    const ids = added.map((a) => a.id);
    if (!reauth && added.length > 0) {
      await applyIsolationBatch(
        "chatgpt",
        added.map((a) => ({ id: a.id, label: labelOf(a) })),
        risk,
      ).catch(() => {});
    }
    // 绿色那句只说进来了的；没进去的几条留在弹窗里，带着原因。
    const title = `已导入：${importSummary({ created: next.created, updated: next.updated, failed: 0 })}`;
    await onDone({ ids, title, pick: pickRow }, next.failed > 0);
  }

  const locked = working || !!handle;
  const who = reauth ? shownEmail(labelOf(reauth), masked) : "";

  return (
    <Modal
      className="cg-add-modal"
      title={reauth ? `重新授权 ${who}` : "添加 ChatGPT 账号"}
      subtitle={
        reauth
          ? "用同一个 ChatGPT 账号登录，新凭证会覆盖到这个号上。"
          : "Plus / Pro / Team 订阅都行。凭证只存在这台电脑上。"
      }
      onClose={onClose}
      footer={
        <>
          <button type="button" className="btn" onClick={onClose}>
            {handle ? "关闭" : "取消"}
          </button>
          {mode === "oauth" && !handle ? (
            <button type="button" className="btn btn-primary" disabled={working} onClick={() => void go("没能打开授权页", startLogin)}>
              {working ? <Spinner /> : <Icon name="external" size={13} />}
              {useIsolatedWebview ? "打开内置隔离窗口授权" : "无痕浏览器授权"}
            </button>
          ) : null}
          {mode === "oauth" && handle && !handle.callbackListening ? (
            <button
              type="button"
              className="btn btn-primary"
              disabled={working || !callback.trim()}
              onClick={() => void go("授权没成功", () => completeLogin(handle))}
            >
              {working ? <Spinner /> : null}
              完成授权
            </button>
          ) : null}
          {mode === "cli" ? (
            <button type="button" className="btn btn-primary" disabled={working} onClick={() => void go("没能从 Codex CLI 导入", importCli)}>
              {working ? <Spinner /> : <Icon name="download" size={13} />}
              从 Codex CLI 导入
            </button>
          ) : null}
          {mode === "paste" ? (
            <button
              type="button"
              className="btn btn-primary"
              disabled={working || !paste.trim()}
              onClick={() => void go("没导入成功", importPaste)}
            >
              {working ? <Spinner /> : null}
              导入
            </button>
          ) : null}
        </>
      }
    >
      <div className="cg-add-body">
        <Segmented<Mode>
          value={mode}
          items={MODES.map((m) => ({ ...m, disabled: locked && m.value !== mode }))}
          onChange={setMode}
          label="添加方式"
        />

        {mode === "oauth" ? (
          handle ? (
            handle.callbackListening ? (
              <div className="stack" style={{ gap: 10 }}>
                <p className="cg-add-wait">
                  <Spinner />
                  <span>
                    {wvActive
                      ? "已弹出内置隔离窗口（独立代理 + 独立 Cookie）。完成 ChatGPT 登录并同意后将自动捕获回调并入库"
                      : "授权页已打开。用 ChatGPT 账号登录并同意后会自动回到这里"}
                    {waitSecs > 0 ? `，已等 ${waitSecs} 秒` : ""}。
                  </span>
                </p>
                <div className="row" style={{ gap: 6, flexWrap: "wrap" }}>
                  {!wvActive ? (
                    <button
                      type="button"
                      className="btn btn-sm"
                      disabled={working}
                      onClick={() => void go("没能打开隔离窗口", () => launchIsolatedWebview(handle))}
                    >
                      <Icon name="external" size={12} />
                      隔离窗口重开
                    </button>
                  ) : null}
                  <button
                    type="button"
                    className="btn btn-sm btn-quiet"
                    onClick={() => void accountsApi.openUrlIncognito(handle.authorizeUrl).catch((err) => toast.error("打开无痕浏览器失败", { detail: err }))}
                  >
                    <Icon name="external" size={12} />
                    系统无痕浏览器打开
                  </button>
                  <CopyButton value={handle.authorizeUrl} label="复制授权链接" />
                </div>
              </div>
            ) : (
              <div className="stack" style={{ gap: 10 }}>
                {/* 中文句子不要在 JSX 里折行：折行处会被渲染成一个空格。 */}
                <p className="muted" style={{ margin: 0 }}>
                  {wvActive
                    ? "已弹出内置隔离窗口：登录后将自动捕获回调地址并完成兑换（无需手动复制）；若改为系统浏览器登录，也可把跳转后的 localhost:1455 地址粘贴到下方："
                    : "本机 1455 端口被占着，多半是终端里的 codex login 在跑，没法自动收回调。在浏览器里登录完，页面会跳到一个打不开的 localhost:1455 地址，把地址栏整条复制过来："}
                </p>
                <input
                  className="input mono"
                  placeholder="http://localhost:1455/auth/callback?code=…&state=…"
                  value={callback}
                  onChange={(e) => setCallback(e.target.value)}
                  spellCheck={false}
                />
                <div className="row" style={{ gap: 6, flexWrap: "wrap" }}>
                  {!wvActive ? (
                    <button
                      type="button"
                      className="btn btn-sm"
                      disabled={working}
                      onClick={() => void go("没能打开隔离窗口", () => launchIsolatedWebview(handle))}
                    >
                      <Icon name="external" size={12} />
                      隔离窗口重开
                    </button>
                  ) : null}
                  <button
                    type="button"
                    className="btn btn-sm btn-quiet"
                    onClick={() => void accountsApi.openUrlIncognito(handle.authorizeUrl).catch((err) => toast.error("打开无痕浏览器失败", { detail: err }))}
                  >
                    <Icon name="external" size={12} />
                    系统无痕浏览器打开
                  </button>
                  <CopyButton value={handle.authorizeUrl} label="复制授权链接" />
                </div>
              </div>
            )
          ) : (
            <div className="stack" style={{ gap: 10 }}>
              <Segmented<LoginWinMode>
                size="sm"
                value={winMode}
                items={WIN_MODES}
                onChange={setWinMode}
                label="授权窗口模式"
              />
              <p className="muted" style={{ margin: 0 }}>
                {useIsolatedWebview
                  ? "使用内置隔离窗口走下方所选代理节点与独立无痕 Cookie 登录 ChatGPT，自动拦截回调并按该节点完成令牌兑换，彻底防多号串号。"
                  : "使用系统无痕浏览器打开 ChatGPT 授权页（防默认浏览器旧 Cookie 串号），令牌兑换同样走下方所选代理节点。"}
              </p>
              {reauth ? null : (
                <input className="input" placeholder="备注，可不填" value={note} onChange={(e) => setNote(e.target.value)} />
              )}
            </div>
          )
        ) : null}

        {mode === "cli" ? (
          <p className="muted" style={{ margin: 0 }}>
            读取本机 <code className="mono">~/.codex/auth.json</code>，也就是终端里 <code className="mono">codex login</code> 留下的登录态。文件不动，只把凭证收进 AetherHub。
          </p>
        ) : null}

        {mode === "paste" ? (
          <div className="stack" style={{ gap: 10 }}>
            <textarea
              className="textarea mono"
              rows={6}
              placeholder={"可一次贴多个，这些写法都认：\n· ~/.codex/auth.json 原文\n· sub2api 的 Codex session JSON，数组 / 多行 / 带 credentials 都行\n· access_token----refresh_token\n· 单独一个 refresh token，会先刷一次拿身份"}
              value={paste}
              onChange={(e) => {
                setPaste(e.target.value);
                setOutcome(null);
              }}
              spellCheck={false}
            />
            {reauth ? null : (
              <input className="input" placeholder="备注，可不填" value={note} onChange={(e) => setNote(e.target.value)} />
            )}
            {outcome && (outcome.failed > 0 || outcome.created + outcome.updated === 0) ? (
              <Banner
                tone="warn"
                title={importSummary(outcome)}
                hint={outcome.errors.length ? outcome.errors.slice(0, 4).join(" · ") : undefined}
              />
            ) : null}
          </div>
        ) : null}

        <RiskPreselectRow
          value={risk}
          onChange={(next) => {
            riskTouchedRef.current = true;
            setRisk(next);
          }}
          nodes={riskMap.proxyNodes}
          strictIsolation={riskMap.strictIsolation}
          disabled={working || Boolean(handle)}
          hideMachinePin={Boolean(reauth)}
          title={reauth ? "授权出口节点" : "防风控预绑定"}
          compact
        />

        {reauth ? null : (
          <ChannelPickRow
            status={status}
            platform="chatgpt"
            platformLabel="ChatGPT"
            value={pick}
            disabled={working}
            onChange={(next) => {
              setPick(next);
              saveAutoPlace(next.on);
            }}
          />
        )}
      </div>
    </Modal>
  );
}
