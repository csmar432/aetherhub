#!/usr/bin/env node
// 线协议层的端到端测试：三种方言（Anthropic Messages / OpenAI Chat / OpenAI Responses）
// × Kiro 全部模型 × 流式与非流式 × 工具调用往返 × 多轮 × 错误路径。
//
// 对着正在跑的本机网关（默认 http://127.0.0.1:8695），走真实的 Kiro 号池。串行执行、请求都很小，
// 网关是共享的，别人的批量任务可能正在用同一个号池。账本核对只看本脚本用到的模型。
//
//   node scripts/e2e/wire.mjs                 # 全部
//   node scripts/e2e/wire.mjs --only models   # models | depth | errors | cache
//   node scripts/e2e/wire.mjs --fast          # 模型覆盖只测每个系列的代表
//
// 需要 Node 22（见 apps/desktop 的 vitest 说明；这里只用到 fetch，Node 20+ 也行）。
import { ENV, Report, http, sse, key, ledgerMaxId, ledgerSince, sleep, solidPng } from "./lib.mjs";

const args = process.argv.slice(2);
const only = args.includes("--only") ? args[args.indexOf("--only") + 1] : null;
const fast = args.includes("--fast");
const want = (g) => !only || only === g;

const report = new Report("wire");

// 网关对外报的 Kiro 模型（以 /v1/models 为准，不在这里写死）。
const listed = await http("/v1/models");
if (listed.status !== 200) {
  console.error(`连不上网关 ${ENV.base}：${listed.status} ${listed.error ?? listed.text?.slice(0, 120)}`);
  process.exit(2);
}
const allKiro = listed.json.data.map((m) => m.id).filter((id) => id.startsWith("kiro/"));
if (allKiro.length === 0) {
  console.error("网关没有列出任何 kiro/ 模型：Kiro 通道没号？");
  process.exit(2);
}
console.log(`网关 ${ENV.base}，Kiro 模型 ${allKiro.length} 个\n`);

// 系列代表（--fast 用）：每个系列取一个，思考变体各取一个。
const representatives = [
  "kiro/kiro-claude-opus-5.5-thinking",
  "kiro/kiro-claude-opus-4.5",
  "kiro/kiro-claude-sonnet-5",
  "kiro/kiro-claude-sonnet-4.5-thinking",
  "kiro/kiro-claude-sonnet-4",
  "kiro/kiro-claude-haiku-4.5",
  "kiro/kiro-gpt-5.6-sol",
].filter((m) => allKiro.includes(m));
const modelsUnderTest = fast ? representatives : allKiro;

// ---------- 三种方言的最小请求 / 解析 ----------

// 已知、有意不处理的差异：Kiro 通路把 max_tokens / stop_sequences 当作不存在（上游收下但不生效，
// 2026-10 实测）。做到了就记通过；没做到只记一条说明，不算失败——上游哪天开始认了，这里自然变绿。
const knownGap = (group, name, ok, detail) =>
  report.add(group, name, ok ? true : "info", ok ? detail : `已知、不处理：${detail}`);
const PROMPT = "只回答一个字：好";

