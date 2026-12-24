#!/usr/bin/env node
// Mesh 端到端：另一台机器当「使用方」，借本机应用（出借方）的 Kiro 通道，走真实的协调服务器、
// 端到端加密、出借方真去调 Kiro。
//
//   NEXUS_E2E_MESH_HOST=ubuntu@203.0.113.7 node scripts/e2e/mesh.mjs
//   ... --only basic,models,depth,limits,security,errors,ledger,soak      # 默认就是这些
//   ... --only recover        # 出借方应用重启期间跑：测隧道断了之后多久自己恢复
//   ... --only revoked        # 出借方在应用里点了「撤销授权」之后跑：必须被拒
//   ... --fast                # 模型覆盖只测每个系列的代表
//   ... --soak-n 120          # 稳定性小测的请求数（并发固定为 2，等于出借方的上限）
//
// 前提
// - 那台机器的 ~/aetherhub-mesh-test/（可用 NEXUS_E2E_MESH_DIR 改）里有 `mesh_node`（交叉编译：
//   `cargo zigbuild --release -p aetherhub-mesh --example mesh_node --target x86_64-unknown-linux-musl`）
//   和已经配对好的 node.json（`mesh_node --state node.json pair <配对码>`，指纹要和出借方应用里
//   显示的逐位核对，见 README）。
// - 本机应用开着，Mesh 已启用、角色是出借方，并共享了 kiro 通道。
// - 本机能 ssh 到那台机器（免密码）。连接复用同一条 ssh，不会每个场景新建一次。
//
// 这台机器上只会出现 `mesh_node`、node.json，以及本脚本创建的 stranger.json / ghost.json
// （两个临时身份，跑完 `--cleanup` 会删）。不读也不动它的其它任何东西。
import { homedir } from "node:os";
import { join } from "node:path";
import { ENV, Report, cleanEnv, ledgerMaxId, ledgerSince, lenderConcurrencyLimit, run, sleep, solidPng } from "./lib.mjs";

const args = process.argv.slice(2);
const flag = (n) => args.includes(n);
const opt = (n, d) => (args.includes(n) ? args[args.indexOf(n) + 1] : d);
const only = opt("--only", null);
const fast = flag("--fast");
const soakN = Number(opt("--soak-n", 120));
const DEFAULT_OFF = ["recover", "revoked"];
const want = (g) => (only ? only.split(",").includes(g) : !DEFAULT_OFF.includes(g));

const HOST = process.env.NEXUS_E2E_MESH_HOST;
const DIR = process.env.NEXUS_E2E_MESH_DIR ?? "aetherhub-mesh-test";
if (!HOST) {
  console.error("需要 NEXUS_E2E_MESH_HOST，例如 ubuntu@203.0.113.7（那台当使用方的机器）");
  process.exit(2);
}

// ---------- 远程执行 ----------

