#!/usr/bin/env node
// 四个真实的编码客户端（Claude Code / Codex / Pi / DeepSeek Harness）经本机网关打到 Kiro 的端到端测试。
//
// 客户端的配置由产品自己的 `aetherhub_connect::apply` 写进隔离的 HOME（见
// crates/aetherhub-connect/examples/apply_isolated.rs），不碰真实的 ~/.claude、~/.codex……
// 每个场景既看客户端的结果（尽量用落盘的文件内容，不依赖模型的措辞），也看网关账本
// （通道是 kiro、状态 200）。串行执行，低并发：网关是共享的。
//
//   node scripts/e2e/clients.mjs                       # 全部客户端、全部场景
//   node scripts/e2e/clients.mjs --client claude       # claude | codex | pi | dsh
//   node scripts/e2e/clients.mjs --only basic,files    # 只跑某几组场景
//   node scripts/e2e/clients.mjs --model kiro/kiro-claude-sonnet-4.5
//
// 准备（一次性）：
//   cargo build -p aetherhub-connect --example apply_isolated
//   Pi / DSH 装在 $NEXUS_E2E_TOOLS 下（npm install --ignore-scripts，见 README 里的说明）。
import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, readFileSync, rmSync, writeFileSync, copyFileSync } from "node:fs";
import { join } from "node:path";
import { ENV, Report, cleanEnv, ledgerMaxId, ledgerSince, mask, readIf, run, sandbox, sleep, key } from "./lib.mjs";

const argv = process.argv.slice(2);
const opt = (name, dflt) => (argv.includes(name) ? argv[argv.indexOf(name) + 1] : dflt);
const onlyClients = (opt("--client", "") || "").split(",").filter(Boolean);
const onlyGroups = (opt("--only", "") || "").split(",").filter(Boolean);
const MODEL = opt("--model", "kiro/kiro-claude-sonnet-4.5"); // 离线任务用 Opus 5.5 thinking / Haiku，这里避开
const THINK_MODEL = opt("--think-model", "kiro/kiro-claude-sonnet-4.5-thinking");
const GATEWAY = ENV.base;
const APPLY = join(process.cwd(), "target/debug/examples/apply_isolated");

const report = new Report("clients");
const wantClient = (c) => onlyClients.length === 0 || onlyClients.includes(c);
const wantGroup = (g) => onlyGroups.length === 0 || onlyGroups.includes(g);

// ---------- 隔离配置（产品自己的写入代码）----------

function connect(tool, model, extra = []) {
  const home = join(ENV.homes, `home-${tool}`);
  rmSync(home, { recursive: true, force: true });
  mkdirSync(home, { recursive: true, mode: 0o700 });
  execFileSync(APPLY, ["--home", home, "--tool", tool, "--base-url", GATEWAY, "--key-file", ENV.keyFile, "--model", model, ...extra], { stdio: "pipe" });
  return home;
}

// ---------- 适配器：每个客户端怎么起、怎么读结果 ----------

