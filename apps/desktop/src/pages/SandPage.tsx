/**
 * Sand 页 —— 给本机 Cursor 打补丁，让 Agent 面板走 sand/bot 额度通道。
 *
 * 这一页的第一原则是**如实**：补丁追着 Cursor 版本跑（docs/SAND.md），所以
 *  - 版本不匹配时明说「等待适配」，不给按钮让人去试；
 *  - 装之前先给 dry-run：会改几个文件、哪些锚点齐不齐；
 *  - 失败措辞分「写盘前 / 写盘后」两种（`outcome.wrote`），用户会照着它决定要不要再来一次。
 */
import { openUrl } from "@tauri-apps/plugin-opener";
import { useCallback, useEffect, useState } from "react";
import { errorText, isAppError, onSandProgress, sand } from "../ipc/api";
import type {
  CursorDownload,
  CursorRelease,
  GrokBotAuthMode,
  MarkerCounts,
  ModeGate,
  SandBackup,
  SandOutcome,
  SandProgress,
  SandStatus,
} from "../ipc/types";
import { go, type Route } from "../shell/nav";
import { Banner, Empty, ErrorNote, Icon, Modal, Opt, Spinner, Switch, Tag } from "../ui/primitives";
import { confirm } from "../ui/confirm";
import { Select } from "../ui/Select";
import { toast } from "../ui/toast";
import { timeAgo } from "../ui/format";
import { RemoteHosts } from "./sand/RemoteHosts";

const GROK45_CUA_KEY = "nexus.sand.grok45ViaCua";

function readGrok45ViaCua(): boolean | null {
  try {
    const v = window.localStorage.getItem(GROK45_CUA_KEY);
    if (v === "1") return true;
    if (v === "0") return false;
  } catch {
    /* 读不到就当没选过 */
  }
  return null;
}

export const STEP_LABEL: Record<SandProgress["step"], string> = {
  preflight: "预检版本与锚点",
  backup: "备份改动前的文件",
  quit_cursor: "退出 Cursor",
  write: "写入补丁",
  verify: "校验完整性",
  launch: "启动 Cursor",
  done: "完成",
};

/**
 * 补丁的几种动作（CRSR、Sand、远程主机共用）。进度框标题、确认框、结束时的 toast 都按它取词，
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

/** 本机补丁动手前那句确认正文（CRSR / Sand 共用）：会对 Cursor 做什么、有没有退路。 */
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

/** 结束时那条 toast 的标题。`scope` 是「CRSR 补丁」「Sand 补丁」「devbox 」这种前缀。 */
export function patchToastTitle(scope: string, op: PatchOp, wrote: boolean): string {
  if (op === "restore") return wrote ? "已写回这份备份" : "文件已经是备份里的样子";
  return wrote ? `${scope}${PATCH_OP_VERB[op]}完成` : `${scope}已是目标状态，没有改动`;
}

/** Sand 成功后的结论。`wrote` 决定能不能说「Cursor 没有被改动」。 */
export function sandOutcomeText(o: SandOutcome): string {
  if (!o.wrote) {
    if (o.operation !== "install") return "文件已经是目标状态，Cursor 没有被改动。";
    return o.cursorRelaunched
      ? "文件已经是目标状态；已重启 Cursor，让它重新加载补丁。"
      : "文件已经是目标状态。请完全退出 Cursor 再打开，否则它还在用内存里的旧补丁。";
  }
  return (
    `改动了 ${o.filesWritten} 个文件。` +
    (o.cursorRelaunched ? "Cursor 已重新启动。" : "请手动打开 Cursor。") +
    (o.backupId ? "改动前的文件已备份。" : "")
  );
}

/**
 * marker 行：显示名 + 一句人话 + 期望值。与 Rust `RuleId::name()/expected()` 对齐；
 * eligibility 不校验。
 *
 * `desc` 存在的理由：`managedSubagentRoute` 这种名字对着代码才读得懂，而这一页要给
 * 「装之前先看看会改什么」的人看 —— 只摆英文标识等于什么都没说。
 */