const shq = (s) => `'${String(s).replace(/'/g, `'\\''`)}'`;
const SSH = [
  "-o", "BatchMode=yes",
  "-o", "ConnectTimeout=20",
  "-o", "ServerAliveInterval=15",
  // 一条连接复用到底：反复新建 ssh 连接在有的服务器上会被限速，随机报「Connection closed」。
  "-o", "ControlMaster=auto",
  "-o", `ControlPath=${join(ENV.homes, "ssh-%C")}`,
  "-o", "ControlPersist=600",
  HOST,
];

/** 在远端跑一条命令。ssh 自己连不上（退出码 255）时隔一会重试，别的退出码原样交回。 */
async function remote(cmd, { input, timeoutMs = 300_000 } = {}) {
  let last;
  for (let attempt = 1; attempt <= 4; attempt++) {
    last = await run("ssh", [...SSH, cmd], { env: cleanEnv({ HOME: homedir() }), input, timeoutMs });
    if (last.code !== 255) return last;
    await sleep(5000 * attempt);
  }
  return last;
}

const node = (state, sub, flags = []) =>
  `cd ~/${DIR} && ./mesh_node --state ${state} ${sub} ${flags.map(shq).join(" ")}`;

const parseLines = (stdout) =>
  stdout
    .split("\n")
    .filter((l) => l.startsWith("{"))
    .map((l) => {
      try {
        return JSON.parse(l);
      } catch {
        return null;
      }
    })
    .filter(Boolean);

/**
 * 发 `times` 次同一个请求（最多 `concurrency` 个同时在途），返回每次的结果。
 * 结果形状见 mesh_node 的 `call` 子命令：{ ok, text, thinking, tool_calls, finish, tokens, first_ms, total_ms, error }。
 */
async function call(payload, { model, channel, times = 1, concurrency = 1, timeout = 120, state = "node.json" } = {}) {
  const flags = ["--model", model, "--timeout", String(timeout), "--times", String(times), "--concurrency", String(concurrency)];
  if (channel) flags.push("--channel", channel);
  const waves = Math.ceil(times / concurrency);
  const r = await remote(node(state, "call", flags), { input: JSON.stringify(payload), timeoutMs: (timeout + 30) * 1000 * waves });
  const rows = parseLines(r.stdout);
  if (rows.length === 0) {
    return [{ ok: false, error: { code: "NO_OUTPUT", message: `退出码 ${r.code}；${(r.stderr || r.stdout).trim().slice(0, 300)}` }, text: "", thinking: "", tool_calls: [] }];
  }
  return rows;
}
const one = async (payload, opts) => (await call(payload, opts))[0];

const errText = (r) => (r.error ? `${r.error.code}: ${r.error.message}` : "流提前结束（没有收到 Finish）");

// ---------- 场景 ----------

const report = new Report("mesh");
const need = (cond, msg) => {
  if (!cond) throw new Error(typeof msg === "function" ? msg() : msg);
};
async function scenario(group, name, fn) {
  if (!want(group)) return;
  try {
    const detail = await fn();
    report.add(group, name, true, detail ?? "");
  } catch (e) {
    report.add(group, name, false, e?.message ?? String(e));
  }
}
const note = (group, name, detail) => want(group) && report.add(group, name, "info", detail);

const user = (content) => ({ role: "user", content });
const assistant = (content, tool_calls) => ({ role: "assistant", content, ...(tool_calls ? { tool_calls } : {}) });
const chat = (model, messages, extra = {}) => ({ model, messages, stream: true, ...extra });
const WEATHER = {
  type: "function",
  function: {
    name: "get_weather",
    description: "查询城市的天气",
    parameters: { type: "object", properties: { city: { type: "string" } }, required: ["city"] },
  },
};
const PING = "只回答一个字：好";

// 出借方在应用里点「撤销授权」之后：这是唯一要跑的东西。
if (only === "revoked") {
  await scenario("revoked", "被撤销的设备再调用，必须被拒", async () => {
    const r = await one(chat("kiro-claude-haiku-4.5", [user(PING)]), { model: "kiro-claude-haiku-4.5", timeout: 60 });
    need(!r.ok, "撤销之后居然还能调用");
    need(r.error?.code === "UNAUTHORIZED", errText(r));
    need(/授权|撤销|重新配对/.test(r.error.message), `提示不清楚：${r.error.message}`);
    return `${r.error.code}：${r.error.message}`;
  });
  process.exit(report.summary() ? 0 : 1);
}

// 出借方重启期间：先等它掉线，再等它回来，量中断时长和使用方看到的报错。
// 探测用「未开放的模型」：出借方活着就立刻回 FORBIDDEN，不会真去调 Kiro，不花额度。
if (only === "recover") {
  await scenario("recover", "出借方重启后，隧道自己恢复", async () => {
    const probe = chat("kiro-claude-not-shared-probe", [user("x")]);
    const maxWaitMs = Number(opt("--max-min", 30)) * 60_000;
    const t0 = Date.now();
    let downAt = null;
    const seen = new Map();
    while (Date.now() - t0 < maxWaitMs) {
      const r = await one(probe, { model: "kiro-claude-not-shared-probe", channel: "kiro", timeout: 20 });
      const up = r.error?.code === "FORBIDDEN";
      if (!up) {
        downAt ??= Date.now();
        const k = errText(r).slice(0, 110);
        seen.set(k, (seen.get(k) ?? 0) + 1);
      } else if (downAt) {
        const outage = ((Date.now() - downAt) / 1000).toFixed(0);
        const real = await one(chat("kiro-claude-haiku-4.5", [user(PING)]), { model: "kiro-claude-haiku-4.5", timeout: 90 });
        need(real.ok, `隧道回来了，但真实请求失败：${errText(real)}`);
        const errs = [...seen].map(([k, n]) => `${k} ×${n}`).join(" | ");
        return `中断约 ${outage} s 后恢复，真实请求 ${real.total_ms} ms；中断期间使用方看到：${errs}`;
      }
      await sleep(4000);
    }
    throw new Error(downAt ? `掉线后 ${opt("--max-min", 30)} 分钟内没恢复` : `${opt("--max-min", 30)} 分钟内没有观察到出借方掉线（没重启？）`);
  });
  process.exit(report.summary() ? 0 : 1);
}

// 0. 对端信息（后面的场景按它来，不在脚本里写死模型表）
const infoRes = await remote(node("node.json", "models"));
const info = parseLines(infoRes.stdout)[0];
if (!info) {
  console.error(`取不到已配对的出借方：退出码 ${infoRes.code}\n${infoRes.stdout}\n${infoRes.stderr}`);
  process.exit(2);
}
console.log(`使用方 ${HOST}  →  出借方 ${info.device}（${info.node_id}）  通道 ${info.channels}  模型 ${info.models.length} 个\n`);

const HAIKU = "kiro-claude-haiku-4.5";
const SONNET = "kiro-claude-sonnet-4.5";
const THINKER = info.models.includes("kiro-claude-opus-5.5-thinking") ? "kiro-claude-opus-5.5-thinking" : info.models.find((m) => m.endsWith("-thinking"));

// ---------- basic ----------

await scenario("basic", "已配对、状态在线、开放了 kiro 通道", async () => {
  need(info.status === "connected", `状态是 ${info.status}`);
  need(info.channels.includes("kiro"), `开放的通道：${info.channels}`);
  need(info.models.includes(HAIKU), "开放的模型里没有 haiku-4.5");
  return `指纹 ${info.fingerprint}`;
});

await scenario("basic", "一问一答", async () => {
  const r = await one(chat(HAIKU, [user(PING)]), { model: HAIKU });
  need(r.ok, errText(r));
  need(r.text.includes("好"), `回复：${JSON.stringify(r.text)}`);
  need((r.tokens ?? 0) > 0, "Finish 帧没带 token 数");
  return `首字 ${r.first_ms} ms · 总 ${r.total_ms} ms · finish=${r.finish} · ${r.tokens} tokens`;
});

await scenario("basic", "流式：长回复边生成边到，不是攒到最后一起发", async () => {
  const r = await one(chat(HAIKU, [user("从 1 数到 300，每个数字单独一行，只输出数字，不要任何别的字")]), { model: HAIKU });
  need(r.ok, errText(r));
  const nums = r.text.split(/\s+/).filter(Boolean).map(Number);
  need(nums.at(-1) === 300 && nums.length >= 290, `只收到 ${nums.length} 个数，最后一个是 ${nums.at(-1)}`);
  need(nums.every((n, i) => n === i + 1), "数字序列有缺漏或乱序");
  // 看增量帧的个数，不看耗时：300 行的回复只有一两帧，就是出借方攒完才发的。
  need(r.deltas >= 5, `300 行的回复只收到 ${r.deltas} 个增量帧：像是攒完才发`);
  return `首字 ${r.first_ms} ms · 总 ${r.total_ms} ms · ${r.deltas} 个增量帧 · ${nums.length} 行`;
});

await scenario("basic", "中文 / 日文 / emoji / 组合字符原样往返", async () => {
  const s = "你好🚀世界 — ünï — 日本語 — 👨‍👩‍👧";
  const r = await one(chat(HAIKU, [user(`把下面这一行原样复述一遍，不要加任何别的字：\n${s}`)]), { model: HAIKU });
  need(r.ok, errText(r));
  need(r.text.includes(s), `收到：${JSON.stringify(r.text)}`);
  return "一字不差";
});

// ---------- models：出借方开放的每个模型各一次 ----------

const representatives = ["kiro-claude-opus-5.5-thinking", "kiro-claude-opus-4.5", "kiro-claude-sonnet-5", "kiro-claude-sonnet-4.5-thinking", HAIKU, "kiro-gpt-5.6-sol"];
for (const model of fast ? info.models.filter((m) => representatives.includes(m)) : info.models) {
  await scenario("models", model, async () => {
    const r = await one(chat(model, [user(PING)]), { model, timeout: 150 });
    need(r.ok, errText(r));
    need(r.text.trim().length > 0, `回复是空的（thinking ${r.thinking.length} 字，finish=${r.finish}）`);
    return `${r.total_ms} ms · ${JSON.stringify(r.text.trim().slice(0, 16))}${r.thinking ? " · 有思考" : ""}`;
  });
}

// ---------- depth ----------

await scenario("depth", "工具调用：返回结构化的 tool_calls，finish=tool_use", async () => {
  const r = await one(chat(SONNET, [user("北京今天天气怎么样？请调用工具查询。")], { tools: [WEATHER] }), { model: SONNET });
  need(r.ok, errText(r));
  need(r.tool_calls.length >= 1, `没有工具调用；回复：${JSON.stringify(r.text.slice(0, 80))}`);
  const t = r.tool_calls[0];
  need(t.name === "get_weather", `调用了 ${t.name}`);
  const a = JSON.parse(t.arguments);
  need(/北京|beijing/i.test(a.city), `参数：${t.arguments}`);
  need(r.finish === "tool_use", `finish=${r.finish}`);
  return `${t.name}(${t.arguments}) · ${r.total_ms} ms`;
});

await scenario("depth", "工具往返：把工具结果交回去，模型据此作答", async () => {
  const first = await one(chat(SONNET, [user("北京今天天气怎么样？请调用工具查询。")], { tools: [WEATHER] }), { model: SONNET });
  need(first.ok && first.tool_calls.length, `第一轮没拿到工具调用：${first.ok ? "无" : errText(first)}`);
  const t = first.tool_calls[0];
  const second = await one(
    chat(
      SONNET,
      [
        user("北京今天天气怎么样？请调用工具查询。"),
        assistant("", [{ id: t.id, type: "function", function: { name: t.name, arguments: t.arguments } }]),
        { role: "tool", tool_call_id: t.id, name: t.name, content: "晴，23 度，西北风 2 级" },
      ],
      { tools: [WEATHER] },
    ),
    { model: SONNET },
  );
  need(second.ok, errText(second));
  need(second.text.includes("23"), `回复没用上工具结果：${JSON.stringify(second.text.slice(0, 120))}`);
  return `${second.total_ms} ms · ${JSON.stringify(second.text.slice(0, 40))}`;
});

await scenario("depth", "Anthropic 写法的请求体（system / content 块 / input_schema）也能用", async () => {
  const r = await one(
    {
      model: SONNET,
      system: "你是天气助手，需要天气信息时必须调用工具。",
      max_tokens: 512,
      stream: true,
      messages: [{ role: "user", content: [{ type: "text", text: "上海今天天气如何？" }] }],
      tools: [{ name: "get_weather", description: "查询城市的天气", input_schema: { type: "object", properties: { city: { type: "string" } }, required: ["city"] } }],
    },
    { model: SONNET },
  );
  need(r.ok, errText(r));
  need(r.tool_calls.length >= 1 && r.tool_calls[0].name === "get_weather", `没有工具调用；回复：${JSON.stringify(r.text.slice(0, 80))}`);
  return r.tool_calls[0].arguments;
});

await scenario("depth", "思考模型：思考和正文分开到达", async () => {
  need(THINKER, "出借方没有开放任何思考模型");
  const r = await one(chat(THINKER, [user("17 乘以 23 等于多少？先想一想再回答，最后只给出数字。")]), { model: THINKER, timeout: 180 });
  need(r.ok, errText(r));
  need(r.thinking.length > 0, "没有思考内容");
  need(r.text.includes("391"), `答案不对：${JSON.stringify(r.text.slice(0, 80))}`);
  return `${THINKER} · 思考 ${r.thinking.length} 字 · 总 ${r.total_ms} ms`;
});

await scenario("depth", "system + 多轮：记得前面说过的数", async () => {
  const r = await one(
    chat(HAIKU, [
      { role: "system", content: "你是记忆助手。用户让你记住的东西，之后被问到就原样说出来。" },
      user("请记住这个编号：7319。"),
      assistant("好的，我记住了。"),
      user("我刚才让你记的编号是多少？只回答数字。"),
    ]),
    { model: HAIKU },
  );
  need(r.ok, errText(r));
  need(r.text.includes("7319"), `回复：${JSON.stringify(r.text)}`);
  return r.text.trim();
});

const RED = solidPng(96, 96, [220, 30, 30]);
await scenario("depth", "看图：出借方的 Kiro 收到图片并答出颜色", async () => {
  const r = await one(
    chat(SONNET, [user([{ type: "text", text: "这张图是什么颜色？只回答一个字。" }, { type: "image_url", image_url: { url: `data:image/png;base64,${RED}` } }])]),
    { model: SONNET },
  );
  need(r.ok, errText(r));
  need(/红/.test(r.text), `回复：${JSON.stringify(r.text)}`);
  return r.text.trim();
});

await scenario("depth", "工具结果里带图（截图类工具）", async () => {
  const id = "call_shot_1";
  const r = await one(
    chat(
      SONNET,
      [
        user("先截个屏，然后告诉我截图是什么颜色。"),
        assistant("", [{ id, type: "function", function: { name: "screenshot", arguments: "{}" } }]),
        { role: "tool", tool_call_id: id, name: "screenshot", content: [{ type: "text", text: "已截图" }, { type: "image_url", image_url: { url: `data:image/png;base64,${RED}` } }] },
      ],
      { tools: [{ type: "function", function: { name: "screenshot", description: "截取屏幕", parameters: { type: "object", properties: {} } } }] },
    ),
    { model: SONNET },
  );
  need(r.ok, errText(r));
  need(/红/.test(r.text), `回复：${JSON.stringify(r.text.slice(0, 100))}`);
  return r.text.trim().slice(0, 40);
});

await scenario("depth", "6 万字的大请求体（分片加密跨过 48 KB 一片）", async () => {
  const filler = "这是一段无关紧要的背景材料，只是为了把请求体撑大。";
  const half = Math.ceil(30_000 / filler.length);
  const doc = filler.repeat(half) + "【暗号：琥珀-4417】" + filler.repeat(half);
  const r = await one(chat(HAIKU, [user(`下面是一份很长的材料，里面藏着一个暗号（格式「琥珀-数字」）。找出来，只回答暗号本身。\n\n${doc}`)]), { model: HAIKU, timeout: 180 });
  need(r.ok, errText(r));
  need(r.text.includes("4417"), `回复：${JSON.stringify(r.text.slice(0, 80))}`);
  return `请求体约 ${(Buffer.byteLength(doc) / 1024).toFixed(0)} KB · ${r.total_ms} ms`;
});

await scenario("depth", "长输出：600 行一次回完，不缺不乱", async () => {
  const r = await one(chat(HAIKU, [user("从 1 数到 600，每个数字单独一行，只输出数字，不要任何别的字")], { max_tokens: 4096 }), { model: HAIKU, timeout: 240 });
  need(r.ok, errText(r));
  const nums = r.text.split(/\s+/).filter(Boolean).map(Number);
  need(nums.length === 600 && nums.every((n, i) => n === i + 1), `收到 ${nums.length} 个，最后是 ${nums.at(-1)}，finish=${r.finish}`);
  return `${r.total_ms} ms · ${r.tokens} tokens`;
});

// ---------- limits ----------

// 上限取自出借方应用里 kiro 通道的设置（本机的库，只读），不在脚本里写死。
const LIMIT = want("limits") ? lenderConcurrencyLimit("kiro") : null;

await scenario("limits", "并发上限：同时发 上限+3 个长请求，超出的被立即拒绝，放行的不超过上限", async () => {
  need(LIMIT, "读不到出借方给 kiro 通道设的并发上限");
  const n = LIMIT + 3;
  const model = HAIKU;
  const rows = await call(chat(model, [user("从 1 数到 600，每个数字单独一行，只输出数字")], { max_tokens: 4096 }), { model, times: n, concurrency: n, timeout: 240 });
  const limited = rows.filter((r) => r.error?.code === "CONCURRENCY_LIMIT");
  const admitted = rows.filter((r) => r.error?.code !== "CONCURRENCY_LIMIT");
  const ok = admitted.filter((r) => r.ok).length;
  // 放行的请求里偶尔会有上游自己的失败（号池共享、别人的任务也在用），不算限流器的问题，只报出来。
  const upstream = admitted.filter((r) => !r.ok).map(errText);
  need(limited.length >= 1, `${n} 个同时发，没有一个被拒（上限 ${LIMIT}）：成功 ${ok}`);
  need(admitted.length <= LIMIT, `放行了 ${admitted.length} 个，超过上限 ${LIMIT}`);
  need(ok >= 1, `放行的全失败了：${upstream.join(" | ")}`);
  need(limited.every((r) => r.total_ms < 15_000), "被拒的请求没有立即回，等了很久");
  return `上限 ${LIMIT}，发 ${n}：放行 ${admitted.length}（成功 ${ok}）· 被拒 ${limited.length}（“${limited[0].error.message.slice(0, 30)}”，${limited[0].total_ms} ms）${upstream.length ? " · 放行里的上游失败：" + upstream.join(" | ").slice(0, 160) : ""}`;
});

await scenario("limits", "名额会归还：刚才那一波结束后，上限那么多个并发又都能过", async () => {
  need(LIMIT, "读不到出借方给 kiro 通道设的并发上限");
  const n = Math.min(LIMIT, 8);
  const rows = await call(chat(HAIKU, [user(PING)]), { model: HAIKU, times: n, concurrency: n, timeout: 120 });
  need(rows.every((r) => r.ok), rows.filter((r) => !r.ok).map(errText).join(" | "));
  return `${n} 个并发都成功：${rows.map((r) => r.total_ms).join(" / ")} ms`;
});

await scenario("limits", "没开放的通道（claude、chatgpt）→ CHANNEL_DENIED", async () => {
  const out = [];
  for (const [channel, model] of [["claude", "claude-sonnet-4-5"], ["chatgpt", "gpt-5"]]) {
    const r = await one(chat(model, [user(PING)]), { model, channel, timeout: 60 });
    need(!r.ok && r.error?.code === "CHANNEL_DENIED", `${channel}: ${r.ok ? "居然成功了" : errText(r)}`);
    out.push(`${channel}→${r.error.code}`);
  }
  return out.join(" · ");
});

await scenario("limits", "通道开着、模型没开放 → FORBIDDEN，且不会去调上游", async () => {
  const model = "kiro-claude-not-shared-probe";
  const r = await one(chat(model, [user(PING)]), { model, channel: "kiro", timeout: 60 });
  need(!r.ok && r.error?.code === "FORBIDDEN", r.ok ? "居然成功了" : errText(r));
  need(r.total_ms < 10_000, `拒绝花了 ${r.total_ms} ms`);
  return `${r.error.code}（${r.total_ms} ms）：${r.error.message}`;
});

await scenario("limits", "模型名带通道前缀（kiro/…）也按开放清单判断", async () => {
  const r = await one(chat(`kiro/${HAIKU}`, [user(PING)]), { model: `kiro/${HAIKU}`, channel: "kiro" });
  need(r.ok, errText(r));
  return `${r.total_ms} ms`;
});

// ---------- security ----------

// 两个临时身份：stranger = 新身份 + 照抄出借方的地址和公钥（没被出借方授权）；
// ghost = 指向一个不存在的出借方（随机公钥算出来的节点 id）。
const SETUP = `
set -e
cd ~/${DIR}
rm -f stranger.json ghost.json stranger.tmp ghost.tmp
./mesh_node --state stranger.json peers >/dev/null
./mesh_node --state ghost.json peers >/dev/null
PK=$(python3 -c 'import os;print(os.urandom(32).hex())')
GHOST=$(./mesh_node --state ghost.json fingerprint "$PK" | awk '/节点 id/{print $3}')
python3 - "$PK" "$GHOST" <<'PY'
import json, os, sys
pk, ghost = sys.argv[1], sys.argv[2]
real = json.load(open('node.json'))
s = json.load(open('stranger.json')); s['peers'] = real['peers']
json.dump(s, open('stranger.json', 'w')); os.chmod('stranger.json', 0o600)
g = json.load(open('ghost.json'))
p = dict(real['peers'][0]); p['node_id'] = ghost; p['pubkey'] = pk; p['device_name'] = 'ghost'
g['peers'] = [p]
json.dump(g, open('ghost.json', 'w')); os.chmod('ghost.json', 0o600)
PY
echo setup-ok
`;
if (want("security")) {
  const s = await remote("bash -s", { input: SETUP, timeoutMs: 60_000 });
  if (!s.stdout.includes("setup-ok")) console.log(`  （临时身份没建成，security 场景会失败：${(s.stderr || s.stdout).trim().slice(0, 200)}）`);
}

await scenario("security", "没被出借方授权的设备 → UNAUTHORIZED（有地址、有公钥也不行）", async () => {
  const r = await one(chat(HAIKU, [user(PING)]), { model: HAIKU, state: "stranger.json", timeout: 60 });
  need(!r.ok && r.error?.code === "UNAUTHORIZED", r.ok ? "陌生设备居然调通了" : errText(r));
  need(/授权|配对/.test(r.error.message), `提示不清楚：${r.error.message}`);
  need(!r.text, "被拒的请求不该有任何输出");
  return `${r.error.code}（${r.total_ms} ms）：${r.error.message}`;
});

await scenario("security", "指向不存在的出借方 → 明确报错，不挂起", async () => {
  const r = await one(chat(HAIKU, [user(PING)]), { model: HAIKU, state: "ghost.json", timeout: 60 });
  need(!r.ok, "居然成功了");
  need(r.error?.code !== "CLIENT_TIMEOUT", `挂到了客户端超时：${errText(r)}`);
  need(r.total_ms < 30_000, `报错花了 ${r.total_ms} ms`);
  return `${errText(r).slice(0, 120)}（${r.total_ms} ms）`;
});

await scenario("security", "超过 32 MB 的请求体，使用方在本地就拒绝，不发出去", async () => {
  const gen = `python3 -c "import json;print(json.dumps({'model':'m','messages':[{'role':'user','content':'x'*(33*1024*1024)}]}))"`;
  const callCmd = `./mesh_node --state node.json call --model ${shq(HAIKU)} --timeout 60`;
  const r = await remote(`cd ~/${DIR} && ${gen} | ${callCmd}`, { timeoutMs: 120_000 });
  const row = parseLines(r.stdout)[0];
  need(row && !row.ok, `结果：${r.stdout.slice(0, 200)}`);
  need(/大|上限|TooLarge|too/i.test(row.error.message), `报错看不出原因：${row.error.message}`);
  return `${row.error.code}：${row.error.message} （${row.total_ms} ms）`;
});

await scenario("security", "配对码：乱写的、没发过的、已用过的，都配不上", async () => {
  const bad = ["hello", "NX-AAAA-BBBB-CCCC-DDDD"];
  if (process.env.NEXUS_E2E_MESH_USED_CODE) bad.push(process.env.NEXUS_E2E_MESH_USED_CODE);
  const seen = [];
  for (const code of bad) {
    const r = await remote(
      `cd ~/${DIR} && rm -f probe.json && ./mesh_node --state probe.json pair ${shq(code)}; echo "exit=$?"; ./mesh_node --state probe.json peers | grep -c ' - ' || true; rm -f probe.json`,
      { timeoutMs: 60_000 },
    );
    const out = r.stdout + r.stderr;
    need(!/已配对/.test(out) && /exit=1/.test(out), `码 ${code.slice(0, 7)}… 的结果：${out.slice(0, 160)}`);
    need(/配对失败/.test(out) && !/panick|thread/.test(out), `报错不清楚：${out.slice(0, 160)}`);
    seen.push(out.split("\n").find((l) => l.includes("配对失败"))?.slice(0, 60));
  }
  return `${bad.length} 种都被拒：${[...new Set(seen)].join(" | ")}`;
});

// ---------- errors ----------

await scenario("errors", "图片数据损坏 → 上游的 4xx 带着原因传回来，不挂起", async () => {
  const r = await one(chat(SONNET, [user([{ type: "text", text: "这是什么？" }, { type: "image_url", image_url: { url: "data:image/png;base64,AAAA" } }])]), { model: SONNET, timeout: 90 });
  need(!r.ok, `上游居然接受了损坏的图：${JSON.stringify(r.text.slice(0, 60))}`);
  need(r.error?.code !== "CLIENT_TIMEOUT", errText(r));
  need(/Could not process image|IMAGE_FORMAT/.test(r.error.message), `上游的原因没传回来：${r.error.message}`);
  return errText(r).slice(0, 200);
});



// ---------- ledger ----------

if (want("ledger")) {
  // 出借的请求在出借方本机的请求账本里有没有记录。用别人几乎不用的模型来数，避免被离线任务干扰。
  const model = "kiro-gpt-5.6-luna";
  if (info.models.includes(model)) {
    const before = ledgerMaxId();
    await scenario("ledger", "出借的请求记进出借方的账本（dialect=mesh）；被授权拦下的不记", async () => {
      const r = await one(chat(model, [user(PING)]), { model, timeout: 150 });
      need(r.ok, `这次调用没成功，无法判断：${errText(r)}`);
      // 再来一次必然失败的：用一个出借方没开放的模型，在授权那一步就被拒，不会走到上游，也就不该有账本行。
      await one(chat("kiro-claude-not-shared-probe", [user(PING)]), { model: "kiro-claude-not-shared-probe", channel: "kiro", timeout: 60 });
      await sleep(1500);
      const rows = ledgerSince(before, [`kiro/${model}`]);
      need(rows.length === 1, `出借了 1 次，账本里有 ${rows.length} 行`);
      const row = rows[0];
      need(row.dialect === "mesh", `dialect=${row.dialect}（要能和自己的请求区分开）`);
      need(row.ok === 1 && row.status === 200 && row.channel === "kiro", JSON.stringify(row));
      need(row.input_tokens > 0 && row.output_tokens >= 0, `没有用量：${JSON.stringify(row)}`);
      need(ledgerSince(before, ["kiro/kiro-claude-not-shared-probe"]).length === 0, "被拒绝的请求没到上游，不该进账本");
      return `1 行：${row.model} · ${row.account.slice(0, 6)}*** · ${row.input_tokens}+${row.output_tokens} tokens · ${row.duration_ms} ms`;
    });
  }
}

// ---------- soak ----------

await scenario("soak", `稳定性：${soakN} 个请求、并发 2，持续跑`, async () => {
  const r = await remote(node("node.json", "soak", ["--n", String(soakN), "--concurrency", "2", "--model", HAIKU]), { timeoutMs: 30 * 60_000 });
  const head = r.stdout.split("\n").find((l) => /成功/.test(l)) ?? "";
  const m = head.match(/成功 (\d+)，失败 (\d+)，墙钟 ([\d.]+)s · 总耗时 中位 (\d+) ms \/ p90 (\d+) ms \/ 最大 (\d+) ms/);
  need(m, `没有拿到汇总：${(r.stdout + r.stderr).slice(0, 300)}`);
  const [, okN, failN, wall, p50, p90, max] = m.map(Number);
  const errs = r.stdout.split("\n").filter((l) => l.includes("✗")).map((l) => l.trim());
  need(failN / (okN + failN) <= 0.02, `失败 ${failN}/${okN + failN}：${errs.join(" | ").slice(0, 300)}`);
  return `成功 ${okN} · 失败 ${failN} · 墙钟 ${wall}s · 中位 ${p50} ms / p90 ${p90} ms / 最大 ${max} ms${errs.length ? " · " + errs.join(" | ").slice(0, 160) : ""}`;
});

// ---------- 清理 ----------

if (flag("--cleanup")) {
  await remote(`cd ~/${DIR} && rm -f stranger.json ghost.json probe.json *.tmp`);
}

process.exit(report.summary() ? 0 : 1);