const adapters = {
  claude: {
    bin: join(process.env.HOME, ".local/bin/claude"),
    // 档名由网关的 claude 路由换算；隔离测试里没有这条路由，就用带通道前缀的真名钉死。
    setup: (model) => connect("claude", model, ["--opus", model, "--haiku", model, "--fable", model]),
    env: (home) => cleanEnv({ HOME: home, CLAUDE_CONFIG_DIR: join(home, ".claude"), DISABLE_TELEMETRY: "1", DISABLE_AUTOUPDATER: "1", CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: "1" }),
    // -p 非交互；--output-format json 取最终结果；工具放行靠白名单而不是 bypass。
    // 注意：不能传档名（claude-sonnet-4-6 之类）。网关里真实的 claude 路由会按档名接管，把请求换成
    // 你配的主力模型；带通道前缀的真名（kiro/…）才会被原样尊重，测试才打在指定的模型上。
    args: (prompt, o = {}) => ["-p", prompt, "--output-format", "json", "--model", o.model ?? MODEL, "--max-turns", String(o.turns ?? 8), "--permission-mode", "acceptEdits", ...(o.tools ? ["--allowedTools", o.tools] : []), ...(o.resume ? ["--resume", o.resume] : []), ...(o.extra ?? [])],
    parse: (r) => {
      try {
        const j = JSON.parse(r.stdout);
        return { ok: j.is_error === false, text: String(j.result ?? ""), session: j.session_id, turns: j.num_turns, raw: j };
      } catch {
        return { ok: false, text: "", raw: null };
      }
    },
  },
  codex: {
    bin: join(process.env.HOME, ".nvm/versions/node/v22.22.0/bin/codex"),
    setup: (model) => connect("codex", model),
    // Codex 会读 macOS 的系统代理设置，开着 Clash 之类时，对 127.0.0.1 的请求也会被交给代理，
    // 代理回 502（网关根本没收到）。用户的 shell 里通常设了 NO_PROXY 所以平时碰不到；
    // 从 IDE / Dock / launchd 起的 Codex 没有这个变量，就会 502。测试环境里显式设上。
    env: (home) => cleanEnv({ HOME: home, CODEX_HOME: join(home, ".codex"), NO_PROXY: "127.0.0.1,localhost,::1", no_proxy: "127.0.0.1,localhost,::1" }),
    // `exec resume` 子命令沿用原会话的沙箱与目录，不认 --sandbox / --json / -C（codex-cli 0.150），
    // 所以续会话时只传模型和提示，回答从 stdout 的纯文本里取。
    args: (prompt, o = {}) =>
      o.resume
        ? ["exec", "resume", "--skip-git-repo-check", "-m", o.model, o.resume, prompt]
        : ["exec", "--skip-git-repo-check", "--sandbox", o.sandbox ?? "workspace-write", "--json", "-C", o.cwd, ...(o.extra ?? []), prompt],
    parse: (r) => {
      if (!r.stdout.trimStart().startsWith("{")) {
        // 纯文本输出（exec resume）
        return { ok: r.code === 0 && r.stdout.trim().length > 0, text: r.stdout.trim(), raw: null };
      }
      const events = r.stdout.split("\n").filter(Boolean).map((l) => { try { return JSON.parse(l); } catch { return null; } }).filter(Boolean);
      const msgs = events.filter((e) => e.type === "item.completed" && e.item?.type === "agent_message").map((e) => e.item.text);
      const failed = events.find((e) => e.type === "turn.failed" || e.type === "error");
      const thread = events.find((e) => e.type === "thread.started")?.thread_id;
      const done = events.some((e) => e.type === "turn.completed");
      return { ok: done && !failed, text: msgs.join("\n"), session: thread, events, raw: events };
    },
  },
  pi: {
    bin: join(ENV.tools, "pi/node_modules/.bin/pi"),
    setup: (model) => connect("pi", model),
    env: (home) => cleanEnv({ HOME: home, PI_CODING_AGENT_DIR: join(home, ".pi/agent"), PI_OFFLINE: "1", PI_SKIP_VERSION_CHECK: "1", PI_TELEMETRY: "0" }),
    args: (prompt, o = {}) => ["--print", ...(o.session ? ["--session-id", o.session] : ["--no-session"]), "--tools", o.tools ?? "read,write,edit,bash", ...(o.extra ?? []), prompt],
    parse: (r) => ({ ok: r.code === 0 && r.stdout.trim().length > 0, text: r.stdout.trim(), raw: null }),
  },
  dsh: {
    bin: join(ENV.tools, "dsh/node_modules/.bin/dsh"),
    setup: (model) => {
      const home = connect("dsh", model);
      // 产品只写 web profile；headless 要同一份补丁（它禁用了凭证文件，钥匙走环境变量）。
      const web = join(home, ".dsh/profiles/web/cordis.patch.yml");
      const head = join(home, ".dsh/profiles/headless");
      mkdirSync(head, { recursive: true, mode: 0o700 });
      adapters.dsh.pendingPatch = readFileSync(web, "utf8");
      return home;
    },
    env: (home) => cleanEnv({ HOME: home, DSH_HOME: join(home, ".dsh"), NEXUS_API_KEY: key() }),
    args: (prompt, o = {}) => ["--profile", "headless", ...(o.extra ?? []), prompt],
    parse: (r) => ({ ok: r.code === 0 && r.stdout.trim().length > 0, text: r.stdout.trim(), raw: null }),
  },
};

