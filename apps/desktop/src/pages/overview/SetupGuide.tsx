/**
 * 首次使用引导：账本里一条请求都还没有时，用量那张卡换成这四步。
 *
 * 一张白卡横排四格，格与格之间一道发丝线（和顶上的状态带同一种分法）。每格：序号圈、标题、
 * 一句说明、一枚轻键。不强制顺序 —— 每格的键都能点，只把第一处没完成的标成「下一步」：
 * 序号圈填墨、键换成墨色（这一页唯一的主键）。完成的那格序号换成勾、键收起。
 */
import { go, type Route } from "../../shell/nav";
import { Icon } from "../../ui/primitives";
import { T } from "../../ui/terms";
import { nextSetupStep, setupProgress, type SetupFacts, type SetupStepId } from "./setup";

interface Step {
  id: SetupStepId;
  title: string;
  desc: string;
  action: string;
  run: () => void;
}

export function SetupGuide({
  facts,
  startingGateway,
  onStartGateway,
  onGo,
}: {
  facts: SetupFacts;
  /** 第一步的「开启网关」正在转。 */
  startingGateway: boolean;
  onStartGateway: () => void;
  onGo: (r: Route) => void;
}) {
  const done = setupProgress(facts);
  const next = nextSetupStep(done);
  const steps: Step[] = [
    { id: "gateway", title: "开启本地网关", desc: "客户端的请求都经它转给上游", action: T.gatewayStart, run: onStartGateway },
    { id: "source", title: "添加首个号源", desc: "登录 Cursor、ChatGPT 等订阅账号，或填一个供应商 API Key", action: "去添加账号", run: () => onGo(go("accounts")) },
    { id: "channel", title: "网关选号", desc: "勾选各平台可用账号参与本地网关，自动聚合并暴露模型", action: "去网关选号", run: () => onGo(go("connect", { connectTab: "pool" })) },
    { id: "client", title: "一键接入客户端", desc: "给 Claude Code、Codex 等写好配置，指向本地网关", action: "去接入", run: () => onGo(go("connect")) },
  ];
  const finished = steps.filter((s) => done[s.id]).length;

  return (
    <section className="ovw-card ovw-setup" aria-label="开始使用">
      <header className="ovw-card-head">
        <h2 className="ovw-card-title">开始使用</h2>
        {/* 四步都好了但还没有请求：说一句在等什么，免得像卡住了。 */}
        <p className="ovw-setup-note truncate">{next == null ? "都就绪了，等第一条请求进来，这里会变成用量走势" : "接好这四步，请求和用量就会记在这里"}</p>
        <span className="grow" />
        <span className="ovw-setup-count num" aria-label={`已完成 ${finished} 步，共 ${steps.length} 步`}>
          {finished} / {steps.length}
        </span>
      </header>

      <ol className="ovw-setup-steps">
        {steps.map((s, i) => {
          const ok = done[s.id];
          const isNext = s.id === next;
          const busy = s.id === "gateway" && startingGateway;
          return (
            <li key={s.id} className={`ovw-step${ok ? " is-done" : ""}${isNext ? " is-next" : ""}`} aria-current={isNext ? "step" : undefined}>
              {ok ? (
                <span className="ovw-step-n" role="img" aria-label="已完成">
                  <Icon name="check" size={12} />
                </span>
              ) : (
                <span className="ovw-step-n num" aria-hidden>
                  {i + 1}
                </span>
              )}
              <p className="ovw-step-title">{s.title}</p>
              <p className="ovw-step-desc">{s.desc}</p>
              {ok ? null : (
                <button type="button" className={`ti-key is-sm ovw-step-key${isNext ? " is-ink" : ""}`} disabled={busy} onClick={s.run}>
                  {busy ? "开启中…" : s.action}
                </button>
              )}
            </li>
          );
        })}
      </ol>
    </section>
  );
}