export const MARKER_ROWS: Array<{
  key: keyof MarkerCounts;
  label: string;
  desc: string;
  need: number | null;
}> = [
  { key: "clientType", label: "client-type", desc: "客户端类型标识", need: 23 },
  { key: "managedLocalRoute", label: "managed-local route", desc: "托管本地路由", need: 1 },
  { key: "localRuntimeLoad", label: "local runtime load", desc: "本地运行时加载", need: 1 },
  { key: "inferenceStream", label: "inference stream", desc: "推理引擎（直连）", need: 1 },
  { key: "agentHostEnablement", label: "agent host enable", desc: "Agent 宿主启用", need: 2 },
  { key: "agentHostIdentity", label: "agent host identity", desc: "Agent 宿主身份", need: 1 },
  { key: "agentHostMoveExec", label: "move_exec", desc: "执行文件迁移", need: 1 },
  { key: "managedSubagentRoute", label: "subagent route", desc: "子代理路由（3.19.x 官方已做，不强制）", need: null },
  { key: "managedSubagentSession", label: "subagent session", desc: "开 browser-use 子代理", need: 1 },
  { key: "managedTaskTool", label: "task tool", desc: "任务工具注册", need: 1 },
  { key: "managedActionRoute", label: "action route", desc: "动作路由", need: 1 },
  { key: "subagentResumeMode", label: "subagent resume mode", desc: "子代理续接模式", need: 1 },
  { key: "subagentCompletionWake", label: "completion wake", desc: "补全唤醒机制", need: 2 },
  { key: "subagentInteractionBubble", label: "subagent web bubble", desc: "子代理网页气泡", need: 1 },
  { key: "subagentModelVariants", label: "subagent model variants", desc: "子代理模型档位", need: 2 },
  { key: "contextWindow", label: "context window", desc: "上下文窗口", need: 1 },
  { key: "eligibility", label: "eligibility", desc: "资格校验（不强制）", need: null },
  // 早期版本的可选项「推理经本机网关」留在盘上的改道。产品里已经没有这个开关，正常应为 0；
  // 不进硬校验，>0 时页面上方另有横幅说明。
  { key: "inferenceEndpoint", label: "inference endpoint", desc: "推理改道（旧版遗留，应为 0）", need: null },
  // Grok Bot 鉴权（Box Relay / 直连）；两处，不进硬校验。
  { key: "grokbotStreamAuth", label: "grokbot auth", desc: "Grok Bot 鉴权", need: null },
];

/**
 * Grok Bot 鉴权的两种落法。没有「关」：`sand` 头配 Cursor 自己的会话 JWT 上游一律 401，
 * 早先靠网关透传口换 token 才成立，那条口子已经拆掉；Rust 侧 `sand_install` 也拒绝 `off`。
 */
export const GROKBOT_MODE_LABEL: Record<Exclude<GrokBotAuthMode, "off">, string> = {
  box_relay: "Box Relay（经 Grok Bot 客户端）",
  direct: "直连（AetherHub 生成凭证）",
};

export const GROKBOT_MODE_CHOICES: Array<Exclude<GrokBotAuthMode, "off">> = ["box_relay", "direct"];

const MODE_LABEL: Record<ModeGate, string> = {
  agent: "仅 Agent",
  agent_plan: "Agent + Plan",
  all: "全部模式（默认）",
};

const CURSOR_ARCHITECTURE_LABEL: Record<CursorDownload["architecture"], string> = {
  universal: "通用版",
  x64: "x64",
  arm64: "ARM64",
};

export function cursorDownloadLabel(
  release: CursorRelease,
  download: CursorDownload,
): string {
  const architecture =
    release.downloads.length > 1
      ? ` · ${CURSOR_ARCHITECTURE_LABEL[download.architecture]}`
      : "";
  return `下载 Cursor ${release.version}${architecture}`;
}

/**
 * `embedded`：作为「Cursor 面板」页的一档渲染时，标题降一级——页头由外层给。
 */