const dialects = {
  anthropic: {
    path: "/v1/messages",
    body: (model, extra = {}) => ({ model, max_tokens: 256, messages: [{ role: "user", content: PROMPT }], ...extra }),
    text: (j) => (j.content ?? []).filter((b) => b.type === "text").map((b) => b.text).join(""),
    finish: (j) => j.stop_reason,
    usage: (j) => ({ in: j.usage?.input_tokens, out: j.usage?.output_tokens }),
    toolCalls: (j) => (j.content ?? []).filter((b) => b.type === "tool_use").map((b) => ({ id: b.id, name: b.name, args: b.input })),
  },
  openai: {
    path: "/v1/chat/completions",
    body: (model, extra = {}) => ({ model, max_tokens: 256, messages: [{ role: "user", content: PROMPT }], ...extra }),
    text: (j) => j.choices?.[0]?.message?.content ?? "",
    finish: (j) => j.choices?.[0]?.finish_reason,
    usage: (j) => ({ in: j.usage?.prompt_tokens, out: j.usage?.completion_tokens }),
    toolCalls: (j) =>
      (j.choices?.[0]?.message?.tool_calls ?? []).map((t) => ({ id: t.id, name: t.function?.name, args: safeJson(t.function?.arguments) })),
  },
  responses: {
    path: "/v1/responses",
    body: (model, extra = {}) => ({ model, max_output_tokens: 256, input: PROMPT, stream: false, ...extra }),
    text: (j) =>
      (j.output ?? [])
        .filter((o) => o.type === "message")
        .flatMap((o) => o.content ?? [])
        .map((c) => c.text ?? "")
        .join(""),
    finish: (j) => j.status,
    usage: (j) => ({ in: j.usage?.input_tokens, out: j.usage?.output_tokens }),
    toolCalls: (j) => (j.output ?? []).filter((o) => o.type === "function_call").map((o) => ({ id: o.call_id, name: o.name, args: safeJson(o.arguments) })),
  },
};

function safeJson(s) {
  try {
    return typeof s === "string" ? JSON.parse(s) : s;
  } catch {
    return undefined;
  }
}

const weatherTool = {
  anthropic: [{ name: "get_weather", description: "查询城市天气", input_schema: { type: "object", properties: { city: { type: "string" } }, required: ["city"] } }],
  openai: [{ type: "function", function: { name: "get_weather", description: "查询城市天气", parameters: { type: "object", properties: { city: { type: "string" } }, required: ["city"] } } }],
  responses: [{ type: "function", name: "get_weather", description: "查询城市天气", parameters: { type: "object", properties: { city: { type: "string" } }, required: ["city"] } }],
};

/** 一个请求，带重试：Kiro 偶尔 429 / 额度 402 / 超时，这些不是被测对象。 */
async function call(dialect, model, extra, { retries = 2 } = {}) {
  const d = dialects[dialect];
  let last;
  for (let i = 0; i <= retries; i++) {
    last = await http(d.path, { method: "POST", body: d.body(model, extra), timeoutMs: 150_000 });
    if (last.status === 200) return last;
    if (![429, 502, 503, 504].includes(last.status) && last.status !== 0) return last;
    await sleep(1500 * (i + 1));
  }
  return last;
}

const errText = (r) => `${r.status} ${r.error ?? r.json?.error?.message ?? r.json?.message ?? r.text?.slice(0, 140)}`;

// ======================================================================
// A. 模型覆盖：每个 Kiro 模型 × 三种方言
// ======================================================================
if (want("models")) {
  console.log("A. 模型覆盖（每个模型 × 三种方言，非流式）");
  const startId = ledgerMaxId();
  const usedModels = new Set();
  for (const model of modelsUnderTest) {
    usedModels.add(model);
    for (const name of Object.keys(dialects)) {
      const d = dialects[name];
      const r = await call(name, model);
      const ok = r.status === 200 && d.text(r.json).trim().length > 0;
      report.add(
        "models",
        `${model} · ${name}`,
        ok,
        ok ? `${r.ms} ms · ${JSON.stringify(d.text(r.json).slice(0, 12))} · ${JSON.stringify(d.usage(r.json))}` : errText(r),
      );
      await sleep(250);
    }
  }
  // 账本核对：这些请求全部落在 kiro 通道，没有任何一条被路由到别处。
  const rows = ledgerSince(startId, [...usedModels]);
  const offKiro = rows.filter((x) => x.channel !== "kiro");
  report.add("models", "账本：本组请求全部落在 kiro 通道", offKiro.length === 0, offKiro.length ? `${offKiro.length} 条落在别处：${[...new Set(offKiro.map((x) => x.channel))]}` : `${rows.length} 行`);
  const dialectsSeen = new Set(rows.map((x) => x.dialect));
  report.add("models", "账本：三种方言都有记录", ["anthropic", "openai", "responses"].every((x) => dialectsSeen.has(x)), [...dialectsSeen].join(","));
}

