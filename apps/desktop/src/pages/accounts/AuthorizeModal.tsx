/**
 * 授权取 token（ARCHITECTURE §5.1）。
 *
 * 弹窗里先把登录时要抄的东西摆齐 —— 邮箱、Cursor 密码、验证码 —— 每一样都带复制，
 * 然后一个按钮开隐私窗口。用户在浏览器里登录，应用后台轮询收 token。
 *
 * 授权是后台任务：弹窗关掉之后 token 才到是常事，列表那边靠 `oauth://state` 事件自己刷新。
 *
 * 邮箱照全局开关打码显示，复制键给的仍是原文：浏览器里要填的是真邮箱。
 */
import { useEffect, useRef, useState } from "react";
import { accounts, gateway, onOauthState } from "../../ipc/api";
import type { Account, OauthStarted, OauthState } from "../../ipc/types";
import { Banner, CopyButton, ErrorNote, Icon, Modal, Spinner } from "../../ui/primitives";
import { shownEmail, useEmailMask } from "../../ui/privacy";
import { Segmented } from "../../ui/Segmented";
import {
  DEFAULT_RISK_PRESELECT,
  RiskPreselectRow,
  useAccountRiskMap,
  type RiskPreselectValue,
} from "./RiskPreselectRow";
import "./acct-cursor.css";

type LoginWinMode = "webview" | "incognito";

const WIN_MODES: Array<{ value: LoginWinMode; label: string }> = [
  { value: "webview", label: "内置隔离窗口（推荐 · 独立代理防串号）" },
  { value: "incognito", label: "系统无痕浏览器" },
];

