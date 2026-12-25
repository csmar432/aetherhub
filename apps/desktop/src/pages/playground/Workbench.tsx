/**
 * 一种会话的工作台：左栏会话列表，右边当前会话（或一个还没建的草稿）。对话、绘图、视频各挂一个。
 *
 * 三个约束：
 * 1. **真相在库里。** 每一轮由 Rust 落库；前端只交 thread_id + 新的一句话，历史不在前端拼。
 *    切会话、切页面、甚至重开应用，回来都还在。
 * 2. **进行中的一轮不跟着组件死。** 流式状态在 `runs.ts` 的模块级 store 里；切走再切回，
 *    半截回复还在，命令返回时也还有人负责刷新。
 * 3. **目标随会话记。** 模型挂在会话上，中途换模型对比时每条回复都标着
 *    自己是谁答的。新会话的默认目标取这一类最近一次的选择。
 *
 * 另外几条打磨过的规矩：
 * - 条件不齐时输入框上方一条横幅。能就地化解的就地化解（网关没开 →「立即开启网关」），
 *   不再把人送去概览自己找开关。
 * - 删会话 / 删一条回复 / 删一批图：先藏起来、角上给「撤销」，5 秒后才真删（见 pending.ts）。
 * - 预览栏开着、窗口又不到 1400 时，会话栏整列收起；对话顶栏最左边一枚「显示会话」把列表以浮层
 *   叫回来，不挤布局。预览栏宽度与拖动见 layout.ts。
 * - 从模型页「试一下」过来（sessionStorage 里有交接）：带着回复就把那一轮接成会话直接打开，
 *   输入框留空等人接着问；只有提示词（或接会话失败）就新草稿预选那个模型、提示词填好，不替人发。
 */
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { usableCandidate } from "../../gateway/channels";
import { isVideoRef, playground, type Kind, type Message, type ThreadDetail, type ThreadSummary } from "../../ipc/playground";
import { setGatewayRunning } from "../../relay/gatewayBus";
import type { RelayState } from "../../relay/useRelay";
import { go, type Route } from "../../shell/nav";
import { Mark } from "../../ui/Mark";
import { ErrorNote } from "../../ui/primitives";
import { T } from "../../ui/terms";
import { toast } from "../../ui/toast";
import { ArtifactPanel } from "./ArtifactPanel";
import { collectArtifacts, LIVE_ARTIFACT, sameArtifact, type ArtifactRef } from "./artifacts";
import { Composer, type Blocker, type SendPayload } from "./Composer";
import { Feed } from "./Feed";
import { canSeed, takeHandoff } from "./handoff";
import { artLayout, railCollapsed } from "./layout";
import { deleteLater, flushDeletes, onDeleted, useDeletes } from "./pending";
import { PgIcon } from "./PgIcon";
import { adoptActive, consumeRun, isRunning, startChat, startImage, startVideo, stopRun, useRun } from "./runs";
import { defaultTarget, kindNoun, modelIds, retarget, threadTitle, type Catalogs, type Target } from "./target";
import { RailToggle, ThreadRail } from "./ThreadRail";

const SELECTED_KEY = (k: Kind) => `playground.selected.${k}`;
/** 用户拖出来的预览栏宽度（px）。没拖过就没有这一项，用默认宽度。 */
const ART_WIDTH_KEY = "playground.artWidth";
/** 没有会话时的消息列表：同一个空数组，下游的 memo 才不会每次都重算。 */
const NO_MESSAGES: Message[] = [];

/** 从作品库「打开会话」：先记下要开哪个，再切到绘图 / 视频子项，工作台挂上来时读它。 */
export function rememberSelected(kind: Kind, id: string | null) {
  if (id) localStorage.setItem(SELECTED_KEY(kind), id);
  else localStorage.removeItem(SELECTED_KEY(kind));
}

function readArtWidth(): number | null {
  const n = Number(localStorage.getItem(ART_WIDTH_KEY));
  return Number.isFinite(n) && n > 0 ? n : null;
}