// ======================================================================
// B. 功能深度（代表模型）
// ======================================================================
if (want("depth")) {
  console.log("\nB. 功能深度");
  const M = allKiro.includes("kiro/kiro-claude-sonnet-4.5") ? "kiro/kiro-claude-sonnet-4.5" : representatives[0];
  // 测「推理内容不被吞、不混进正文」得用真会输出推理的模型。kiro-claude-sonnet-5-thinking 在 Kiro 上
  // 从不返回思考块（2026-11-01 实测：不同预算、不同题目 6/6 都没有），拿它测只会得到「没有」。
  const THINK =
    ["kiro/kiro-claude-sonnet-4.5-thinking", "kiro/kiro-claude-opus-5.5-thinking"].find((m) => allKiro.includes(m)) ??
    allKiro.find((m) => m.endsWith("-thinking"));

  // --- 流式事件完整性 ---
  {
    const r = await sse("/v1/messages", { model: M, max_tokens: 200, stream: true, messages: [{ role: "user", content: "从 1 数到 5，用逗号隔开" }] });
    const names = r.events.map((e) => e.event);
    const text = r.events.filter((e) => e.event === "content_block_delta").map((e) => e.data?.delta?.text ?? "").join("");
    const ordered = names[0] === "message_start" && names.at(-1) === "message_stop" && names.includes("content_block_start") && names.includes("message_delta");
    report.add("anthropic-stream", "事件序列完整（message_start … message_stop）", r.status === 200 && ordered, r.status === 200 ? `${names.length} 个事件 · 首包 ${r.firstMs} ms · ${JSON.stringify(text.slice(0, 20))}` : errText(r));
    const md = r.events.find((e) => e.event === "message_delta")?.data;
    report.add("anthropic-stream", "message_delta 带 stop_reason 与 usage", !!md?.delta?.stop_reason && md?.usage?.output_tokens !== undefined, JSON.stringify({ stop: md?.delta?.stop_reason, usage: md?.usage }));
  }
  {
    const r = await sse("/v1/chat/completions", { model: M, max_tokens: 200, stream: true, stream_options: { include_usage: true }, messages: [{ role: "user", content: "从 1 数到 5，用逗号隔开" }] });
    const data = r.events.map((e) => e.data);
    const text = data.map((d) => d?.choices?.[0]?.delta?.content ?? "").join("");
    const finish = data.map((d) => d?.choices?.[0]?.finish_reason).filter(Boolean).at(-1);
    const done = data.at(-1) === "[DONE]";
    report.add("openai-stream", "chunk 序列以 [DONE] 收尾、带 finish_reason", r.status === 200 && done && !!finish, r.status === 200 ? `${data.length} 个 chunk · 首包 ${r.firstMs} ms · finish=${finish} · ${JSON.stringify(text.slice(0, 20))}` : errText(r));
    const usageChunk = data.find((d) => d && d !== "[DONE]" && d.usage);
    report.add("openai-stream", "stream_options.include_usage 给出 usage", !!usageChunk?.usage, JSON.stringify(usageChunk?.usage ?? null));
  }
  {
    const r = await sse("/v1/responses", { model: M, max_output_tokens: 200, stream: true, input: "从 1 数到 5，用逗号隔开" });
    const names = r.events.map((e) => e.event);
    const completed = r.events.find((e) => e.event === "response.completed")?.data?.response;
    report.add("responses-stream", "事件序列含 created … output_text.delta … completed", r.status === 200 && names.includes("response.created") && names.includes("response.output_text.delta") && !!completed, r.status === 200 ? `${names.length} 个事件 · 首包 ${r.firstMs} ms` : errText(r));
    report.add("responses-stream", "completed 带 usage", completed?.usage?.input_tokens !== undefined, JSON.stringify(completed?.usage ?? null));
  }

  // --- 工具调用往返（强制调用 → 回传 tool_result → 模型据此作答）---
  for (const name of Object.keys(dialects)) {
    const d = dialects[name];
    const first = await call(name, M, name === "anthropic"
      ? { tools: weatherTool.anthropic, tool_choice: { type: "any" }, messages: [{ role: "user", content: "北京今天天气怎么样？请调用工具查询。" }] }
      : name === "openai"
        ? { tools: weatherTool.openai, tool_choice: "required", messages: [{ role: "user", content: "北京今天天气怎么样？请调用工具查询。" }] }
        : { tools: weatherTool.responses, tool_choice: "required", input: "北京今天天气怎么样？请调用工具查询。" });
    const calls = first.status === 200 ? d.toolCalls(first.json) : [];
    const okFirst = calls.length === 1 && calls[0].name === "get_weather" && /北京|beijing/i.test(JSON.stringify(calls[0].args));
    report.add(`${name}-tools`, "模型发起工具调用，参数合法", okFirst, first.status === 200 ? JSON.stringify(calls) : errText(first));
    if (!okFirst) continue;
    const c = calls[0];
    let second;
    if (name === "anthropic") {
      second = await call(name, M, {
        tools: weatherTool.anthropic,
        messages: [
          { role: "user", content: "北京今天天气怎么样？请调用工具查询。" },
          { role: "assistant", content: first.json.content },
          { role: "user", content: [{ type: "tool_result", tool_use_id: c.id, content: "晴，22 度，微风" }] },
        ],
      });
    } else if (name === "openai") {
      second = await call(name, M, {
        tools: weatherTool.openai,
        messages: [
          { role: "user", content: "北京今天天气怎么样？请调用工具查询。" },
          first.json.choices[0].message,
          { role: "tool", tool_call_id: c.id, content: "晴，22 度，微风" },
        ],
      });
    } else {
      second = await call(name, M, {
        tools: weatherTool.responses,
        input: [
          { role: "user", content: "北京今天天气怎么样？请调用工具查询。" },
          ...first.json.output,
          { type: "function_call_output", call_id: c.id, output: "晴，22 度，微风" },
        ],
      });
    }
    const answer = second.status === 200 ? d.text(second.json) : "";
    report.add(`${name}-tools`, "回传工具结果后，模型据此作答", second.status === 200 && /22|晴/.test(answer), second.status === 200 ? JSON.stringify(answer.slice(0, 60)) : errText(second));
  }

  // --- 多轮与系统提示词 ---
  for (const name of ["anthropic", "openai"]) {
    const d = dialects[name];
    const sys = "你只用中文回答，并且每次回答都以“收到：”开头。";
    const r1 = await call(name, M, name === "anthropic"
      ? { system: sys, messages: [{ role: "user", content: "记住暗号是 蓝鲸42。" }] }
      : { messages: [{ role: "system", content: sys }, { role: "user", content: "记住暗号是 蓝鲸42。" }] });
    const t1 = r1.status === 200 ? d.text(r1.json) : "";
    report.add(`${name}-multiturn`, "系统提示词生效（回答以“收到：”开头）", /收到/.test(t1), r1.status === 200 ? JSON.stringify(t1.slice(0, 40)) : errText(r1));
    const r2 = await call(name, M, name === "anthropic"
      ? { system: sys, messages: [{ role: "user", content: "记住暗号是 蓝鲸42。" }, { role: "assistant", content: t1 || "收到：好的。" }, { role: "user", content: "暗号是什么？" }] }
      : { messages: [{ role: "system", content: sys }, { role: "user", content: "记住暗号是 蓝鲸42。" }, { role: "assistant", content: t1 || "收到：好的。" }, { role: "user", content: "暗号是什么？" }] });
    const t2 = r2.status === 200 ? d.text(r2.json) : "";
    report.add(`${name}-multiturn`, "第二轮记得第一轮的内容", /蓝鲸\s*42/.test(t2), r2.status === 200 ? JSON.stringify(t2.slice(0, 40)) : errText(r2));
  }

  // --- 采样参数与停止条件 ---
  {
    const r = await call("anthropic", M, { max_tokens: 400, stop_sequences: ["，"], messages: [{ role: "user", content: "写一句话：今天天气很好，适合出门散步。" }] });
    const t = r.status === 200 ? dialects.anthropic.text(r.json) : "";
    knownGap("params", "stop_sequences 截断输出", r.status === 200 && !t.includes("，") && r.json.stop_reason === "stop_sequence", r.status === 200 ? `stop=${r.json.stop_reason} · ${JSON.stringify(t)}` : errText(r));
  }
  {
    const r = await call("anthropic", M, { max_tokens: 30, messages: [{ role: "user", content: "请写一篇 1000 字的关于大海的文章。" }] });
    knownGap("params", "max_tokens 到顶时 stop_reason = max_tokens", r.status === 200 && r.json.stop_reason === "max_tokens", r.status === 200 ? `stop=${r.json.stop_reason} · out=${r.json.usage?.output_tokens}` : errText(r));
  }
  {
    const r = await call("anthropic", M, { temperature: 0, top_p: 1, messages: [{ role: "user", content: PROMPT }] });
    report.add("params", "temperature / top_p 不会让请求被拒", r.status === 200, r.status === 200 ? `${r.ms} ms` : errText(r));
  }
  {
    const r = await call("anthropic", M, { max_tokens: 64000, messages: [{ role: "user", content: PROMPT }] });
    report.add("params", "Claude Code 默认的 max_tokens=64000 被接受", r.status === 200, r.status === 200 ? `${r.ms} ms` : errText(r));
  }

  // --- 思考变体 ---
  if (THINK) {
    const r = await call("anthropic", THINK, { max_tokens: 2048, thinking: { type: "enabled", budget_tokens: 1024 }, messages: [{ role: "user", content: "17 乘以 23 等于多少？" }] });
    const blocks = r.status === 200 ? r.json.content.map((b) => b.type) : [];
    const answer = r.status === 200 ? dialects.anthropic.text(r.json) : "";
    report.add("thinking", `${THINK}：答对 17×23=391`, r.status === 200 && /391/.test(answer), r.status === 200 ? `blocks=${blocks} · ${JSON.stringify(answer.slice(0, 40))}` : errText(r));
    // 要不要思考由模型自己定：太简单的题它会直接答。所以先问简单的，没有思考再换一道需要推理的；
    // 任何一次出现 thinking_delta 就算推理内容走对了地方。正文里有没有泄漏则每次都查。
    const prompts = ["17 乘以 23 等于多少？", "甲乙丙三人中恰有一人说真话：甲说「乙在说谎」，乙说「丙在说谎」，丙说「甲和乙都在说谎」。谁说的是真话？先推理，再给结论。"];
    let hasThinkDelta = false;
    let lastStream = null;
    let leaked = "";
    for (const content of prompts) {
      const s = await sse("/v1/messages", { model: THINK, max_tokens: 2048, stream: true, thinking: { type: "enabled", budget_tokens: 1024 }, messages: [{ role: "user", content }] });
      lastStream = s;
      if (s.status !== 200) break;
      const think = s.events.some((e) => e.event === "content_block_delta" && e.data?.delta?.type === "thinking_delta");
      const text = s.events.filter((e) => e.event === "content_block_delta" && e.data?.delta?.type === "text_delta").map((e) => e.data.delta.text).join("");
      if (/<\/?thinking>/i.test(text)) leaked += text.slice(0, 50);
      if (think) {
        hasThinkDelta = true;
        break;
      }
    }
    report.add("thinking", "流式输出带 thinking_delta（推理内容没被吞掉或混进正文）", lastStream.status === 200 && hasThinkDelta, lastStream.status === 200 ? `${lastStream.events.length} 个事件 · thinking_delta=${hasThinkDelta}` : errText(lastStream));
    report.add("thinking", "正文里没有泄漏 <thinking> 标签", leaked === "", JSON.stringify(leaked));
  } else {
    report.add("thinking", "思考变体", "skip", "网关没有列出 -thinking 模型");
  }

  // --- 图片输入 ---
  {
    // 96x96 的纯红 PNG。别用 1x1：上游的图像编码会忽略太小的图，模型会说「看不到图片」。
    const png = solidPng(96, 96, [220, 20, 20]);
    const r = await call("anthropic", M, { max_tokens: 100, messages: [{ role: "user", content: [{ type: "image", source: { type: "base64", media_type: "image/png", data: png } }, { type: "text", text: "这张图片整体是什么颜色？只答一个颜色词（中文）。" }] }] });
    const t = r.status === 200 ? dialects.anthropic.text(r.json) : "";
    report.add("vision", "Anthropic 图片块被接受并看得见", r.status === 200 && /红|red/i.test(t), r.status === 200 ? JSON.stringify(t.slice(0, 40)) : errText(r));
    const r2 = await call("openai", M, { max_tokens: 100, messages: [{ role: "user", content: [{ type: "image_url", image_url: { url: `data:image/png;base64,${png}` } }, { type: "text", text: "这张图片整体是什么颜色？只答一个颜色词（中文）。" }] }] });
    const t2 = r2.status === 200 ? dialects.openai.text(r2.json) : "";
    report.add("vision", "OpenAI image_url 被接受并看得见", r2.status === 200 && /红|red/i.test(t2), r2.status === 200 ? JSON.stringify(t2.slice(0, 40)) : errText(r2));
  }

  // --- 长上下文 ---
  {
    const filler = "这是一段用来撑长上下文的填充文字，没有任何含义。".repeat(2500); // ~ 60k 字符
    const r = await call("anthropic", M, { max_tokens: 60, messages: [{ role: "user", content: `${filler}\n\n以上全是填充。请只回答：收到` }] });
    const t = r.status === 200 ? dialects.anthropic.text(r.json) : "";
    report.add("long-context", "约 6 万字符的输入能正常处理", r.status === 200 && /收到/.test(t), r.status === 200 ? `${r.ms} ms · in=${r.json.usage?.input_tokens} · ${JSON.stringify(t.slice(0, 20))}` : errText(r));
  }

  // --- 并发（号池 3 个号；别压太狠）---
  {
    const t0 = Date.now();
    const rs = await Promise.all(Array.from({ length: 4 }, () => call("anthropic", M)));
    const okN = rs.filter((r) => r.status === 200).length;
    report.add("concurrency", "4 路并发请求全部成功", okN === 4, `${okN}/4 · 墙钟 ${Date.now() - t0} ms · 单个 ${rs.map((r) => r.ms).join("/")} ms`);
  }
}