export function AuthorizeModal({ account, onClose }: { account: Account; onClose: () => void }) {
  const [masked] = useEmailMask();
  const riskMap = useAccountRiskMap();
  const [winMode, setWinMode] = useState<LoginWinMode>("webview");
  const [risk, setRisk] = useState<RiskPreselectValue>(() => {
    const bound = riskMap.proxyBindings.find(
      (b) => b.accountId === account.id && b.platform.toLowerCase() === "cursor",
    );
    return { ...DEFAULT_RISK_PRESELECT, proxyNodeId: bound?.nodeId ?? "" };
  });
  const riskTouched = useRef(false);
  const [state, setState] = useState<OauthState | null>(null);
  const [started, setStarted] = useState<OauthStarted | null>(null);
  const [starting, setStarting] = useState(false);
  const [error, setError] = useState<unknown>(null);
  const [password, setPassword] = useState<string | null>(null);
  const myUuid = useRef<string | null>(null);
  const wvSessionRef = useRef<string | null>(null);
  const who = shownEmail(account.email, masked);

  // 代理绑定列表异步到达时，如用户尚未手动改选节点，自动同步已绑定节点
  useEffect(() => {
    if (riskTouched.current) return;
    const bound = riskMap.proxyBindings.find(
      (b) => b.accountId === account.id && b.platform.toLowerCase() === "cursor",
    );
    if (bound?.nodeId) {
      setRisk((prev) => (prev.proxyNodeId ? prev : { ...prev, proxyNodeId: bound.nodeId }));
    }
  }, [account.id, riskMap.proxyBindings]);

  // 弹窗关了授权还在跑，所以同时有几场在发事件是常态。
  // **发起之前一条都不认** —— 否则上一场的成功事件会落到这一场的界面上。
  useEffect(() => {
    const off = onOauthState((s) => {
      if (myUuid.current === null || s.uuid !== myUuid.current) return;
      setState(s);
      if (s.state === "succeeded" || s.state === "failed" || s.state === "cancelled") {
        if (wvSessionRef.current) {
          const wvId = wvSessionRef.current;
          wvSessionRef.current = null;
          void gateway.webviewLoginCancel(wvId).catch(() => {});
        }
      }
    });
    return () => void off.then((fn) => fn());
  }, []);

  useEffect(() => {
    return () => {
      if (wvSessionRef.current) {
        const wvId = wvSessionRef.current;
        wvSessionRef.current = null;
        void gateway.webviewLoginCancel(wvId).catch(() => {});
      }
    };
  }, []);

  async function start() {
    setStarting(true);
    setError(null);
    setState(null);
    const proxyNodeId = risk.proxyNodeId.trim() || null;
    try {
      if (wvSessionRef.current) {
        const prev = wvSessionRef.current;
        wvSessionRef.current = null;
        await gateway.webviewLoginCancel(prev).catch(() => {});
      }
      const session = await accounts.startOauth(account.email, {
        proxyNodeId,
        openBrowser: false,
      });
      myUuid.current = session.uuid;
      setStarted(session);
      if (winMode === "webview") {
        const wv = await gateway.webviewLoginStart({
          platform: "cursor",
          authorizeUrl: session.loginUrl,
          proxyNodeId,
          oauthSessionId: session.uuid,
        });
        wvSessionRef.current = wv.sessionId;
      } else {
        await accounts.openUrlIncognito(session.loginUrl);
      }
    } catch (err) {
      setError(err);
    } finally {
      setStarting(false);
    }
  }

  async function revealPassword() {
    try {
      setPassword(await accounts.revealSecret(account.id, "cursorPassword"));
      setError(null);
    } catch (err) {
      setError(err);
    }
  }

  const done = state?.state === "succeeded";
  const failed = state?.state === "failed";

  return (
    <Modal
      className="cur-modal"
      title={account.hasRefresh ? "重新授权" : "授权登录"}
      // 邮箱就在下面「登录时会用到」的第一行，标题区不再重复一遍。
      subtitle="默认通过内置隔离代理窗口登录（可选系统无痕浏览器），防旧 Cookie 串号。"
      onClose={onClose}
      footer={
        <>
          {started && !done && !failed ? (
            <button
              type="button"
              className="btn"
              onClick={() => {
                if (wvSessionRef.current) {
                  void gateway.webviewLoginCancel(wvSessionRef.current).catch(() => {});
                  wvSessionRef.current = null;
                }
                void accounts.cancelOauth(started.uuid);
                onClose();
              }}
            >
              取消授权
            </button>
          ) : null}
          <button type="button" className={done ? "btn btn-primary" : "btn"} onClick={onClose}>
            {done ? "完成" : "关闭"}
          </button>
        </>
      }
    >
      <div className="stack" style={{ gap: 14 }}>
        <section className="sheet">
          <div className="sheet-cap">登录时会用到</div>
          <div className="kv">
            <div className="kv-row">
              <span className="kv-k">邮箱</span>
              <span className="kv-v">
                <span className="selectable truncate mono">{who}</span>
                <CopyButton value={account.email} icon label="复制邮箱" />
              </span>
            </div>
            <div className="kv-row">
              <span className="kv-k">Cursor 密码</span>
              {!account.hasPassword ? (
                <span className="kv-v faint">没存密码，用邮箱验证码登录</span>
              ) : password != null ? (
                <span className="kv-v">
                  <code className="secret selectable truncate" title={password}>
                    {password}
                  </code>
                  <CopyButton value={password} icon label="复制密码" />
                  <button
                    type="button"
                    className="btn btn-sm btn-icon btn-quiet"
                    onClick={() => setPassword(null)}
                    aria-label="隐藏密码"
                  >
                    <Icon name="eyeOff" size={13} />
                  </button>
                </span>
              ) : (
                <span className="kv-v">
                  <span className="secret is-masked">••••••••••••</span>
                  <button
                    type="button"
                    className="btn btn-sm btn-icon btn-quiet"
                    onClick={() => void revealPassword()}
                    aria-label="显示密码"
                  >
                    <Icon name="eye" size={13} />
                  </button>
                </span>
              )}
            </div>
            <div className="kv-row">
              <span className="kv-k">验证码</span>
              <span className="kv-v faint tiny">浏览器要验证码时到邮箱里查看</span>
            </div>
          </div>
        </section>

        <RiskPreselectRow
          value={risk}
          onChange={(next) => {
            riskTouched.current = true;
            setRisk(next);
          }}
          nodes={riskMap.proxyNodes}
          strictIsolation={riskMap.strictIsolation}
          disabled={starting || (Boolean(started) && !done && !failed)}
          hideMachinePin
          compact
          title="授权出口节点"
        />

        {!started ? (
          <div className="stack" style={{ gap: 10 }}>
            <Segmented<LoginWinMode>
              size="sm"
              value={winMode}
              items={WIN_MODES}
              onChange={setWinMode}
              label="登录窗口模式"
            />
            <button
              type="button"
              className="btn btn-primary btn-lg"
              disabled={starting}
              onClick={() => void start()}
            >
              {starting ? <Spinner /> : <Icon name="external" size={15} />}
              {winMode === "webview" ? "打开内置隔离窗口登录" : "打开无痕浏览器登录"}
            </button>
          </div>
        ) : done ? (
          <Banner tone="ok" title="已收到 token，这个号可用了" />
        ) : failed ? (
          <Banner
            tone="bad"
            title={state.message}
            action={
              <button type="button" className="btn btn-sm" onClick={() => void start()}>
                重试
              </button>
            }
          />
        ) : (
          <Banner
            title={
              state?.state === "waiting"
                ? `等待${winMode === "webview" ? "隔离窗口" : "无痕浏览器"}里完成登录，已等 ${state.elapsedSecs} 秒`
                : winMode === "webview"
                  ? "已打开内置隔离窗口（独立 Cookie + 所选节点），等你登录"
                  : "已打开系统无痕浏览器，等你登录"
            }
            hint="登录会跳转 accounts.spacexsi.com；若遇异常可切换代理节点或点击右侧改用无痕浏览器打开。"
            action={
              <span className="row" style={{ gap: 6 }}>
                <button
                  type="button"
                  className="btn btn-sm"
                  onClick={() => void accounts.openUrlIncognito(started.loginUrl).catch(setError)}
                >
                  <Icon name="external" size={13} />
                  无痕浏览器打开
                </button>
                <CopyButton value={started.loginUrl} label="复制链接" />
              </span>
            }
          />
        )}

        {/* 开不了窗口、读不出密码：写在弹窗里，人还在这儿。 */}
        <ErrorNote error={error} />
      </div>
    </Modal>
  );
}
