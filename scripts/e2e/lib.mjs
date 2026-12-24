// 端到端测试的公共部分：网关访问、账本核对、子进程运行、断言、隔离环境。
//
// 原则：
// - 网关口令只从文件读（NEXUS_E2E_KEY_FILE），不进命令行参数、不进日志；输出里一律打码。
// - 客户端跑在隔离的 HOME 里（配置由产品自己的 `aetherhub_connect::apply` 写，见
//   `crates/aetherhub-connect/examples/apply_isolated.rs`），不碰真实的 ~/.claude、~/.codex……
// - 每个场景既看客户端的输出，也看网关账本（通道是不是 kiro、状态是不是 200），
//   防止「客户端自己说成功了、其实请求落到了别的通道」。
// - 低并发：网关是共享的，别人的批量任务可能正在用同一个 Kiro 号池。

import { spawn, spawnSync } from "node:child_process";
import { mkdirSync, readFileSync, writeFileSync, existsSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";

export const ENV = {
  base: process.env.NEXUS_E2E_BASE ?? "http://127.0.0.1:8695",
  keyFile: process.env.NEXUS_E2E_KEY_FILE ?? "/tmp/nx-e2e/gw.key",
  db:
    process.env.NEXUS_E2E_DB ??
    join(homedir(), "Library/Application Support/com.roviix.nexus/nexus.db"),
  work: process.env.NEXUS_E2E_WORK ?? "/tmp/nx-e2e/work",
  out: process.env.NEXUS_E2E_OUT ?? "/tmp/nx-e2e/out",
  tools: process.env.NEXUS_E2E_TOOLS ?? "/tmp/nx-e2e/tools",
  homes: process.env.NEXUS_E2E_HOMES ?? "/tmp/nx-e2e",
};

let cachedKey;
export function key() {
  cachedKey ??= readFileSync(ENV.keyFile, "utf8").trim();
  return cachedKey;
}

/** 把任何文本里的网关口令换成占位。写日志、打终端前都过一遍。 */
export function mask(text) {
  let k = "";
  try {
    k = key();
  } catch {
    // 没有口令文件（只跑 Mesh 场景、或口令文件已清理）：只按口令的形状打码。
  }
  let s = String(text ?? "");
  if (k) s = s.split(k).join("nx-<masked>");
  return s.replace(/nx-[0-9a-f]{32}/g, "nx-<masked>");
}

export const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

// ---------- 网关 HTTP ----------

export async function http(path, { method = "GET", body, headers = {}, timeoutMs = 120_000, raw = false } = {}) {
  const ctl = new AbortController();
  const timer = setTimeout(() => ctl.abort(), timeoutMs);
  const t0 = performance.now();
  try {
    const res = await fetch(ENV.base + path, {
      method,
      headers: {
        authorization: `Bearer ${key()}`,
        "x-api-key": key(),
        "anthropic-version": "2023-06-01",
        "content-type": "application/json",
        ...headers,
      },
      body: body === undefined ? undefined : typeof body === "string" ? body : JSON.stringify(body),
      signal: ctl.signal,
    });
    const text = await res.text();
    const ms = Math.round(performance.now() - t0);
    if (raw) return { status: res.status, text, ms, headers: res.headers };
    let json;
    try {
      json = JSON.parse(text);
    } catch {
      json = undefined;
    }
    return { status: res.status, json, text, ms };
  } catch (e) {
    return { status: 0, error: String(e?.name === "AbortError" ? `超时 ${timeoutMs} ms` : e), ms: Math.round(performance.now() - t0) };
  } finally {
    clearTimeout(timer);
  }
}

/** 流式请求：返回收到的全部 SSE 事件（已解析）和首包 / 总耗时。 */
export async function sse(path, body, { timeoutMs = 120_000, headers = {} } = {}) {
  const ctl = new AbortController();
  const timer = setTimeout(() => ctl.abort(), timeoutMs);
  const t0 = performance.now();
  const events = [];
  let firstMs = null;
  try {
    const res = await fetch(ENV.base + path, {
      method: "POST",
      headers: {
        authorization: `Bearer ${key()}`,
        "x-api-key": key(),
        "anthropic-version": "2023-06-01",
        "content-type": "application/json",
        ...headers,
      },
      body: JSON.stringify(body),
      signal: ctl.signal,
    });
    if (!res.ok) {
      const text = await res.text();
      return { status: res.status, text, events, ms: Math.round(performance.now() - t0) };
    }
    const dec = new TextDecoder();
    let buf = "";
    for await (const chunk of res.body) {
      firstMs ??= Math.round(performance.now() - t0);
      buf += dec.decode(chunk, { stream: true });
      let i;
      while ((i = buf.indexOf("\n\n")) >= 0) {
        const block = buf.slice(0, i);
        buf = buf.slice(i + 2);
        let event = "message";
        const data = [];
        for (const line of block.split("\n")) {
          if (line.startsWith("event:")) event = line.slice(6).trim();
          else if (line.startsWith("data:")) data.push(line.slice(5).trimStart());
        }
        const joined = data.join("\n");
        if (!joined) continue;
        let parsed = joined;
        if (joined !== "[DONE]") {
          try {
            parsed = JSON.parse(joined);
          } catch {
            /* 保留原文 */
          }
        }
        events.push({ event, data: parsed });
      }
    }
    return { status: res.status, events, firstMs, ms: Math.round(performance.now() - t0) };
  } catch (e) {
    return { status: 0, error: String(e?.name === "AbortError" ? `超时 ${timeoutMs} ms` : e), events, firstMs, ms: Math.round(performance.now() - t0) };
  } finally {
    clearTimeout(timer);
  }
}

// ---------- 账本（只读）----------

function sqlite(query) {
  const r = spawnSync("sqlite3", ["-json", `file:${ENV.db}?mode=ro`, query], { encoding: "utf8", timeout: 15_000 });
  if (r.status !== 0) throw new Error(`sqlite3 失败：${r.stderr}`);
  return r.stdout.trim() ? JSON.parse(r.stdout) : [];
}

/**
 * 本机应用（出借方）给某条出借通道设的并发上限；没有单独设就是全局默认；读不到返回 null。
 * 只用 SQL 的 json_extract 取这一个数：同一行里还有本机的设备私钥，不能让它进到脚本里。
 */
export function lenderConcurrencyLimit(channel) {
  const rows = sqlite(
    `select json_extract(value,'$.max_concurrency') as dflt,
            (select json_extract(j.value,'$.max_concurrency')
               from json_each(json_extract(settings.value,'$.host_channels')) j
              where json_extract(j.value,'$.channel_id') = '${channel.replace(/'/g, "''")}') as per
       from settings where key = 'mesh.config'`,
  );
  const r = rows[0];
  return r ? (r.per ?? r.dflt ?? null) : null;
}

export function ledgerMaxId() {
  return Number(sqlite("select coalesce(max(id),0) m from gateway_requests")[0].m);
}

/** 某个 id 之后、指定模型们的账本行。别人的批量任务也在写账本，所以按模型筛。 */
export function ledgerSince(afterId, models) {
  const list = models.map((m) => `'${m.replace(/'/g, "''")}'`).join(",");
  return sqlite(
    `select id, channel, account, model, routed, dialect, ok, status, kind, input_tokens, output_tokens,
            cache_read, cache_write, duration_ms
       from gateway_requests where id > ${Number(afterId)} and model in (${list}) order by id`,
  );
}

// ---------- 子进程 ----------

/**
 * 跑一个命令，输出落盘。返回 { code, signal, ms, stdout, stderr, timedOut }。
 * `env` 是完整环境（不继承），避免把真实的 HOME / 令牌带进去。
 */
export function run(cmd, args, { cwd, env, timeoutMs = 180_000, input, name } = {}) {
  return new Promise((resolve) => {
    const t0 = performance.now();
    const child = spawn(cmd, args, { cwd, env, stdio: ["pipe", "pipe", "pipe"] });
    let stdout = "";
    let stderr = "";
    let timedOut = false;
    const timer = setTimeout(() => {
      timedOut = true;
      child.kill("SIGTERM");
      setTimeout(() => child.kill("SIGKILL"), 3000);
    }, timeoutMs);
    child.stdout.on("data", (d) => (stdout += d));
    child.stderr.on("data", (d) => (stderr += d));
    child.on("close", (code, signal) => {
      clearTimeout(timer);
      const res = { code, signal, ms: Math.round(performance.now() - t0), stdout: mask(stdout), stderr: mask(stderr), timedOut };
      if (name) {
        mkdirSync(ENV.out, { recursive: true });
        writeFileSync(join(ENV.out, `${name}.stdout.txt`), res.stdout);
        writeFileSync(join(ENV.out, `${name}.stderr.txt`), res.stderr);
      }
      resolve(res);
    });
    child.on("error", (e) => {
      clearTimeout(timer);
      resolve({ code: -1, signal: null, ms: Math.round(performance.now() - t0), stdout, stderr: String(e), timedOut });
    });
    if (input !== undefined) child.stdin.end(input);
    else child.stdin.end();
  });
}

/** 干净的、不继承宿主的环境。 */
export function cleanEnv(extra) {
  return {
    PATH: [join(homedir(), ".local/bin"), join(homedir(), ".nvm/versions/node/v22.22.0/bin"), "/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin", "/usr/sbin", "/sbin"].join(":"),
    LANG: "en_US.UTF-8",
    TERM: "dumb",
    NO_COLOR: "1",
    ...extra,
  };
}

/** 每个场景一个干净的沙盒目录。 */
export function sandbox(name, files = {}) {
  const dir = join(ENV.work, name);
  mkdirSync(dir, { recursive: true });
  for (const [rel, content] of Object.entries(files)) {
    const p = join(dir, rel);
    mkdirSync(join(p, ".."), { recursive: true });
    writeFileSync(p, content);
  }
  return dir;
}

export function readIf(path) {
  return existsSync(path) ? readFileSync(path, "utf8") : null;
}

// ---------- 图片 ----------

import { deflateSync } from "node:zlib";

function crc32(buf) {
  let c;
  let crc = 0xffffffff;
  for (let n = 0; n < buf.length; n++) {
    c = (crc ^ buf[n]) & 0xff;
    for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
    crc = (crc >>> 8) ^ c;
  }
  return (crc ^ 0xffffffff) >>> 0;
}

/** 纯色 PNG（base64）。不依赖外部文件，测试要看图的场景用它。 */
export function solidPng(w, h, [r, g, b]) {
  const chunk = (type, data) => {
    const t = Buffer.from(type, "ascii");
    const len = Buffer.alloc(4);
    len.writeUInt32BE(data.length);
    const crc = Buffer.alloc(4);
    crc.writeUInt32BE(crc32(Buffer.concat([t, data])));
    return Buffer.concat([len, t, data, crc]);
  };
  const ihdr = Buffer.alloc(13);
  ihdr.writeUInt32BE(w, 0);
  ihdr.writeUInt32BE(h, 4);
  ihdr[8] = 8; // 位深
  ihdr[9] = 2; // RGB
  const row = Buffer.concat([Buffer.from([0]), Buffer.from(Array.from({ length: w }, () => [r, g, b]).flat())]);
  const raw = Buffer.concat(Array.from({ length: h }, () => row));
  return Buffer.concat([
    Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
    chunk("IHDR", ihdr),
    chunk("IDAT", deflateSync(raw)),
    chunk("IEND", Buffer.alloc(0)),
  ]).toString("base64");
}

// ---------- 报告 ----------

export class Report {
  constructor(title) {
    this.title = title;
    this.rows = [];
    this.t0 = Date.now();
  }
  add(group, name, ok, detail = "", extra = {}) {
    const row = { group, name, ok, detail: mask(detail), ...extra };
    this.rows.push(row);
    // "info"：只是记录一个观察（不算通过也不算失败），比如「出借的请求有没有进账本」。
    const mark = ok === "skip" ? "–" : ok === "info" ? "ℹ" : ok ? "✓" : "✗";
    console.log(`  ${mark} [${group}] ${name}${detail ? "  · " + row.detail.slice(0, 220) : ""}`);
    return ok;
  }
  summary() {
    const pass = this.rows.filter((r) => r.ok === true).length;
    const fail = this.rows.filter((r) => r.ok === false).length;
    const skip = this.rows.filter((r) => r.ok === "skip").length;
    console.log(`\n${this.title}：通过 ${pass} · 失败 ${fail} · 跳过 ${skip}（${((Date.now() - this.t0) / 1000).toFixed(0)} s）`);
    mkdirSync(ENV.out, { recursive: true });
    const file = join(ENV.out, `${this.title.replace(/\W+/g, "_")}.json`);
    writeFileSync(file, JSON.stringify({ title: this.title, at: new Date().toISOString(), pass, fail, skip, rows: this.rows }, null, 2));
    console.log(`明细 → ${file}`);
    return fail === 0;
  }
}