export function SandPage({ onGo, embedded = false }: { onGo: (r: Route) => void; embedded?: boolean }) {
  const [release, setRelease] = useState<CursorRelease | null>(null);
  const [status, setStatus] = useState<SandStatus | null>(null);
  const [backups, setBackups] = useState<SandBackup[]>([]);
  const [error, setError] = useState<unknown>(null);
  const [busy, setBusy] = useState(false);
  const [progress, setProgress] = useState<SandProgress[]>([]);
  const [task, setTask] = useState<PatchRun | null>(null);
  const [showBackups, setShowBackups] = useState(false);

  // 默认值和 Rust `InstallOptions::default()` 一致。故意不跟着盘上状态初始化：老安装是
  // 自摘要关，这一页要做的正是把它们带到新默认——选项摆在明处、旁边标着「盘上：…」，点
  // 「重新安装」就原地切。
  const [selfSummary, setSelfSummary] = useState(true);
  // 跟盘上走，并记住上次点过的值。默认关；重启 AetherHub 后如果仍写死 false，
  // 卸装再装会把已经开着的 4.5→CUA 又写回去。
  const [grok45ViaCuaChoice, setGrok45ViaCuaChoice] = useState<boolean | null>(readGrok45ViaCua);
  const [modeGate, setModeGate] = useState<ModeGate>("all");
  const [relaunch, setRelaunch] = useState(true);
  // Grok 鉴权形态跟着盘上：null = 盘上是什么就是什么；盘上没装（或装的是已废弃的「关」）时默认 Box Relay。
  const [grokbotChoice, setGrokbotChoice] = useState<Exclude<GrokBotAuthMode, "off"> | null>(null);

  const reload = useCallback(async () => {
    setError(null);
    const results = await Promise.allSettled([
      sand.release().then(setRelease),
      sand.status().then(setStatus),
      sand.backups().then(setBackups),
    ]);
    for (const result of results) {
      if (result.status === "rejected") {
        setError(result.reason);
        break;
      }
    }
  }, []);

  useEffect(() => {
    void reload();
  }, [reload]);

  useEffect(() => {
    const off = onSandProgress((p) => setProgress((prev) => [...prev, p]));
    return () => {
      void off.then((f) => f());
    };
  }, []);

  /** 跑一次装 / 卸 / 还原。进度框开着直到用户关；结论留在框里，结束时再补一条 toast。 */
  async function run(op: PatchOp, action: () => Promise<SandOutcome>) {
    setBusy(true);
    setError(null);
    setProgress([]);
    setTask({ op, phase: "running" });
    try {
      const o = await action();
      setStatus(o.status);
      setTask({ op, phase: "ok", summary: sandOutcomeText(o) });
      toast.ok(patchToastTitle("Sand 补丁", op, o.wrote));
      sand.backups().then(setBackups, setError);
    } catch (e) {
      setTask({ op, phase: "failed", error: e });
      toast.error(`Sand 补丁${PATCH_OP_VERB[op]}失败`, { detail: e });
    } finally {
      setBusy(false);
    }
  }

  /** 会退出 Cursor 的动作先确认一次（危险操作：焦点默认落在「取消」）。 */
  async function guarded(op: PatchOp, action: () => Promise<SandOutcome>) {
    const ok = await confirm(localPatchWarning(relaunch), {
      title: `${PATCH_OP_VERB[op]} Sand 补丁？`,
      okLabel: PATCH_OP_VERB[op],
      danger: true,
    });
    if (ok) await run(op, action);
  }

  const canInstall = !!status && status.versionSupported && status.foreignMarkers === 0 && !busy;
  const dryRunBlocks = status?.dryRun ? !status.dryRun.anchorsComplete : false;
  // 盘上装的自摘要开关和界面选的不同：重新安装会原地切换（只改 4884.js 两个字符）。
  const selfSummaryDiffers =
    !!status && status.selfSummary !== null && status.selfSummary !== selfSummary;
  const grok45ViaCua = grok45ViaCuaChoice ?? status?.grok45ViaCua ?? false;
  const grok45ViaCuaDiffers =
    !!status && status.grok45ViaCua !== null && status.grok45ViaCua !== grok45ViaCua;

  function setGrok45ViaCua(next: boolean) {
    setGrok45ViaCuaChoice(next);
    try {
      window.localStorage.setItem(GROK45_CUA_KEY, next ? "1" : "0");
    } catch {
      /* 记不住就当次有效 */
    }
  }
  // 早期版本「推理经本机网关」留在盘上的改道：指着一个已经不存在的本机端口，面板会一直连不上。
  // 重新安装（任何选项）都会把它剥掉。
  const legacyEndpoint = status?.inferenceEndpoint ?? null;
  const installedGrokbot: GrokBotAuthMode = status?.grokbotAuth ?? "off";
  const grokbotAuth: Exclude<GrokBotAuthMode, "off"> =
    grokbotChoice ?? (installedGrokbot === "off" ? "box_relay" : installedGrokbot);
  const grokbotDiffers = !!status && status.installed && grokbotAuth !== installedGrokbot;
  const optionsDiffer = selfSummaryDiffers || grok45ViaCuaDiffers || grokbotDiffers;
  const grokbotPrereqMissing =
    (grokbotAuth === "box_relay" && !status?.grokbotRelayConfigured) ||
    (grokbotAuth === "direct" && !status?.grokbotDirectConfigured);
  const optionsForInstall = {
    selfSummary,
    grok45ViaCua,
    modeGate,
    relaunch,
    inferenceEndpoint: null,
    grokbotAuth,
  };

  return (
    <div>
      <div className={embedded ? "section-head" : "page-head"} style={embedded ? { marginTop: 0 } : undefined}>
        {embedded ? <h2>Sand 通道</h2> : <h1>Sand 通道</h1>}
        <div className="row" style={{ flexWrap: "wrap", justifyContent: "flex-end" }}>
          {release?.downloads.map((download) => (
            <button
              key={download.architecture}
              type="button"
              className="btn btn-sm"
              title={`从 Cursor 官方 CDN 下载 ${release.version} ${CURSOR_ARCHITECTURE_LABEL[download.architecture]}`}
              onClick={() => void openUrl(download.url)}
            >
              {cursorDownloadLabel(release, download)}
              <Icon name="external" size={12} />
            </button>
          ))}
          {backups.length > 0 ? (
            <button type="button" className="btn btn-sm" onClick={() => setShowBackups(true)}>
              <Icon name="archive" size={13} />
              备份 {backups.length}
            </button>
          ) : null}
          <button type="button" className="btn btn-sm btn-icon btn-soft" onClick={() => void reload()} disabled={busy} aria-label="刷新">
            <Icon name="refresh" size={13} />
          </button>
        </div>
      </div>

      <ErrorNote error={error} onRetry={() => void reload()} />

      <div style={{ marginBottom: 16 }}>
        <Banner
          tone="warn"
          title={
            status
              ? `Sand 对 Cursor ${status.supportedVersion} 的适配仍是实验性功能。`
              : "Sand 的适配仍是实验性功能。"
          }
          hint="锚点、写盘校验和回滚已覆盖，但当前 Agent 面板的完整端到端流程尚未复验；主力环境先不要启用，试用前保留页面显示的自动备份。"
        />
      </div>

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
                    ? "3.32 起官方重写了独立 Agents Window，字节码锚点需重新核验，当前应用不会被改动；如需零补丁走本机网关，可直接使用网关的直连接管（--test-backend-url）。"
                    : release?.version === status.supportedVersion
                      ? `可用右上角的链接安装 ${status.supportedVersion}，或等待适配。Cursor 不会被改动。`
                      : "等待适配即可，Cursor 不会被改动。"
                }
              />
            </div>
          ) : null}

          {status.foreignMarkers > 0 ? (
            <div style={{ marginTop: 12 }}>
              <Banner
                tone="bad"
                title={`检测到 ${status.foreignMarkers} 处其它工具留下的改动。`}
                hint="先用原来的工具卸载，再回来安装。"
              />
            </div>
          ) : null}

          {status.legacyMarkers > 0 ? (
            <div style={{ marginTop: 12 }}>
              <Banner
                tone="warn"
                title={`有 ${status.legacyMarkers} 处旧版本标记。`}
                hint="点「安装」会原地升级到当前版本，不需要先卸载。"
              />
            </div>
          ) : null}

          {legacyEndpoint ? (
            <div style={{ marginTop: 12 }}>
              <Banner
                tone="bad"
                title={`盘上还有旧版「推理经本机网关」的改道：${legacyEndpoint}`}
                hint="那条口子已经不存在，Agent 面板会一直连不上。点「重新安装」会把它剥掉。"
              />
            </div>
          ) : null}

          <div className="section-head">
            <h2>{status.complete ? "已安装的补丁" : "安装预演"}</h2>
            <span className="faint tiny">{MARKER_ROWS.length} 个锚点</span>
          </div>

          <MarkerTable
            markers={status.markers}
            wouldHit={status.dryRun?.wouldHit ?? null}
          />

          {status.dryRun && !status.dryRun.anchorsComplete ? (
            <div style={{ marginTop: 12 }}>
              <Banner
                tone="bad"
                title="锚点不齐，安装会中止（Cursor 不会被改动）。"
                hint={status.dryRun.missing.join("；")}
              />
            </div>
          ) : null}

          {status.versionSupported ? (
            <>
              <div className="section-head">
                <h2>选项</h2>
              </div>
              <div className="opts">
                <Opt
                  icon="list"
                  title="上下文自动摘要"
                  desc="接近上限时后台压缩历史，长会话不卡死"
                  tone={selfSummaryDiffers ? "warn" : selfSummary ? "on" : undefined}
                >
                  {/* 「盘上」是中性小字：差异由整行的琥珀图标和下面那句提示说，标签不再各自上色。 */}
                  {status.selfSummary !== null ? <Tag>盘上：{status.selfSummary ? "开" : "关"}</Tag> : null}
                  <Switch checked={selfSummary} disabled={busy} onChange={setSelfSummary} label="上下文自动摘要" />
                </Opt>
                <Opt
                  icon="shield"
                  title="模式放行"
                  desc="哪些模式走这条通道；没放行的模式会直接报错"
                >
                  <Select<ModeGate>
                    label="模式放行"
                    size="sm"
                    align="end"
                    value={modeGate}
                    disabled={busy}
                    options={(Object.keys(MODE_LABEL) as ModeGate[]).map((k) => ({ value: k, label: MODE_LABEL[k] }))}
                    onChange={setModeGate}
                  />
                </Opt>
                <Opt
                  icon="shield"
                  title="Grok Bot 鉴权"
                  desc="Agent 面板用 Grok Bot 的额度付账；两种取凭证的方式"
                  hint={
                    grokbotAuth === "box_relay"
                      ? "请求改道到 Grok Bot 客户端的 Box，token 不出 Box。需要 Grok Bot 客户端已登录。"
                      : "注入体自己拿 AetherHub 生成的凭证并续期。用哪个号，在账号页打开该账号的「Grok Bot」页选。"
                  }
                  tone={grokbotDiffers ? "warn" : "on"}
                >
                  {status.installed ? (
                    <Tag>盘上：{installedGrokbot === "off" ? "关，已废弃" : GROKBOT_MODE_LABEL[installedGrokbot]}</Tag>
                  ) : null}
                  <Select<Exclude<GrokBotAuthMode, "off">>
                    label="Grok Bot 鉴权"
                    size="sm"
                    align="end"
                    value={grokbotAuth}
                    disabled={busy}
                    options={GROKBOT_MODE_CHOICES.map((k) => ({ value: k, label: GROKBOT_MODE_LABEL[k] }))}
                    onChange={setGrokbotChoice}
                  />
                </Opt>
                <Opt
                  icon="shield"
                  title="Grok 4.5 走 CUA"
                  desc="面板选 Grok 4.5 时改发 sand-cua。只有部分号会落到 4.7，其余仍是 luna"
                  hint={
                    grok45ViaCua && status.grok45ViaCua === false
                      ? "开关已开，但盘上还是关：必须再点一次安装，选 4.5 才会改发 sand-cua。"
                      : "看「盘上」标签。开关开了还要再安装一次。Agent 日志里的 modelId 仍会写 grok-4.5，成功时会出现 [nexus-sand] resolved。"
                  }
                  tone={grok45ViaCuaDiffers ? "warn" : grok45ViaCua ? "on" : undefined}
                >
                  {status.grok45ViaCua !== null ? <Tag>盘上：{status.grok45ViaCua ? "开" : "关"}</Tag> : null}
                  <Switch
                    checked={grok45ViaCua}
                    disabled={busy}
                    onChange={setGrok45ViaCua}
                    label="Grok 4.5 走 CUA"
                  />
                </Opt>
                <Opt icon="power" title="完成后重新启动 Cursor" tone={relaunch ? "on" : undefined}>
                  <Switch checked={relaunch} disabled={busy} onChange={setRelaunch} label="完成后重新启动 Cursor" />
                </Opt>
              </div>
              {/* 最容易踩的坑：开关拨了不等于写进去了。原来只藏在悬停气泡里。 */}
              <p className={`cx-note${optionsDiffer ? " is-warn" : ""}`}>
                {!status.installed
                  ? "这些选项在安装时一起写进 Cursor。"
                  : optionsDiffer
                    ? "有选项和「盘上」不一致：要再点一次「重新安装」才会写进 Cursor。"
                    : "「盘上」是 Cursor 里此刻生效的值；开关改了还要再安装一次才生效。"}
              </p>

              {grokbotPrereqMissing ? (
                <div style={{ marginTop: 12 }}>
                  <Banner
                    tone="warn"
                    title={grokbotAuth === "box_relay" ? "Box Relay 还没就绪。" : "还没选用哪个号的 Grok 额度。"}
                    hint={grokbotAuth === "box_relay" ? "安装时会从 Grok Bot 客户端取（需要它已登录）。" : "到账号页打开要用的号 → 「Grok Bot」页 → 「用这个号」。"}
                    action={
                      <button type="button" className="btn btn-sm" onClick={() => onGo(go("accounts"))}>
                        去账号页
                      </button>
                    }
                  />
                </div>
              ) : null}

            </>
          ) : null}

          {/* 版本不适配时选项和安装都收起来，但已经装着的补丁必须还能卸掉。 */}
          {status.versionSupported || status.installed ? (
            <div className="cx-acts">
              {status.installed ? (
                <button
                  type="button"
                  className="btn btn-danger"
                  disabled={busy}
                  onClick={() => void guarded("uninstall", () => sand.uninstall(relaunch))}
                >
                  卸载，恢复原版
                </button>
              ) : null}
              {status.versionSupported && status.installed ? (
                <button
                  type="button"
                  className="btn"
                  disabled={!canInstall || dryRunBlocks}
                  title="先卸再装，逼 Cursor 丢掉内存里的旧补丁。开关保持现在这样。"
                  onClick={() =>
                    void guarded("rebuild", async () => {
                      await sand.uninstall(false);
                      return sand.install(optionsForInstall);
                    })
                  }
                >
                  卸载并重装
                </button>
              ) : null}
              {status.versionSupported ? (
                <button
                  type="button"
                  className="btn btn-primary"
                  disabled={!canInstall || dryRunBlocks}
                  title={dryRunBlocks ? "锚点不齐，装不上" : "会退出 Cursor，改动前自动备份"}
                  onClick={() =>
                    void guarded(status.complete ? "reinstall" : "install", () => sand.install(optionsForInstall))
                  }
                >
                  {busy ? <Spinner /> : <Icon name="sand" size={14} />}
                  {status.complete ? "重新安装（应用当前选项）" : "安装 Sand 补丁"}
                </button>
              ) : null}
            </div>
          ) : null}
        </>
      )}

      <RemoteHosts />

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
        <BackupsModal
          backups={backups}
          busy={busy}
          onClose={() => setShowBackups(false)}
          onRestore={(id) =>
            void (async () => {
              const b = backups.find((x) => x.id === id);
              const ok = await confirm(
                `把${b ? `「${b.operation}」` : "这次改动"}之前的原始文件写回。${localPatchWarning(relaunch)}`,
                {
                  title: "还原原始文件？",
                  okLabel: relaunch ? "还原并重启" : "还原",
                  danger: true,
                },
              );
              if (!ok) return;
              setShowBackups(false);
              await run("restore", () => sand.restoreBackup(id, relaunch));
            })()
          }
          onRemove={async (id) => {
            const ok = await confirm("删掉后就不能再用它还原。", {
              title: "删除这份备份？",
              okLabel: "删除",
              danger: true,
            });
            if (!ok) return;
            try {
              await sand.removeBackup(id);
              toast.ok("已删除备份");
            } catch (e) {
              toast.error("删除备份失败", { detail: e });
            }
            sand.backups().then(setBackups, setError);
          }}
        />
      ) : null}
    </div>
  );
}