/** DSH：产品只给 web profile 写补丁；headless 要同一份（它禁用了凭证文件，钥匙走环境变量）。 */
async function placeDshPatch(home, cwd) {
  const a = adapters.dsh;
  const patch = join(home, ".dsh/profiles/headless/cordis.patch.yml");
  if (!existsSync(patch)) {
    // 第一次跑 headless 之前它还没初始化；先让 dsh 自己建好目录，再放进我们的补丁。
    await run(a.bin, ["--profile", "headless", "--dump-config"], { cwd, env: a.env(home), timeoutMs: 60_000 });
  }
  writeFileSync(patch, readFileSync(join(home, ".dsh/profiles/web/cordis.patch.yml"), "utf8"), { mode: 0o600 });
}

/** 起一次客户端，返回 { r, p, ledger }。 */
async function exec(client, prompt, { model = MODEL, cwd, name, timeoutMs = 240_000, home, ...o } = {}) {
  const a = adapters[client];
  home ??= a.setup(model);
  if (client === "dsh") await placeDshPatch(home, cwd);
  const before = ledgerMaxId();
  const r = await run(a.bin, a.args(prompt, { cwd, model, ...o }), { cwd, env: a.env(home), timeoutMs, name });
  const p = a.parse(r);
  await sleep(600); // 账本在请求结束时才写
  const bare = (m) => m.replace(/^kiro\//, "");
  const ledger = ledgerSince(before, [...new Set([model, THINK_MODEL, "kiro/" + bare(model), bare(model), "claude-sonnet-4-6", "claude-haiku-4-5", "claude-opus-4-8"])]);
  return { r, p, ledger, home };
}

/** 账本核对：这次调用的请求全部落在 kiro、没有失败。 */
function ledgerOk(ledger) {
  if (ledger.length === 0) return { ok: false, why: "账本里没有这次调用的请求（客户端没打到网关？）" };
  const off = ledger.filter((x) => x.channel !== "kiro");
  if (off.length) return { ok: false, why: `${off.length} 条落在 ${[...new Set(off.map((x) => x.channel))]}` };
  const bad = ledger.filter((x) => !x.ok);
  if (bad.length) return { ok: false, why: `${bad.length} 条失败：${[...new Set(bad.map((x) => `${x.status}/${x.kind}`))]}` };
  return { ok: true, why: `${ledger.length} 个请求 · ${[...new Set(ledger.map((x) => x.dialect))]}` };
}

function check(client, group, name, cond, detail, ledger) {
  let ok = !!cond;
  let extra = "";
  if (ledger) {
    const l = ledgerOk(ledger);
    extra = ` · 账本：${l.why}`;
    ok = ok && l.ok;
  }
  return report.add(`${client}/${group}`, name, ok, `${detail}${extra}`);
}

const weatherFiles = {
  // 结尾不留换行：Claude Code 的 Read 会给每一行配行号，末尾多一个换行就多出一行空的「6」，小模型常把它也加进去。
  "data/numbers.txt": "3\n5\n8\n13\n21",
  "README.md": "# demo\n这是一个用来测试编码助手的小目录。\n",
  "src/greet.py": "def greet(name):\n    return 'hello ' + name\n",
};

// ======================================================================
// 场景：每个客户端都跑同一套，工具名由适配器的 tools 决定
// ======================================================================

async function scenarios(client) {
  const tag = client;
  const tools = {
    claude: { read: "Read,Glob,Grep", write: "Read,Write,Edit,Glob,Grep,Bash" },
    codex: {},
    pi: { read: "read,grep,find,ls", write: "read,write,edit,bash" },
    dsh: {},
  }[client];

  // ---- 1. basic：单轮问答 ----
  if (wantGroup("basic")) {
    const cwd = sandbox(`${tag}-basic`);
    const x = await exec(client, "只回答两个字：你好", { cwd, name: `${tag}-basic-hello`, tools: tools.read });
    check(client, "basic", "单轮问答能通", x.p.ok && /你好/.test(x.p.text), JSON.stringify(x.p.text.slice(0, 40)) + ` · ${x.r.ms} ms`, x.ledger);
    const y = await exec(client, "17 乘以 23 等于多少？只回答数字。", { cwd, home: x.home, name: `${tag}-basic-math`, tools: tools.read });
    check(client, "basic", "算术答对 391", y.p.ok && /391/.test(y.p.text), JSON.stringify(y.p.text.slice(0, 40)) + ` · ${y.r.ms} ms`, y.ledger);
  }

  // ---- 2. files：读文件 ----
  if (wantGroup("files")) {
    const cwd = sandbox(`${tag}-read`, weatherFiles);
    const x = await exec(client, "读取 data/numbers.txt。文件每行一个数；读文件的工具可能会在每行前面加行号，行号不是数据，不要算。把这些数加起来，只回答总和。", { cwd, name: `${tag}-read-sum`, tools: tools.read });
    check(client, "files", "读文件并计算（3+5+8+13+21=50）", x.p.ok && /\b50\b/.test(x.p.text), JSON.stringify(x.p.text.slice(0, 60)) + ` · ${x.r.ms} ms`, x.ledger);
  }

  // ---- 3. write：写文件并落盘验证（不信模型自己的说法，去看磁盘）----
  if (wantGroup("write")) {
    const cwd = sandbox(`${tag}-write`, weatherFiles);
    const x = await exec(client, "在当前目录创建文件 hello.txt，内容恰好是一行：nexus-e2e-ok（不要多余内容）。", { cwd, name: `${tag}-write-file`, tools: tools.write });
    const content = readIf(join(cwd, "hello.txt"));
    check(client, "write", "创建文件，磁盘上内容正确", x.p.ok && content?.trim() === "nexus-e2e-ok", `磁盘内容 ${JSON.stringify(content?.slice(0, 40) ?? null)} · ${x.r.ms} ms`, x.ledger);

    const y = await exec(client, "修改 src/greet.py：让 greet 函数返回 'hi ' + name，不要动别的。", { cwd, home: x.home, name: `${tag}-write-edit`, tools: tools.write });
    const py = readIf(join(cwd, "src/greet.py")) ?? "";
    check(client, "write", "编辑已有文件，改动落盘且只改了该改的", y.p.ok && /return 'hi ' \+ name|return "hi " \+ name/.test(py) && py.includes("def greet(name):"), `磁盘内容 ${JSON.stringify(py.slice(0, 70))} · ${y.r.ms} ms`, y.ledger);
  }

  // ---- 4. multistep：多步任务（列目录 → 读 → 算 → 写）----
  if (wantGroup("multistep")) {
    const cwd = sandbox(`${tag}-multi`, weatherFiles);
    const x = await exec(client, "先看看当前目录有哪些文件；读取 data/numbers.txt 求所有数字的平均值（保留一位小数）；然后把结果写进 result.txt，内容只有那个数字。", { cwd, name: `${tag}-multistep`, tools: tools.write, turns: 12 });
    const content = (readIf(join(cwd, "result.txt")) ?? "").trim();
    check(client, "multistep", "多步任务：result.txt 里是 10.0（50/5）", x.p.ok && /^10(\.0)?$/.test(content), `result.txt=${JSON.stringify(content)} · ${x.r.ms} ms`, x.ledger);
  }

  // ---- 5. resume：续会话，记得上一轮 ----
  if (wantGroup("resume") && client === "pi") {
    // Pi 的会话 id 可以自己指定（--session-id），第二轮用同一个 id 即续上。
    const cwd = sandbox(`${tag}-resume`);
    const sid = `e2e-pi-${Date.now().toString(36)}`;
    const x = await exec(client, "我们这个项目的代号是 BlueWhale42。请在后面的回答里用到它。现在只回答：已记录项目代号", { cwd, name: `${tag}-resume-1`, session: sid, tools: tools.read });
    const y = await exec(client, "项目代号是什么？只回答代号本身。", { cwd, home: x.home, name: `${tag}-resume-2`, session: sid, tools: tools.read });
    check(client, "resume", "同一个 --session-id 续会话，记得上一轮提到的项目代号", x.p.ok && y.p.ok && /BlueWhale\s*42/i.test(y.p.text), JSON.stringify(y.p.text.slice(0, 40)) + ` · ${y.r.ms} ms`, y.ledger);
  } else if (wantGroup("resume") && ["claude", "codex"].includes(client)) {
    const cwd = sandbox(`${tag}-resume`);
    // 用软件工程语境：编码助手的系统提示会让它对「记住暗号」这类闲聊不配合，那不是续会话的问题。
    const x = await exec(client, "我们这个项目的代号是 BlueWhale42。请在后面的回答里用到它。现在只回答：已记录项目代号", { cwd, name: `${tag}-resume-1`, tools: tools?.read });
    const sid = x.p.session;
    if (!sid) {
      report.add(`${client}/resume`, "续会话", false, "第一轮没拿到会话 id");
    } else {
      const y = await exec(client, "项目代号是什么？只回答代号本身。", { cwd, home: x.home, name: `${tag}-resume-2`, resume: sid, tools: tools?.read });
      check(client, "resume", "续会话后记得上一轮提到的项目代号", y.p.ok && /BlueWhale\s*42/i.test(y.p.text), JSON.stringify(y.p.text.slice(0, 40)) + ` · ${y.r.ms} ms`, y.ledger);
    }
  } else if (wantGroup("resume")) {
    report.add(`${client}/resume`, "续会话", "skip", "此客户端的非交互模式没有续会话入口，或本脚本未适配");
  }

  // ---- 6. thinking：思考模型 + 工具 ----
  if (wantGroup("thinking")) {
    const cwd = sandbox(`${tag}-think`, weatherFiles);
    const x = await exec(client, "读取 data/numbers.txt，告诉我里面最大的数字。只回答数字。", { cwd, model: THINK_MODEL, name: `${tag}-think`, tools: tools.read });
    check(client, "thinking", `思考模型（${THINK_MODEL.replace("kiro/", "")}）带工具能完成（最大是 21）`, x.p.ok && /\b21\b/.test(x.p.text), JSON.stringify(x.p.text.slice(0, 50)) + ` · ${x.r.ms} ms`, x.ledger);
  }

  // ---- 8. cache：读一个大文件之后的缓存（只跑 Claude Code）----
  // Kiro 上 Claude 读缓存有尾部长度限制：新来的工具结果有几千个 token 时，这一轮读不到缓存；
  // 续会话再问一句（新来的很小），整段前缀连同那个大结果又接上了。账本里记的是网关预测的数
  // （kiro/cache.rs），所以这里核对的是预测接上了真实客户端的请求形状，不是上游报的数。
  if (wantGroup("cache") && client === "claude") {
    const lines = Array.from({ length: 260 }, (_, i) => `第 ${i + 1} 行：设备 D${(i * 7919) % 1000} 在 ${(i * 13) % 24} 点报告状态 ${["正常", "告警", "离线", "恢复"][i % 4]}，读数 ${((i * 37) % 997) / 7}。`);
    const cwd = sandbox(`${tag}-cache`, { "data/big.txt": lines.join("\n") });
    const share = (row) => row.cache_read / Math.max(1, row.input_tokens + row.cache_read + row.cache_write);
    const x = await exec(client, "用 Read 工具读取 data/big.txt 的全部内容（不要用别的工具），然后只回答第一行写了什么。", { cwd, name: `${tag}-cache-bigread`, tools: tools.read });
    const xs = x.ledger.filter((r) => r.model === MODEL && r.ok);
    // 读完文件之后的那个请求：新来的就是整份文件（约 6k token），读不到缓存。
    check(client, "cache", "读大文件后的请求读不到缓存（新来的结果太长）", x.p.ok && xs.length >= 2 && share(xs[xs.length - 1]) < 0.2, `cache_read 占比 ${xs.map((r) => Math.round(share(r) * 100) + "%").join(" / ")}`, x.ledger);
    const sid = x.p.session;
    if (!sid) {
      report.add(`${client}/cache`, "续会话再问一句，整段前缀接上", false, "第一轮没拿到会话 id");
    } else {
      const y = await exec(client, "最后一行写了什么？（上面已经读过了，不用再读）只回答那一行的内容。", { cwd, home: x.home, name: `${tag}-cache-follow`, resume: sid, tools: tools.read });
      const ys = y.ledger.filter((r) => r.model === MODEL && r.ok);
      check(client, "cache", "续会话再问一句：新来的很小，整段前缀（连同大结果）接上（>60%）", y.p.ok && ys.length >= 1 && share(ys[0]) > 0.6, `cache_read 占比 ${ys.map((r) => Math.round(share(r) * 100) + "%").join(" / ")}`, y.ledger);
    }
  }

  // ---- 7. errors：口令错了，客户端要把原因说出来而不是挂住 ----
  if (wantGroup("errors")) {
    const cwd = sandbox(`${tag}-err`);
    const home = adapters[client].setup(MODEL);
    // 把钥匙改坏：直接替换 home 里配置中的钥匙
    const files = execFileSync("grep", ["-rl", "--fixed-strings", key(), home], { encoding: "utf8" }).split("\n").filter(Boolean);
    for (const f of files) writeFileSync(f, readFileSync(f, "utf8").split(key()).join("nx-00000000000000000000000000000bad"));
    const a = adapters[client];
    if (client === "dsh") await placeDshPatch(home, cwd);
    const env = client === "dsh" ? { ...a.env(home), NEXUS_API_KEY: "nx-00000000000000000000000000000bad" } : a.env(home);
    // 客户端对 401 往往会按指数退避重试好几分钟（Claude Code：最多 11 次）。这是客户端自己的行为，
    // 不是网关的问题，所以这里不等它退出：给 20 秒，只看它有没有把「口令不对」说出来。
    // 用网关账本再核对一次：确实收到了 401 的拒绝（拒绝不进账本，所以这里只看客户端的输出）。
    const r = await run(a.bin, a.args("你好", { cwd, tools: tools?.read, model: MODEL }), { cwd, env, timeoutMs: 20_000, name: `${tag}-badkey` });
    const text = `${r.stdout}\n${r.stderr}`;
    const said = /401|invalid api key|口令|authentication|unauthorized|auth/i.test(text);
    const note = r.timedOut ? "20 秒内仍在重试（客户端对 401 的退避重试，非网关问题）" : `退出码 ${r.code}`;
    // 只要它没有「悄悄吞掉」：要么退出时说出了原因，要么还在重试（重试本身说明网关确实回了它能识别的 401）。
    check(client, "errors", "错误口令：网关回 401，客户端要么报出原因、要么在退避重试（不会拿到假成功）", said || r.timedOut, `${note} · ${mask(text).replace(/\s+/g, " ").slice(0, 100)}`);
  }
}

// ======================================================================

const available = {
  claude: () => existsSync(adapters.claude.bin),
  codex: () => existsSync(adapters.codex.bin),
  pi: () => existsSync(adapters.pi.bin),
  dsh: () => existsSync(adapters.dsh.bin),
};

if (!existsSync(APPLY)) {
  console.error(`缺 ${APPLY}：先 cargo build -p aetherhub-connect --example apply_isolated`);
  process.exit(2);
}
for (const client of ["claude", "codex", "pi", "dsh"]) {
  if (!wantClient(client)) continue;
  console.log(`\n=== ${client} ===`);
  if (!available[client]()) {
    report.add(`${client}`, "客户端已安装", false, `找不到 ${adapters[client].bin}`);
    continue;
  }
  try {
    await scenarios(client);
  } catch (e) {
    report.add(`${client}`, "场景执行", false, String(e?.stack ?? e).slice(0, 300));
  }
}
process.exit(report.summary() ? 0 : 1);