// ======================================================================
// C. 错误路径：客户端要能看懂错误
// ======================================================================
if (want("errors")) {
  console.log("\nC. 错误路径");
  const M = "kiro/kiro-claude-haiku-4.5";
  const raw = async (path, body, headers) => http(path, { method: "POST", body, headers, timeoutMs: 60_000 });

  {
    const r = await fetch(ENV.base + "/v1/messages", { method: "POST", headers: { "x-api-key": "nx-0000000000000000000000000000dead", "content-type": "application/json", "anthropic-version": "2023-06-01" }, body: JSON.stringify({ model: M, max_tokens: 10, messages: [{ role: "user", content: "x" }] }) });
    const t = await r.text();
    report.add("errors", "错误口令 → 401", r.status === 401, `${r.status} ${t.slice(0, 100)}`);
  }
  {
    const r = await fetch(ENV.base + "/v1/messages", { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ model: M, max_tokens: 10, messages: [{ role: "user", content: "x" }] }) });
    report.add("errors", "没带口令 → 401", r.status === 401, `${r.status}`);
  }
  {
    const r = await raw("/v1/messages", { model: "kiro/kiro-claude-does-not-exist", max_tokens: 10, messages: [{ role: "user", content: "x" }] });
    report.add("errors", "不存在的 Kiro 模型 → 明确的 4xx 且是 JSON 错误体", r.status >= 400 && r.status < 500 && !!r.json, errText(r));
  }
  {
    const r = await raw("/v1/messages", { model: M, max_tokens: 10, messages: [] });
    report.add("errors", "空 messages → 400", r.status === 400, errText(r));
  }
  {
    const r = await raw("/v1/messages", "{ not json", {});
    report.add("errors", "畸形 JSON → 4xx，不是 5xx", r.status >= 400 && r.status < 500, errText(r));
  }
  // 注意：这里故意不测「缺 model」。网关对空模型名的设计是走默认通道（routes.rs 规则 3），
  // 默认通道若是 ChatGPT，这条请求会真的花掉 ChatGPT 账号的额度——测试不该去消耗另一条通道。
  {
    const r = await raw("/v1/chat/completions", { model: M, messages: [{ role: "user", content: "x" }], max_tokens: -5 });
    report.add("errors", "非法 max_tokens 不会让网关崩（4xx 或被修正都可）", r.status !== 0 && r.status < 500, errText(r));
  }
  {
    // 错误体的方言要对：Anthropic 方言的错误是 {type:"error", error:{type, message}}
    const r = await raw("/v1/messages", { model: M, max_tokens: 10, messages: [] });
    report.add("errors", "Anthropic 方言的错误体形态正确", r.json?.type === "error" && typeof r.json?.error?.message === "string", JSON.stringify(r.json)?.slice(0, 120));
    const o = await raw("/v1/chat/completions", { model: M, messages: [] });
    report.add("errors", "OpenAI 方言的错误体形态正确", typeof o.json?.error?.message === "string", JSON.stringify(o.json)?.slice(0, 120));
  }
  {
    // 客户端中途断开后，网关还活着、下一个请求正常
    const ctl = new AbortController();
    const p = fetch(ENV.base + "/v1/messages", { method: "POST", signal: ctl.signal, headers: { "x-api-key": key(), "content-type": "application/json", "anthropic-version": "2023-06-01" }, body: JSON.stringify({ model: M, max_tokens: 800, stream: true, messages: [{ role: "user", content: "写一篇 500 字的短文" }] }) }).catch(() => null);
    await sleep(700);
    ctl.abort();
    await p;
    await sleep(800);
    const r = await http("/healthz", { timeoutMs: 5000 });
    const next = await call("anthropic", M);
    report.add("errors", "客户端中途断开后，网关仍可用", r.status === 200 && next.status === 200, `healthz ${r.status} · 下一个请求 ${next.status} ${next.ms} ms`);
  }
}