/**
 * 装 / 卸 / 还原的进度框（CRSR、Sand、远程主机共用）。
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
  steps: SandProgress[];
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
              <span>{STEP_LABEL[s.step]}</span>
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

/** 已匹配 / 需要匹配的锚点总数。`wouldHit` 是装上之后会补齐的那部分。 */
function tally(markers: MarkerCounts, wouldHit: MarkerCounts | null) {
  let need = 0;
  let have = 0;
  let add = 0;
  for (const row of MARKER_ROWS) {
    if (row.need === null) continue;
    need += row.need;
    const h = Math.min(markers[row.key], row.need);
    have += h;
    add += Math.min(wouldHit?.[row.key] ?? 0, row.need - h);
  }
  return { need, have, add };
}

/**
 * 顶部那张状态卡。
 *
 * 一眼要答的是「现在装成什么样了」，所以主角是**一个比例**：37 / 37 处锚点匹配。
 * 之前只有一行文字，看不出「不完整」到底差多少 —— 差 1 处和差 30 处是两回事。
 * 条子上第二段是「装上之后会补齐的部分」，用半透明品牌色，和已匹配的那段区分开。
 */
function StatusCard({ status }: { status: SandStatus }) {
  const t = tally(status.markers, status.dryRun?.wouldHit ?? null);
  const state = status.complete ? "Sand 通道已启用" : status.installed ? "安装不完整" : "Cursor 原版";
  const dot = status.complete ? "is-ok" : status.installed ? "is-warn" : "is-off";

  // 状态只靠那颗点和进度条着色；原来标题旁还跟一枚同义的彩色标签，删掉。
  return (
    <div className={`sandcard${status.complete ? " is-live" : ""}`}>
      <div className="sandcard-head">
        <span className={`sand-dot ${dot}`} />
        <strong className="sandcard-state">{state}</strong>
        <span className="grow" />
        <span className="sandcard-n">
          <b>{t.have}</b>
          <span className="faint"> / {t.need}</span> 处匹配
        </span>
      </div>

      <div className="sand-bar">
        <i className="is-have" style={{ width: `${t.need ? (t.have / t.need) * 100 : 0}%` }} />
        <i className="is-add" style={{ width: `${t.need ? (t.add / t.need) * 100 : 0}%` }} />
      </div>

      <div className="sandcard-meta">
        <span className="mono">Cursor {status.cursorVersion ?? "未知"}</span>
        <span>{status.versionSupported ? "已适配" : `补丁适配 ${status.supportedVersion}`}</span>
        {status.patchedFiles.length > 0 ? <span>已改 {status.patchedFiles.length} 个文件</span> : null}
        {status.dryRun && status.dryRun.filesToChange > 0 ? (
          <span>将改动 {status.dryRun.filesToChange} 个文件</span>
        ) : null}
        {status.remainingIde > 0 ? <span>残留 ide {status.remainingIde} 处</span> : null}
      </div>
    </div>
  );
}

