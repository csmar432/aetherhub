/**
 * 回复里那条错误怎么说给人听。纯函数，不碰 DOM，好测。
 *
 * - 拆成三段：标题（一句人话）、正文（具体说明）、原始码（小字置灰放副行，排障时对得上）。
 * - 内部代号不当标题：`ERROR_RATE_LIMITED` 写成「请求被限流」，代号本身退到副行。
 * - 网关已经翻成人话、又在末尾接了「上游原话：…」的，原话同样退到副行，正文只留人话。
 * - 用户自己按的停止不是错误：认出来，界面上画成一行中性的「已停止」，不是红卡。
 */

export interface FormattedError {
  /** 标题：一句人话。 */
  title: string;
  message: string;
  /** 原始的内部码，或网关带回来的上游原话（有才给）。 */
  code?: string;
}

/** 网关把上游原文接在这几个字后面（aetherhub-gateway `images::clarify_permission`）。 */
const UPSTREAM_RAW = "上游原话：";

/**
 * 认得的内部码 → 人话。键一律小写；查表前去掉 `ERROR_` 前缀和网关的「 error」尾巴
 * （网关把上游错误写成 `rate_limit error: …`）。
 * 来源：Cursor 的错误枚举（`ERROR_*`）、网关的分类（aetherhub-gateway `UpstreamKind`）、
 * OpenAI / Anthropic 兼容口的 `error.type` / `error.code`。
 */
const CODE_TITLES: Record<string, string> = {
  rate_limited: "请求被限流",
  rate_limited_changeable: "请求被限流",
  rate_limit: "请求被限流",
  rate_limit_error: "请求被限流",
  rate_limit_exceeded: "请求被限流",
  too_many_requests: "请求被限流",
  provider: "上游服务繁忙",
  provider_error: "上游服务繁忙",
  overloaded: "上游服务繁忙",
  overloaded_error: "上游服务繁忙",
  bad_model_name: "模型不可用",
  invalid_model: "模型不可用",
  invalid_model_id: "模型不可用",
  model_not_found: "模型不可用",
  model_unsupported: "模型不可用",
  model_blocked: "模型被禁用",
  auth: "登录已失效",
  not_logged_in: "登录已失效",
  unauthorized: "登录已失效",
  authentication_error: "登录已失效",
  invalid_api_key: "API Key 无效",
  account_closed: "账号已停用",
  forbidden: "没有权限",
  permission_error: "没有权限",
  permission_denied: "没有权限",
  quota: "额度用尽",
  quota_exceeded: "额度用尽",
  insufficient_quota: "额度用尽",
  bad_request: "请求无效",
  invalid_request: "请求无效",
  invalid_request_error: "请求无效",
  context_length_exceeded: "上下文过长",
  timeout: "请求超时",
  timeout_error: "请求超时",
  upstream: "上游出错",
  api_error: "上游出错",
  server_error: "上游出错",
  internal_error: "上游出错",
  // Cursor 用它包一句自定义的话：真正的内容在正文里，标题只说「失败了」。
  custom_message: "请求失败",
  canceled: "请求已取消",
  cancelled: "请求已取消",
};

/** 去掉前缀 / 尾巴、统一成查表用的键。 */
function codeKey(raw: string): string {
  return raw
    .trim()
    .replace(/\s+error$/i, "")
    .replace(/^error_/i, "")
    .replace(/[.-]/g, "_")
    .toLowerCase();
}

/**
 * 这串字是不是一个内部代号（而不是一句话）。只认三种长相：
 * 全大写带下划线（`ERROR_RATE_LIMITED`）、小写带下划线（`model_not_found`）、
 * 网关的「`kind` error」（`rate_limit error`）；单个小写词只认表里有的（`quota`、`timeout`）。
 * 「Error」「Failed」这种英文单词不算 —— 拿它当代号放副行只是噪音。
 */
export function looksLikeCode(raw: string | null | undefined): boolean {
  const s = (raw ?? "").trim();
  if (!s || s.length > 64) return false;
  if (/^[A-Z][A-Z0-9]*(?:_[A-Z0-9]+)+$/.test(s)) return true;
  if (/^[a-z][a-z0-9]*(?:[_.-][a-z0-9]+)+$/.test(s)) return true;
  // 只认小写：「Server error」是一句英文，不是网关的分类名。
  if (/^[a-z][a-z0-9_]* error$/.test(s)) return true;
  return /^[a-z]+$/.test(s) && codeKey(s) in CODE_TITLES;
}

