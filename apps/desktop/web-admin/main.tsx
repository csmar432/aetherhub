import "./flag";
import React, { useCallback, useEffect, useState } from "react";
import ReactDOM from "react-dom/client";
import { App } from "../src/App";
import { Mark } from "../src/ui/Mark";
import { Spinner } from "../src/ui/primitives";
import { initTheme } from "../src/ui/theme";
import { startEventStream, stopEventStream } from "./web-event";
import "../src/styles.css";
import "../src/framework.css";
import "../src/components.css";

// 浏览器标签页没有 macOS 窗口红绿灯，固定按无红绿灯紧凑顶栏渲染。
document.documentElement.dataset.platform = "linux";

try {
  initTheme();
} catch (e) {
  console.error("initTheme error:", e);
}

type AuthState = "checking" | "unauthenticated" | "authenticated";

function AdminRoot() {
  const [auth, setAuth] = useState<AuthState>("checking");
  const [version, setVersion] = useState<string>("");
  const [token, setToken] = useState("");
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const checkSession = useCallback(async () => {
    try {
      const res = await fetch("./api/auth/session", { credentials: "same-origin" });
      if (!res.ok) {
        setAuth("unauthenticated");
        return;
      }
      const data = (await res.json()) as { authenticated?: boolean; version?: string };
      if (data.version) setVersion(data.version);
      if (data.authenticated) {
        startEventStream();
        setAuth("authenticated");
      } else {
        stopEventStream();
        setAuth("unauthenticated");
      }
    } catch {
      setError("无法连接 Nexus 管理服务，请检查服务是否正在运行。");
      setAuth("unauthenticated");
    }
  }, []);

  useEffect(() => {
    void checkSession();
  }, [checkSession]);

  useEffect(() => {
    const onUnauth = () => {
      stopEventStream();
      setAuth("unauthenticated");
    };
    const onLogout = () => {
      stopEventStream();
      void fetch("./api/auth/logout", {
        method: "POST",
        credentials: "same-origin",
        headers: { "X-Nexus-Admin": "1" },
      }).finally(() => {
        setToken("");
        setAuth("unauthenticated");
      });
    };
    window.addEventListener("nexus:admin-unauthorized", onUnauth);
    window.addEventListener("nexus:admin-logout", onLogout);
    return () => {
      window.removeEventListener("nexus:admin-unauthorized", onUnauth);
      window.removeEventListener("nexus:admin-logout", onLogout);
    };
  }, []);

  async function onSubmit(e: React.FormEvent) {
    e.preventDefault();
    const trimmed = token.trim();
    if (!trimmed) return;
    setSubmitting(true);
    setError(null);
    try {
      const res = await fetch("./api/auth/login", {
        method: "POST",
        credentials: "same-origin",
        headers: {
          "Content-Type": "application/json",
          "X-Nexus-Admin": "1",
        },
        body: JSON.stringify({ token: trimmed }),
      });
      const body = (await res.json().catch(() => ({}))) as { ok?: boolean; message?: string };
      if (!res.ok || !body.ok) {
        setError(body.message || "管理口令不正确，请重试。");
        return;
      }
      setToken("");
      startEventStream();
      setAuth("authenticated");
    } catch {
      setError("网络请求失败，请检查管理端口连接。");
    } finally {
      setSubmitting(false);
    }
  }

  if (auth === "checking") {
    return (
      <div className="wadmin-boot">
        <Spinner />
        <span>正在连接 Nexus 管理端…</span>
      </div>
    );
  }

  if (auth === "unauthenticated") {
    return (
      <div className="wadmin-screen">
        <form className="wadmin-card" onSubmit={(e) => void onSubmit(e)}>
          <div className="wadmin-brand">
            <Mark size={28} />
            <div>
              <h1 className="wadmin-title">Nexus 管理端</h1>
              <p className="wadmin-sub">服务端守护模式{version ? ` · v${version}` : ""}</p>
            </div>
          </div>

          <p className="wadmin-desc">
            输入管理口令以进入控制台。若忘记口令，可在服务器终端运行 <code className="mono">aetherhubd admin-token</code> 查看或重置。
          </p>

          <div className="wadmin-field">
            <input
              className="input mono wadmin-input"
              type="password"
              autoFocus
              autoComplete="current-password"
              placeholder="nxa-..."
              aria-label="管理口令"
              value={token}
              disabled={submitting}
              onChange={(e) => {
                setToken(e.target.value);
                setError(null);
              }}
            />
            {error ? <p className="wadmin-err">{error}</p> : null}
          </div>

          <button
            type="submit"
            className="ti-key is-ink wadmin-submit"
            disabled={submitting || !token.trim()}
          >
            {submitting ? <Spinner /> : null}
            {submitting ? "验证中…" : "进入控制台"}
          </button>
        </form>
      </div>
    );
  }

  return <App />;
}

const root = document.getElementById("root");
if (!root) throw new Error("找不到 #root");

ReactDOM.createRoot(root).render(
  <React.StrictMode>
    <AdminRoot />
  </React.StrictMode>,
);