/**
 * 补丁清单。
 *
 * 每行是「第几个 · 锚点名 · 这是干嘛的 · 匹配了几处 · 齐没齐」。之前只有英文标识和一个
 * 数字，对着代码才读得懂；这一页恰恰是给「装之前想看看会改什么」的人看的。
 */
function MarkerTable({
  markers,
  wouldHit,
}: {
  markers: MarkerCounts;
  wouldHit: MarkerCounts | null;
}) {
  return (
    <div className="patches">
      {MARKER_ROWS.map((row, i) => {
        const have = markers[row.key];
        const add = wouldHit?.[row.key] ?? 0;
        const optional = row.need === null;
        // 三态，不是两态：**已经到位**和**装完才会到位**不该长得一样 —— 后者现在还没生效。
        const state = optional
          ? "none"
          : have === row.need
            ? "ok"
            : have + add === row.need
              ? "will"
              : "bad";
        return (
          <div key={row.key} className={`patch${optional ? " is-optional" : ""}`}>
            <span className="patch-i">{String(i + 1).padStart(2, "0")}</span>
            <span className="patch-k truncate">{row.label}</span>
            <span className="patch-d truncate">{row.desc}</span>
            <span className="patch-n">
              <b>{have}</b>
              {add > 0 ? <span className="patch-add">+{add}</span> : null}
              {!optional ? <span className="faint"> / {row.need}</span> : null}
            </span>
            <span
              className={`patch-s is-${state}`}
              title={
                state === "will" ? "装完才会到位" : state === "bad" ? "锚点没对上" : undefined
              }
            >
              {state === "none" ? "—" : state === "bad" ? <Icon name="close" size={11} /> : <Icon name="check" size={12} />}
            </span>
          </div>
        );
      })}
    </div>
  );
}