/** 窗口宽度，跟着 resize 走。会话栏收不收、预览栏默认多宽（38vw）都看它。 */
function useViewportWidth(): number {
  const [w, setW] = useState(() => window.innerWidth);
  useEffect(() => {
    const on = () => setW(window.innerWidth);
    window.addEventListener("resize", on);
    return () => window.removeEventListener("resize", on);
  }, []);
  return w;
}

/** 一个元素的宽度。挂上来时先量一次（画之前，免得第一帧按错的宽度排），之后跟着 ResizeObserver 走。 */
function useWidth(ref: { current: HTMLElement | null }): number {
  const [w, setW] = useState(0);
  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    setW(el.getBoundingClientRect().width);
    if (typeof ResizeObserver === "undefined") return;
    const ro = new ResizeObserver((entries) => {
      const e = entries[0];
      if (e) setW(e.contentRect.width);
    });
    ro.observe(el);
    return () => ro.disconnect();
  }, [ref]);
  return w;
}

export function Workbench({
  kind,
  relay,
  hint,
  onGo,
}: {
  kind: Kind;
  relay: RelayState;
  /** 从模型页带进来的预选目标；用过一次就作废。 */
  hint?: { model?: string };
  onGo: (r: Route) => void;
}) {
  // 模型页「试一下」交过来的那一份：只在对话里取，取了就删（见 handoff.ts）。
  const [handoff] = useState(() => (kind === "chat" ? takeHandoff() : null));
  const [threads, setThreads] = useState<ThreadSummary[] | null>(null);
  // 带着交接进来就落在一份新草稿上，不打开上次停留的那个会话。
  const [selectedId, setSelectedId] = useState<string | null>(() => (handoff ? null : localStorage.getItem(SELECTED_KEY(kind))));
  const [detail, setDetail] = useState<ThreadDetail | null>(null);
  /** 新会话（还没建）的目标；null = 用默认。 */
  const [draft, setDraft] = useState<Target | null>(() => (handoff?.model ? { model: handoff.model } : null));
  /**
   * 草稿上的模型是不是用户明说的（交接带来的、模型页预选的、手输的目录外 id）。
   * 是的话目录刷新时别替他换掉；只有从目录里挑的才跟着目录走（挑的那个下架了就落回默认）。
   */
  const keepDraft = useRef(Boolean(handoff?.model));
  /** 交接里带着模型页那边的回复：会话还没接上（或没接成、退回了草稿）时，空态下面淡淡说一句这段从哪来。 */
  const [handoffNote, setHandoffNote] = useState(Boolean(handoff?.reply));
  /** 交接带着回复：把那一轮接成会话直接打开（见 handoff.ts）。挂上来时就定了，之后不变。 */
  const seedable = canSeed(handoff);
  /** 正在接：输入框先空着、发不出去 —— 免得抢在会话建好之前另开一个草稿会话。 */
  const [seeding, setSeeding] = useState(seedable);
  /** 没接成，退回「新草稿 + 填好提示词」。输入框只在挂上来时读 initialText，所以靠它换一个重挂。 */
  const [seedFailed, setSeedFailed] = useState(false);
  const [error, setError] = useState<unknown>(null);
  const run = useRun(selectedId);
  /** 预览区此刻打开的那块 artifact；null = 预览区收着。 */
  const [openArtifact, setOpenArtifact] = useState<ArtifactRef | null>(null);
  /** 待删 / 已删的藏起来；`deletes` 变了就重算过滤。 */
  const { version: deletes, isHidden } = useDeletes();
  /** 撤销、删除回调里要读「此刻开着哪个」，而不是点删除那一刻的。 */
  const selectedRef = useRef(selectedId);
  selectedRef.current = selectedId;

  const hasLiveMeshModels = useMemo(
    () => Boolean(relay.local?.some((m) => m.vendor === "aetherhub-mesh" && m.id.toLowerCase() !== "auto/smart")),
    [relay.local],
  );
  const cat = useMemo<Catalogs>(
    () => ({
      local: relay.local
        ? relay.local.filter(
            (m) => hasLiveMeshModels || (m.vendor !== "aetherhub-mesh" && m.id.toLowerCase() !== "auto/smart"),
          )
        : null,
    }),
    [relay.local, hasLiveMeshModels],
  );
  const reloadRelay = relay.reload;

  const reloadThreads = useCallback(async () => {
    const list = await playground.threads(kind);
    setThreads(list);
    return list;
  }, [kind]);

  useEffect(() => {
    reloadThreads().catch(setError);
  }, [reloadThreads]);

  function pickThread(id: string | null) {
    setSelectedId(id);
    setError(null);
    setHandoffNote(false);
    rememberSelected(kind, id);
  }

  // 选中的会话：拉全文；同时问一下 Rust 有没有一路还在跑（WebView 重载后模块状态是空的）。
  useEffect(() => {
    if (!selectedId) {
      setDetail(null);
      return;
    }
    let alive = true;
    playground
      .thread(selectedId)
      .then((d) => {
        if (alive) setDetail(d);
      })
      .catch(() => {
        // 会话没了（被删、库被还原）：退回新建态，别对着一个空壳。
        if (alive) pickThread(null);
      });
    void adoptActive(selectedId);
    return () => {
      alive = false;
    };
  }, [selectedId]);

  // 这一路跑完（回复已落库）：刷新会话与列表，然后把 run 收掉。
  useEffect(() => {
    if (!selectedId || !run?.done) return;
    const id = selectedId;
    let alive = true;
    Promise.all([playground.thread(id), reloadThreads()])
      .then(([d]) => {
        if (!alive) return;
        setDetail(d);
        // 流式途中打开着的 artifact 坐标还指着「live」：落库后换成真实消息 id，
        // 预览区不跟着关 —— 用户正看着呢。
        setOpenArtifact((ref) => {
          if (!ref || ref.messageId !== LIVE_ARTIFACT) return ref;
          const last = [...d.messages].reverse().find((m) => m.role === "assistant");
          return last ? { ...ref, messageId: last.id } : ref;
        });
      })
      .catch(setError)
      .finally(() => consumeRun(id));
    return () => {
      alive = false;
    };
  }, [run?.done, selectedId, reloadThreads]);

  // 删除真落下去之后：重拉列表（封面、末条消息、更新时间都可能变了）；
  // 删的是开着的会话里的一条，就把这个会话也重拉一遍。
  useEffect(
    () =>
      onDeleted((id, threadId) => {
        reloadThreads().catch(setError);
        const open = selectedRef.current;
        if (open && threadId === open && id !== threadId) {
          playground
            .thread(open)
            .then((d) => {
              if (selectedRef.current === open) setDetail(d);
            })
            .catch(() => {});
        }
      }),
    [reloadThreads],
  );

  // 交接带着回复：把那一轮接成会话、直接打开，输入框留空等人接着问。没接成就说出来，
  // 退回「新草稿 + 填好提示词」—— 提示词不能跟着丢。
  // 请求只发一次：开发模式的 StrictMode 会把 effect 跑两遍，第二遍接着等同一个 Promise，
  // 不会建出两个会话；结果只落在还挂着的那一遍上。
  const seedRun = useRef<Promise<ThreadDetail> | null>(null);
  useEffect(() => {
    if (!canSeed(handoff)) return;
    seedRun.current ??= playground.seedThread(handoff.model, handoff.prompt, handoff.reply);
    let alive = true;
    seedRun.current.then(
      (d) => {
        if (!alive) return;
        setDraft(null);
        keepDraft.current = false;
        // 全文已经在手里：和选中一起落下，不必先闪一下骨架屏等它再拉一遍。
        setDetail(d);
        pickThread(d.thread.id);
        setSeeding(false);
        toast.ok("已接上模型页的试一下");
        reloadThreads().catch(setError);
      },
      (e) => {
        if (!alive) return;
        setSeeding(false);
        setSeedFailed(true);
        toast.error("没能接上这一轮，提示词已填好", { detail: e });
      },
    );
    return () => {
      alive = false;
    };
  }, []);

  // 从模型页「试一下」带进来的模型：开一个新会话草稿，目标按它定。
  // 交接带着回复时不开：模型落在接好的那个会话上（见上），这里只把地址收干净 —— 它要等网关
  // 状态回来才走，常常晚一拍，照旧开草稿会把刚打开的会话顶掉。
  const consumed = useRef("");
  useEffect(() => {
    if (!hint?.model || relay.loading) return;
    if (consumed.current === hint.model) return;
    consumed.current = hint.model;
    if (!seedable) {
      setSelectedId(null);
      keepDraft.current = true;
      setDraft(defaultTarget(kind, threads ?? [], cat, hint));
    }
    onGo(go("playground", { view: kind }));
  }, [hint, relay.loading, cat, threads, kind, onGo, seedable]);

  /** 列表里藏掉待删 / 已删的那些。 */
  const visibleThreads = useMemo(() => (threads ? threads.filter((t) => !isHidden(t.id)) : null), [threads, deletes, isHidden]);

  const target: Target = useMemo(() => {
    if (detail && selectedId) return { model: detail.thread.model };
    return draft ?? defaultTarget(kind, visibleThreads ?? [], cat);
  }, [detail, selectedId, draft, kind, visibleThreads, cat]);

  const busy = Boolean(run && !run.done);
  const ids = modelIds(cat, kind);

  // 本地网关能不能出图 / 出视频，看它的目录里有没有那一类模型，不写死。
  const localCanDo = kind === "chat" || ids.length > 0;
  const ready = Boolean(relay.gateway?.running) && localCanDo;

  /**
   * 网关没开：就在这里开。转圈等状态读回来再停 —— 不然转圈停了、横幅还在，要再过一拍才消失。
   * 开成了横幅自己没了（`setGatewayRunning` 会广播，所有 useRelay 都重读）；没开成用 toast 说原因。
   */
  const startGateway = useCallback(async () => {
    try {
      await setGatewayRunning(true);
      await reloadRelay();
      toast.ok("本地网关已开启");
    } catch (e) {
      toast.error("没能开启网关", { detail: e });
    }
  }, [reloadRelay]);

  // 一句话说清卡在哪 + 一个出口。只有「去哪儿补」不显然的时候才带第二行。
  const blocker: Blocker | null = useMemo(() => {
    // 第一次进来、网关状态还没回来：先什么都不说。不然会闪一下「网关未开启」再消失。
    if (relay.loading && !relay.gateway) return null;
    if (!localCanDo && !relay.loading) {
      return kind === "video"
        ? { text: "暂不能生成视频", hint: "当前没有可用的视频模型通道，请先在账号页添加支持视频生成的通道", fixLabel: "去添加", fix: () => onGo(go("accounts")) }
        : { text: "暂不能出图", hint: "需要接入可出图的账号：Cursor 或 ChatGPT", fixLabel: "去添加", fix: () => onGo(go("accounts")) };
    }
    if (!relay.gateway?.running) return { text: "本地网关未开启", fixLabel: T.gatewayStartNow, fix: startGateway };
    const cursorUnavailable = Boolean(relay.gateway.cursorInferenceUnavailableReason);
    const hasUsableCursor = Boolean(
      relay.gateway.lane?.candidates?.some(usableCandidate) && (!cursorUnavailable || kind !== "chat"),
    );
    const hasReadyChannel = Boolean(
      hasUsableCursor ||
        relay.gateway.channels?.some((c) => c.ready || (kind !== "chat" && c.mediaReady)) ||
        hasLiveMeshModels,
    );
    if (!hasReadyChannel) return { text: "号池里没有可用账号", fixLabel: "去通道", fix: () => onGo(go("channels")) };
    if (!ids.length && !relay.loading) return { text: kind === "chat" ? "没有可用的对话模型" : kind === "video" ? "没有可用的视频模型" : "没有可用的绘图模型", fixLabel: "去模型", fix: () => onGo(go("models")) };
    if (!target.model.trim()) return { text: "请先选择模型", fixLabel: "去模型", fix: () => onGo(go("models")) };
    return null;
  }, [target, kind, localCanDo, relay.gateway, relay.loading, hasLiveMeshModels, ids.length, onGo, startGateway]);

  // 已有会话的目标改动：本地先改、稍后落库。模型选择器支持手输，一个字一次 IPC 太吵。
  const persist = useRef<number | undefined>(undefined);
  useEffect(() => () => window.clearTimeout(persist.current), []);
  function changeTarget(next: Target) {
    setError(null);
    if (detail && selectedId) {
      const id = selectedId;
      setDetail({ ...detail, thread: { ...detail.thread, model: next.model } });
      window.clearTimeout(persist.current);
      persist.current = window.setTimeout(() => {
        playground
          .setTarget(id, next.model)
          .then((t) => setThreads((list) => list?.map((s) => (s.id === t.id ? { ...s, ...t } : s)) ?? list))
          .catch(setError);
      }, 350);
    } else {
      // 目录外的 id 是用户明说要用的（「目录外，直接用」）：别在目录刷新时被换回默认。
      keepDraft.current = !ids.includes(next.model);
      setDraft(next);
    }
  }

  // 目录刷新后（换了账号、网关重启），会话上记着的模型可能已经不在货架上：落回默认。
  // 只纠正从目录里挑的草稿，不动已有会话——那上面的模型名是用户当时明确选的，而且输入框本来就允许
  // 敲目录里没有的 id。
  useEffect(() => {
    if (!draft || selectedId || keepDraft.current) return;
    const fixed = retarget(draft, kind, cat);
    if (fixed !== draft) setDraft(fixed);
  }, [draft, selectedId, kind, cat]);

  /** 上一批图要的规格；「再来一批」照它发。 */
  const lastImageSize = useRef<string | null>(null);

  async function send({ prompt, images, image, video }: SendPayload) {
    setError(null);
    try {
      let id = selectedId;
      if (!id) {
        const t = await playground.createThread(kind, target.model);
        id = t.id;
        setDraft(null);
        keepDraft.current = false;
        pickThread(t.id);
        await reloadThreads();
      } else {
        // 这个会话里还有没落下去的删除：先删掉。上游拿到的历史要和屏幕上看到的一样。
        await flushDeletes(id);
      }
      if (kind === "chat") void startChat(id, prompt, images);
      else if (kind === "video") {
        const frame = images[0];
        void startVideo(
          id,
          {
            prompt,
            imageBase64: frame?.dataBase64 ?? null,
            imageMime: frame?.mime ?? null,
            duration: video?.duration ?? null,
            aspectRatio: video?.aspectRatio ?? null,
            resolution: video?.resolution ?? null,
          },
          images,
        );
      } else {
        lastImageSize.current = image?.size ?? null;
        void startImage(id, { prompt, size: image?.size ?? null, n: image?.n ?? 1 });
      }
      // 标题由 Rust 在第一句话落库时定（首行、40 字）；列表先按同一规则补上，别让它顶着「新对话」等流走完。
      const tid = id;
      setThreads((list) => list?.map((s) => (s.id === tid && !s.title ? { ...s, title: (prompt.split("\n").find((l) => l.trim()) ?? prompt).trim().slice(0, 40), updatedAt: new Date().toISOString() } : s)) ?? list);
    } catch (e) {
      setError(e);
    }
  }

  /** 重新生成 / 再出一批之前同样先把这个会话里待删的落下去。 */
  function rerun(start: (id: string) => Promise<void>) {
    const id = selectedId;
    if (!id) return;
    void flushDeletes(id).then(() => start(id));
  }

  /**
   * 删会话：先藏起来、给「撤销」，5 秒后才真删。删的是正开着的那个就先退回新草稿；
   * 撤销时用户还没去别处的话，再把它开回来。还在生成的删不了（Rust 会拒绝），直接说。
   */
  function removeThread(id: string) {
    if (isRunning(id)) {
      toast.info("还在生成，停止之后再删");
      return;
    }
    const t = threads?.find((x) => x.id === id);
    const wasOpen = id === selectedRef.current;
    if (wasOpen) pickThread(null);
    deleteLater(id, {
      threadId: id,
      title: `已删除${kindNoun(kind)}`,
      detail: t ? threadTitle(t.title, t.kind) : undefined,
      run: () => playground.deleteThread(id),
      onUndo: () => {
        if (wasOpen && selectedRef.current === null) pickThread(id);
      },
    });
  }

  /** 删一条回复 / 一批图 / 一段视频：和删会话同一套「先藏、后删」。 */
  function removeMessage(id: string) {
    const tid = selectedId;
    if (!tid) return;
    const m = detail?.messages.find((x) => x.id === id);
    const video = kind === "video" || Boolean(m?.images.some(isVideoRef));
    deleteLater(id, {
      threadId: tid,
      title: kind === "chat" ? "已删除这条回复" : video ? "已删除这段视频" : "已删除这一批图",
      run: () => playground.deleteMessage(id),
    });
  }

  async function refreshDetail() {
    if (!selectedId) return;
    const [d] = await Promise.all([playground.thread(selectedId), reloadThreads()]);
    setDetail(d);
  }

  /** 看大图里删一张（连文件，那边有行内确认）。删掉了就算成：之后刷新失败不该反过来说「删除失败」。 */
  async function removeImage(id: string) {
    await playground.deleteImage(id);
    refreshDetail().catch(setError);
  }

  const allMessages = detail && detail.thread.id === selectedId ? detail.messages : NO_MESSAGES;
  const messages = useMemo(() => allMessages.filter((m) => !isHidden(m.id)), [allMessages, deletes, isHidden]);
  // 标题：全文还没回来时先用列表里那一份，点下去标题立刻就位，不闪一下「新对话」。
  // 草稿（还没建）不写标题 —— 中间的空态已经说了这是一段新的。
  const summary = selectedId ? threads?.find((t) => t.id === selectedId) : undefined;
  const title = detail && selectedId ? threadTitle(detail.thread.title, detail.thread.kind) : summary ? threadTitle(summary.title, summary.kind) : null;

  /* ── artifact 预览区 ────────────────────────────────────────────────────
     列表分两半算：落库的那部分只在 messages 变时重算；流式那半跟着 run.text 逐帧走，
     打开着的面板因此能看到代码一边写一边长。 */

  // 切会话、切对话/绘图，预览区都收起来 —— 它属于「刚才那条会话」。
  useEffect(() => setOpenArtifact(null), [selectedId, kind]);

  // run 对象在 done 之后、consumeRun 之前还在：这段窗口里 live 坐标仍然有效，
  // 面板不会因为「done 了但还没刷新出消息」闪一下关掉。
  const liveText = run && run.kind === "chat" && run.text ? run.text : null;
  const artifacts = useMemo(
    () => (kind === "chat" ? collectArtifacts(messages, liveText) : []),
    [kind, messages, liveText],
  );
  const currentArtifact = openArtifact ? (artifacts.find((a) => sameArtifact(a.ref, openArtifact)) ?? null) : null;
  const artifactIndex = currentArtifact ? artifacts.indexOf(currentArtifact) : -1;

  // 指着的那块没了（那条回复被删了）：把预览区收掉，别留一个空壳。
  // detail 还没回来的时候不算 —— 那会儿 messages 是空的，什么都找不到。
  useEffect(() => {
    if (openArtifact && detail && !currentArtifact) setOpenArtifact(null);
  }, [openArtifact, detail, currentArtifact]);

  const toggleArtifact = useCallback((ref: ArtifactRef) => {
    setOpenArtifact((cur) => (sameArtifact(cur, ref) ? null : ref));
  }, []);

  const artifactChannel = useMemo(
    () => ({ active: openArtifact, onOpen: toggleArtifact }),
    [openArtifact, toggleArtifact],
  );

  /* ── 三根柱子的宽度（layout.ts）────────────────────────────────────────
     窗口不到 1400、预览又开着：会话栏整列收起（0 宽），对话顶栏最左边一枚「显示会话」，
     点了列表以浮层盖在对话左侧。预览栏 = 用户拖的或默认 clamp(380px, 38vw, 680px)；
     不够分时先把对话压到 320，再不够预览栏才低于 380。 */
  const root = useRef<HTMLDivElement | null>(null);
  const mainCol = useRef<HTMLElement | null>(null);
  /** 「显示会话」那枚键：点它不算点了浮层外面，浮层收起后焦点还给它。 */
  const railToggle = useRef<HTMLButtonElement | null>(null);
  const pgWidth = useWidth(root);
  /** 对话这一列实际多宽：够宽才在输入框底栏摆快捷键提示。 */
  const mainWidth = useWidth(mainCol);
  const viewport = useViewportWidth();
  const [artPref, setArtPref] = useState<number | null>(() => readArtWidth());
  const isMobile = viewport <= 768;
  const compact = isMobile || (Boolean(currentArtifact) && railCollapsed(viewport));
  const cols = artLayout(pgWidth, viewport, artPref);
  /** 收起时会话列表是不是正以浮层叫出来。 */
  const [peekOn, setPeek] = useState(false);
  const peek = compact && peekOn;
  // 不再收起了（预览关了、窗口拉宽了）：浮层跟着作废，下次收起时别一上来就盖着。
  useEffect(() => {
    if (!compact) setPeek(false);
  }, [compact]);

  return (
    <div ref={root} className={`pg is-${kind}${currentArtifact ? " has-art" : ""}${compact ? " is-compact" : ""}`}>
      <ThreadRail
        kind={kind}
        threads={visibleThreads}
        selectedId={selectedId}
        collapsed={compact}
        peek={peek}
        anchor={railToggle}
        onPeekClose={() => setPeek(false)}
        onSelect={pickThread}
        onNew={() => pickThread(null)}
        onDelete={removeThread}
      />

      <section ref={mainCol} className="pg-main" aria-label={title ?? threadTitle("", kind)}>
        <header className="pg-head">
          {compact ? <RailToggle ref={railToggle} kind={kind} open={peek} onToggle={() => setPeek((v) => !v)} /> : null}
          {title != null ? (
            <TitleEditor
              key={selectedId ?? "draft"}
              title={title}
              editable={Boolean(detail && selectedId)}
              onRename={async (t) => {
                if (!selectedId || !detail) return;
                const thread = await playground.renameThread(selectedId, t);
                setDetail({ ...detail, thread });
                setThreads((list) => list?.map((s) => (s.id === thread.id ? { ...s, ...thread } : s)) ?? list);
              }}
            />
          ) : null}
        </header>

        {error ? (
          <div className="pg-note">
            <ErrorNote error={error} />
          </div>
        ) : null}

        {selectedId && !detail ? (
          <div className="pg-feed">
            <div className="pg-feed-in">
              <div className="skeleton" style={{ height: 48, width: "55%", marginLeft: "auto" }} />
              <div className="skeleton" style={{ height: 120 }} />
            </div>
          </div>
        ) : messages.length === 0 && !busy ? (
          <EmptyFeed kind={kind} note={handoffNote && !selectedId ? "来自模型页的试一下" : null} />
        ) : (
          <Feed
            kind={kind}
            messages={messages}
            run={run}
            model={target.model}
            artifact={kind === "chat" ? artifactChannel : undefined}
            onRegenerate={() => rerun((id) => startChat(id, null))}
            onRetryImage={kind === "image" ? (prompt) => rerun((id) => startImage(id, { prompt, size: lastImageSize.current, n: 1 })) : undefined}
            onReveal={(id) => playground.revealImage(id)}
            onDeleteMessage={removeMessage}
            onDeleteImage={removeImage}
          />
        )}

        <Composer
          key={seedFailed ? "handoff-fallback" : undefined}
          kind={kind}
          target={target}
          cat={cat}
          onTargetChange={changeTarget}
          blocker={blocker}
          disabled={!ready || Boolean(blocker) || seeding}
          busy={busy}
          empty={messages.length === 0 && !busy && !seeding}
          initialText={seedable && !seedFailed ? undefined : handoff?.prompt}
          roomy={mainWidth === 0 || mainWidth >= 600}
          onSend={(payload) => void send(payload)}
          onStop={() => selectedId && void stopRun(selectedId)}
        />
      </section>

      {currentArtifact ? (
        <ArtifactPanel
          artifact={currentArtifact}
          index={artifactIndex}
          total={artifacts.length}
          width={cols.art}
          range={cols.range}
          onJump={(delta) => {
            const next = artifacts[artifactIndex + delta];
            if (next) setOpenArtifact(next.ref);
          }}
          onClose={() => setOpenArtifact(null)}
          onResize={(w) => {
            setArtPref(w);
            localStorage.setItem(ART_WIDTH_KEY, String(Math.round(w)));
          }}
          onResetWidth={() => {
            setArtPref(null);
            localStorage.removeItem(ART_WIDTH_KEY);
          }}
        />
      ) : null}
    </div>
  );
}