// ======================================================================
// D. 提示词缓存：Kiro 不报缓存，网关按实测的规则预测（crates/aetherhub-gateway/src/kiro/cache.rs）。
//    这里核对预测接上了线：同一个会话的后几轮要报出 cache_read，开头改一个字就是冷的，账本记的
//    和客户端看到的是同一组数。「空闲 5 分钟失效」要等太久，只在单元测试里测。
//    gpt 系列的上游缓存按会话号路由，会话号是网关从开场白推出来的（inbound::parse::conversation_key），
//    它要是跨轮不稳，这里第二轮就会是冷的。
// ======================================================================
if (want("cache")) {
  console.log("\nD. 提示词缓存（预测）");
  const startId = ledgerMaxId();
  const models = ["kiro/kiro-claude-haiku-4.5", "kiro/kiro-gpt-5.6-luna"].filter((m) => allKiro.includes(m));
  for (const model of models) {
    // 每次跑都换一份内容：上一次跑留下的缓存不能让这次的第一轮变热。
    const salt = Math.random().toString(36).slice(2, 10);
    const log = (title) =>
      `${title}\n${Array.from({ length: 300 }, (_, i) => `记录 ${salt}-${i}：设备 D${(i * 7919) % 1000} 状态 ${["正常", "告警", "离线", "恢复"][i % 4]}。`).join("\n")}`;
    const ask = (...messages) => call("anthropic", model, { max_tokens: 20, messages });
    // Anthropic 口径：input_tokens 只算没命中的，总输入 = 三项相加。
    const share = (r) => {
      const u = r.json?.usage ?? {};
      const read = u.cache_read_input_tokens ?? 0;
      const total = (u.input_tokens ?? 0) + read + (u.cache_creation_input_tokens ?? 0);
      return { read, total, pct: total ? read / total : 0 };
    };
    const show = (r) => (r.status === 200 ? (({ read, total, pct }) => `读 ${read}/${total}（${Math.round(pct * 100)}%）`)(share(r)) : errText(r));

    const q1 = { role: "user", content: `${log("下面是一份设备日志，请记住。")}\n\n只回答：收到` };
    const r1 = await ask(q1);
    const a1 = { role: "assistant", content: (r1.status === 200 && dialects.anthropic.text(r1.json).trim()) || "收到" };
    const r2 = await ask(q1, a1, { role: "user", content: "第二个问题：只回答：好" });
    const r3 = await ask(q1, a1, { role: "user", content: "第三个问题：只回答：行" });
    // 第一条消息里改一个标点：这条和它后面的全部不命中，只剩网关自己写的开头。
    const edited = { role: "user", content: `${log("下面是一份设备日志，请记住！")}\n\n只回答：收到` };
    const r4 = await ask(edited, a1, { role: "user", content: "第四个问题：只回答：好" });
    // 新来的一条有几千个 token（读了个大文件）：Claude 读缓存有尾部长度限制，这一轮一点也读不到；
    // gpt 是普通的前缀缓存，照样读到前面的。下一轮新来的又小了，两家都把整段（连同那条大的）接上。
    const big = { role: "user", content: `${" hello".repeat(3000)}\n\n只回答：好` };
    const r5 = await ask(q1, a1, big);
    const a2 = { role: "assistant", content: (r5.status === 200 && dialects.anthropic.text(r5.json).trim()) || "好" };
    const r6 = await ask(q1, a1, big, a2, { role: "user", content: "第六个问题：只回答：行" });

    const bare = model.replace(/^kiro\//, "");
    // 内容是新的，所以基本是冷的。不要求恰好是 0：网关写的开头（日期那一条）各个会话共用，
    // 5 分钟内别的请求发过它，Claude 上就会命中那几百个 token，这是真的命中。
    report.add("cache", `${bare}：第一轮基本是冷的（<20%）`, r1.status === 200 && share(r1).pct < 0.2, show(r1));
    report.add("cache", `${bare}：对话长一轮，之前发过的绝大部分命中（>60%）`, r2.status === 200 && share(r2).pct > 0.6, show(r2));
    report.add("cache", `${bare}：同一段历史换个新问题，照样命中（>60%）`, r3.status === 200 && share(r3).pct > 0.6, show(r3));
    report.add("cache", `${bare}：开头改一个字，不再命中（<20%）`, r4.status === 200 && share(r4).pct < 0.2, show(r4));
    const isClaude = model.includes("claude");
    report.add(
      "cache",
      `${bare}：新来一条几千 token 的大消息，${isClaude ? "读不到缓存（<20%）" : "照样读到前面的（>50%）"}`,
      r5.status === 200 && (isClaude ? share(r5).pct < 0.2 : share(r5).pct > 0.5),
      show(r5),
    );
    report.add("cache", `${bare}：再下一轮新来的又小了，整段（连同那条大消息）接上（>60%）`, r6.status === 200 && share(r6).pct > 0.6, show(r6));
    const sums = [r1, r2, r3, r4].every((r) => r.status === 200 && share(r).total > 0);
    report.add("cache", `${bare}：拆出缓存不改输入总数（四轮总数同一量级）`, sums && share(r2).total > share(r1).total * 0.9 && share(r2).total < share(r1).total * 1.3, [r1, r2, r3, r4].map((r) => share(r).total).join(" / "));
  }
  // 账本里记的就是客户端看到的：第一行基本是冷的，之后至少两行大部分命中。
  const rows = ledgerSince(startId, models);
  for (const model of models) {
    const mine = rows.filter((x) => x.model === model && x.ok);
    const pct = (x) => x.cache_read / Math.max(1, x.input_tokens + x.cache_read + x.cache_write);
    const warm = mine.filter((x) => pct(x) > 0.6).length;
    report.add("cache", `账本：${model.replace(/^kiro\//, "")} 第一行基本是冷的，之后有大部分命中的行`, mine.length >= 6 && pct(mine[0]) < 0.2 && warm >= 2, `${mine.length} 行 · cache_read=${mine.map((x) => x.cache_read).join("/")}`);
  }
}

process.exit(report.summary() ? 0 : 1);