function BackupsModal({
  backups,
  busy,
  onClose,
  onRestore,
  onRemove,
}: {
  backups: SandBackup[];
  busy: boolean;
  onClose: () => void;
  onRestore: (id: string) => void;
  onRemove: (id: string) => Promise<void>;
}) {
  return (
    <Modal title="备份" subtitle="改动前的原始文件，可整份写回。" onClose={onClose} wide>
      {backups.length === 0 ? (
        <Empty title="还没有备份" />
      ) : (
        <div className="opts is-flush">
          {[...backups].reverse().map((b) => (
            <Opt
              key={b.id}
              icon="archive"
              tone={b.state === "rolled_back" ? "bad" : b.state === "committed" ? undefined : "warn"}
              title={
                <>
                  <span className="mono">{b.operation}</span>
                  <Tag tone={b.state === "committed" ? "ok" : b.state === "rolled_back" ? "bad" : "warn"}>{b.state}</Tag>
                </>
              }
              desc={`${timeAgo(b.createdAt)} · Cursor ${b.cursorVersion} · ${b.files} 个文件${b.error ? ` · ${b.error}` : ""}`}
            >
              <span className="opt-acts">
                <button
                  type="button"
                  className="btn btn-sm btn-icon btn-quiet"
                  data-tip="写回这份备份"
                  aria-label="还原这份备份"
                  disabled={busy}
                  onClick={() => onRestore(b.id)}
                >
                  <Icon name="undo" size={13} />
                </button>
                <button
                  type="button"
                  className="btn btn-sm btn-icon btn-quiet btn-danger"
                  aria-label="删除"
                  disabled={busy}
                  onClick={() => void onRemove(b.id)}
                >
                  <Icon name="trash" size={13} />
                </button>
              </span>
            </Opt>
          ))}
        </div>
      )}
    </Modal>
  );
}