/** 认得的代号给人话；不认得给 null。 */
export function codeTitle(raw: string | null | undefined): string | null {
  if (!raw || !looksLikeCode(raw)) return null;
  return CODE_TITLES[codeKey(raw)] ?? null;
}

/** 用户自己按了停止：Rust 把半截回复带着「已停止。」落库。这不是错误，不该画成红卡。 */
export function isStoppedError(raw: string | null | undefined): boolean {
  if (!raw) return false;
  return /^(?:\[网关错误\]\s*)?(?:已停止|已取消|用户已停止|stopped|cancell?ed)\s*[。.!！]?$/i.test(raw.trim());
}

/**
 * 原始错误串 → 标题 / 正文 / 原始码。
 *
 * 认三种写法：`前缀：{JSON}`（Kiro 这类把上游原文整段带回来的）、`前缀：一句话`、一整句话。
 * 前缀像代号就换成人话、代号退到副行；前缀本来就是人话（「上游连接中断」）就原样当标题。
 * `isInterrupted`：前面已经出了一截正文，兜底标题写「回复中断」而不是「请求失败」。
 */
export function formatErrorMessage(raw: string, isInterrupted = false): FormattedError {
  const fallback = isInterrupted ? "回复中断" : "请求失败";
  let text = (raw || "").trim();
  text = text.replace(/^\[网关错误\]\s*/, "");

  // 「人话。上游原话：原文」：人话照常拆成标题和正文，原文退到副行。
  const rawAt = text.indexOf(UPSTREAM_RAW);
  if (rawAt > 0) {
    const original = text.slice(rawAt + UPSTREAM_RAW.length).trim();
    if (original) return { ...formatErrorMessage(text.slice(0, rawAt), isInterrupted), code: original };
  }

  /** 前缀是人话就用它；是代号就查表；都不行用兜底。 */
  const titleOf = (prefix: string, code?: string) =>
    prefix && !looksLikeCode(prefix) ? prefix : (codeTitle(prefix) ?? codeTitle(code) ?? fallback);

  // 整段 JSON，或「前缀 + 内嵌 JSON」（如 Kiro 额度用尽：{"message":"...","reason":"..."}）。
  // 整段 JSON 要先认：不然 `{"error":{…}}` 里第一个「:{」会被当成前缀的冒号。
  const wholeJson = text.startsWith("{") && text.endsWith("}");
  let prefix = "";
  let jsonPart = "";
  if (wholeJson) {
    jsonPart = text;
  } else {
    const colonIdx = text.search(/[:：]\s*\{/);
    if (colonIdx !== -1) {
      prefix = text.slice(0, colonIdx).trim();
      jsonPart = text.slice(colonIdx + 1).trim();
    }
  }

  if (jsonPart) {
    try {
      const parsed = JSON.parse(jsonPart);
      const innerMsg =
        typeof parsed.message === "string"
          ? parsed.message
          : typeof parsed.error?.message === "string"
            ? parsed.error.message
            : typeof parsed.error === "string"
              ? parsed.error
              : null;
      const jsonCode =
        typeof parsed.reason === "string"
          ? parsed.reason
          : typeof parsed.code === "string"
            ? String(parsed.code)
            : typeof parsed.error?.type === "string"
              ? parsed.error.type
              : typeof parsed.error?.code === "string"
                ? String(parsed.error.code)
                : undefined;

      if (innerMsg) {
        const code = looksLikeCode(prefix) ? prefix : jsonCode;
        return { title: titleOf(prefix, jsonCode), message: innerMsg, ...(code ? { code } : {}) };
      }
    } catch {
      // 不是合法 JSON：走下面的兜底。
    }
  }

  // 普通前缀：「前缀：具体说明」。网址里的冒号（https://）不算前缀。
  const plainColon = wholeJson ? -1 : text.search(/[:：]/);
  if (plainColon > 0 && plainColon < 32) {
    const head = text.slice(0, plainColon).trim();
    const rest = text.slice(plainColon + 1).trim();
    if (rest && !rest.startsWith("//")) {
      return looksLikeCode(head) ? { title: titleOf(head), message: rest, code: head } : { title: head, message: rest };
    }
  }

  // 整句就是一个代号（`ERROR_RATE_LIMITED`）：标题换人话，代号退到副行。
  if (looksLikeCode(text)) return { title: titleOf(text), message: "", code: text };

  return { title: fallback, message: text || "发生未知错误" };
}