/** 空会话的主区：一枚标 + 一句话。怎么用不用解释，示例提示词就在输入区上方。 */
function EmptyFeed({ kind, note }: { kind: Kind; note?: string | null }) {
  return (
    <div className="pg-feed">
      <div className="pg-empty">
        <span className="pg-empty-mark">{kind === "chat" ? <Mark size={28} /> : <PgIcon name={kind === "video" ? "video" : "image"} size={22} />}</span>
        <p className="pg-empty-title">{kind === "chat" ? "开始新对话" : kind === "video" ? "描述你想要的视频" : "描述你想要的画面"}</p>
        {note ? <p className="pg-empty-sub">{note}</p> : null}
      </div>
    </div>
  );
}

/** 标题：点一下就地改名。空会话（草稿）不能改——它还没有名字可改。 */
function TitleEditor({ title, editable, onRename }: { title: string; editable: boolean; onRename: (t: string) => Promise<void> }) {
  const [editing, setEditing] = useState(false);
  const [value, setValue] = useState(title);
  /** 这一轮改名已经交了（回车 / 失焦）或放弃了（Esc）：输入框卸载时那一下 blur 不再交第二次。 */
  const settled = useRef(false);

  useEffect(() => setValue(title), [title]);

  if (!editable) return <h1 className="pg-title truncate">{title}</h1>;
  if (!editing) {
    return (
      <button
        type="button"
        className="pg-title-btn"
        title="改名"
        onClick={() => {
          settled.current = false;
          setEditing(true);
        }}
      >
        <h1 className="pg-title truncate">{title}</h1>
      </button>
    );
  }
  const commit = async () => {
    if (settled.current) return;
    settled.current = true;
    const t = value.trim();
    setEditing(false);
    if (!t || t === title) {
      setValue(title);
      return;
    }
    try {
      await onRename(t);
    } catch (e) {
      setValue(title);
      toast.error("改名失败", { detail: e });
    }
  };
  return (
    <input
      className="input pg-title-input"
      autoFocus
      value={value}
      maxLength={80}
      aria-label="会话标题"
      onChange={(e) => setValue(e.target.value)}
      onBlur={() => void commit()}
      onKeyDown={(e) => {
        if (e.key === "Enter") {
          e.preventDefault();
          void commit();
        }
        if (e.key === "Escape") {
          // 这一下 Esc 是改名框自己的：只取消改名。preventDefault 之后外面的浮层栈不再接手，
          // 开着的预览栏留在原地。
          e.preventDefault();
          settled.current = true;
          setValue(title);
          setEditing(false);
        }
      }}
    />
  );
}
