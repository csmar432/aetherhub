/**
 * `@tauri-apps/api/core` 的浏览器 HTTP RPC 实现：
 * 将 `invoke(cmd, args)` 映射为 `POST ./api/rpc/{cmd}`，返回与 Tauri 完全一致的数据与 `AppError` 契约。
 */


/** 桌面端由 Rust 直接拉起系统浏览器的授权命令；Web 模式下改为由浏览器打开新标签页。 */
const AUTO_OPEN_OAUTH_CMDS = new Set([
  "chatgpt_login_start",
  "kiro_login_start",
  "kiro_social_start",
  "accounts_start_oauth",
]);

/** 依赖 localhost 回调端口的 PKCE 授权：当浏览器不在服务端本机打开时，直接切换为手动粘贴回调地址模式。 */
const LOCAL_CALLBACK_CMDS = new Set([
  "chatgpt_login_start",
  "claude_login_start",
  "antigravity_login_start",
]);

export class Resource {
  constructor(public readonly rid: number = 0) {}
  async close(): Promise<void> {}
}

export class Channel<T = unknown> {
  onmessage: (message: T) => void = () => {};
  toJSON(): string {
    return "__CHANNEL__:0";
  }
}

export function convertFileSrc(filePath: string, protocol = "asset"): string {
  if (protocol === "aetherhub-image") {
    return `./api/images/${encodeURIComponent(filePath)}`;
  }
  return `./api/assets/${encodeURIComponent(filePath)}`;
}

export async function invoke<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  const res = await fetch(`./api/rpc/${encodeURIComponent(cmd)}`, {
    method: "POST",
    credentials: "same-origin",
    headers: {
      "Content-Type": "application/json",
      "X-Nexus-Admin": "1",
    },
    body: JSON.stringify(args ?? {}),
  });

  if (res.status === 401) {
    window.dispatchEvent(new CustomEvent("nexus:admin-unauthorized"));
    throw {
      code: "unauthorized",
      message: "管理后台未登录或会话已过期。",
      hint: "请重新输入服务端 Admin Token 登录。",
    };
  }

  let body: { ok?: boolean; data?: unknown; error?: unknown } | null = null;
  try {
    body = (await res.json()) as { ok?: boolean; data?: unknown; error?: unknown };
  } catch {
    throw {
      code: "network",
      message: `管理接口返回了无法解析的响应（HTTP ${res.status}）。`,
    };
  }

  if (!res.ok || body?.ok === false) {
    throw (
      body?.error ?? {
        code: "internal",
        message: `管理命令 ${cmd} 执行失败（HTTP ${res.status}）。`,
      }
    );
  }

  const data = body?.data as Record<string, unknown> | null | undefined;
  if (data && typeof data === "object") {
    if (LOCAL_CALLBACK_CMDS.has(cmd)) {
      data.callbackListening = false;
    }
    if (AUTO_OPEN_OAUTH_CMDS.has(cmd)) {
      const url =
        typeof data.authorizeUrl === "string"
          ? data.authorizeUrl
          : typeof data.loginUrl === "string"
            ? data.loginUrl
            : null;
      if (url) {
        window.open(url, "_blank", "noopener,noreferrer");
      }
    }
  }

  return (body ? body.data : undefined) as T;
}
