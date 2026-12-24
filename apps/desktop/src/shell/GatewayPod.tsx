import { useEffect, useRef, useState } from "react";
import { errorText, gateway as gatewayApi } from "../ipc/api";
import type { GatewayStatus, UsageSummary } from "../ipc/types";
import { gatewayChanged, onGatewayChanged, setGatewayRunning } from "../relay/gatewayBus";
import { useRelay } from "../relay/useRelay";
import { pollWhileVisible } from "../ui/pollWhileVisible";
import { confirm } from "../ui/confirm";
import { compactNumber } from "../ui/traffic";
import { Banner, Icon, Modal, Opt, Spinner, Switch } from "../ui/primitives";
import { T } from "../ui/terms";
import { toast } from "../ui/toast";
import type { Route } from "./nav";

/**
 * 侧栏左下角的本地网关底座。在任何页面都能：看网关开没开、开关它、进网关设置、打开实时请求流。
 *
 * - 上层：状态点 + 「本地网关」+ 地址，整块点开网关设置弹窗；右边是开关。
 * - 下层：「实时请求流 · 今日 N tok」，点了从右侧滑出请求流抽屉，不再把人带离当前页。
 *
 * 开关走 `setGatewayRunning`：开 / 关完广播一声，概览、接入、模型页立即同步；失败用 toast 说出来。
 */
export function GatewayPod({
  onOpenActivity,
}: {
  /** 以前点名字去概览；现在名字这一块打开网关设置，概览在侧栏里就有。留着只为兼容调用方。 */
  onGo?: (r: Route) => void;
  onOpenActivity: () => void;
}) {
  const { gateway: status, reload, loading } = useRelay({ pollMs: 5000 });
  const [todayTokens, setTodayTokens] = useState<number | null>(null);
  const [busy, setBusy] = useState(false);
  const [settingsOpen, setSettingsOpen] = useState(false);

  useEffect(() => {
    let alive = true;
    const fetchToday = async (current: () => boolean) => {
      try {
        const { today } = await gatewayApi.usage(1);
        if (current()) setTodayTokens(today.inputTokens + today.outputTokens);
      } catch {
        if (current()) setTodayTokens(null);
      }
    };
    const stopPoll = pollWhileVisible((current) => fetchToday(() => alive && current()), 30_000);
    const stopBus = onGatewayChanged(() => void fetchToday(() => alive));
    return () => {
      alive = false;
      stopPoll();
      stopBus();
    };
  }, []);

  const running = Boolean(status?.running);
  const port = status?.running ? status.running.addr.split(":").pop() : status?.settings.port;

  async function toggle(next: boolean) {
    setBusy(true);
    try {
      await setGatewayRunning(next);
    } catch (e) {
      toast.error(next ? "网关没能开启" : "网关没能停止", { detail: e });
    } finally {
      setBusy(false);
    }
  }

  return (
    <div className="gateway-pod-wrap">
      <div className={`gpod${running ? " is-running" : ""}`}>
        <div className="gpod-top">
          {/* 名字和地址这一整块就是「网关设置」的入口：常驻的小图标在 216px 的侧栏里只会是一粒对不齐的噪点。
              指上去底色浅一档、名字后面浮出一个「›」，说这里点得开。 */}
          <button
            type="button"
            className="gpod-id"
            aria-haspopup="dialog"
            aria-label={`${T.gateway}设置`}
            disabled={!status}
            onClick={() => setSettingsOpen(true)}
          >
            <span className="gpod-name">
              <span className={`gpod-dot${running ? " is-live" : ""}`} aria-hidden />
              {T.gateway}
              <Icon name="chevron" size={11} className="gpod-more" />
            </span>
            <span className="gpod-addr truncate">
              {!status ? (loading ? "读取中…" : "状态暂不可用") : running ? status.running?.addr : `${T.gatewayStopped} · :${port}`}
            </span>
          </button>
          <Switch checked={running} disabled={busy || !status} onChange={(v) => void toggle(v)} label={running ? T.gatewayStop : T.gatewayStart} />
        </div>
        <button type="button" className="gpod-stream" onClick={onOpenActivity} title="今天经本地网关的 Tokens">
          <BoltIcon />
          <span>实时请求流</span>
          {running ? <span className="gpod-pulse" aria-hidden /> : null}
          <span className="gpod-metric">今日 {todayTokens == null ? "—" : `${compactNumber(todayTokens)} tok`}</span>
        </button>
      </div>
      {settingsOpen ? <GatewayInspectorModal status={status} onClose={() => setSettingsOpen(false)} onReload={reload} /> : null}
    </div>
  );
}

function BoltIcon() {
  return (
    <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.7" strokeLinecap="round" strokeLinejoin="round" aria-hidden>
      <path d="M13 3 5 13.5h6L10 21l8-10.5h-6L13 3Z" />
    </svg>
  );
}

/**
 * 网关设置。端口、随应用启动、访问口令三样东西**一起**通过底部「保存」提交：
 * 点「更换」只是把「保存时换一把新口令」记下来（可以撤回），不会当场让所有客户端 401。
 * 保存时换了口令，弹窗留着、把新口令亮出来，方便复制去重新接入。
 */
export function GatewayInspectorModal({
  status,
  onClose,
  onReload,
}: {
  status: GatewayStatus | null;
  usage?: UsageSummary | null;
  onClose: () => void;
  onReload: () => Promise<void> | void;
  onGo?: (r: Route) => void;
}) {
  const savedPort = status?.settings.port ?? 8787;
  const savedHost = status?.settings.bindHost ?? "127.0.0.1";
  const savedAutostart = status?.settings.autostart ?? false;
  const savedProxy = status?.settings.proxyUrl ?? "";
  const savedPublicUrl = status?.settings.publicUrl ?? "";
  const [portInput, setPortInput] = useState<string>(String(savedPort));
  const [hostInput, setHostInput] = useState<string>(savedHost);
  const [autostart, setAutostart] = useState<boolean>(savedAutostart);
  const [proxyInput, setProxyInput] = useState<string>(savedProxy);
  const [publicUrlInput, setPublicUrlInput] = useState<string>(savedPublicUrl);
  const [testingProxy, setTestingProxy] = useState(false);
  const [proxyTest, setProxyTest] = useState<{ ok: boolean; message: string } | null>(null);
  const [key, setKey] = useState<string | null>(null);
  /** 待保存：保存时换一把新口令。 */
  const [rotate, setRotate] = useState(false);
  /** 刚保存时换出来的新口令；有它时弹窗停在「已更换」那一步。 */
  const [rotated, setRotated] = useState<string | null>(null);
  const [copied, setCopied] = useState(false);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const copiedTimer = useRef<number | undefined>(undefined);
  useEffect(() => () => window.clearTimeout(copiedTimer.current), []);

  const running = Boolean(status?.running);
  const addr = status?.running ? status.running.addr : `${savedHost}:${savedPort}`;
  const port = /^\d+$/.test(portInput.trim()) ? Number(portInput.trim()) : NaN;
  const portValid = Number.isInteger(port) && port >= 1024 && port <= 65535;
  const portChanged = portValid && port !== savedPort;
  const cleanHost = hostInput.trim() || "127.0.0.1";
  const hostChanged = cleanHost !== savedHost;
  const cleanProxy = proxyInput.trim();
  const proxyChanged = cleanProxy !== savedProxy.trim();
  const cleanPublicUrl = publicUrlInput.trim();
  const publicUrlChanged = cleanPublicUrl !== savedPublicUrl.trim();
  const settingsDirty = portChanged || hostChanged || autostart !== savedAutostart || proxyChanged || publicUrlChanged;
  const dirty = settingsDirty || rotate;
  // 端口或监听地址要重新绑定才算数：开着的网关改了它们，保存时顺手重启；出站代理热生效无需重启。
  const restartOnSave = running && (portChanged || hostChanged);

  async function runProxyTest() {
    if (!cleanProxy) return;
    setTestingProxy(true);
    setProxyTest(null);
    setError(null);
    try {
      const res = await gatewayApi.testProxy(cleanProxy);
      setProxyTest({ ok: res.ok, message: res.message });
    } catch (e) {
      setProxyTest({ ok: false, message: errorText(e) });
    } finally {
      setTestingProxy(false);
    }
  }

  async function revealKey(): Promise<string | null> {
    try {
      const k = key ?? (await gatewayApi.revealKey());
      setKey(k);
      return k;
    } catch (e) {
      setError(errorText(e));
      return null;
    }
  }

  async function copyKey() {
    const k = rotated ?? (await revealKey());
    if (!k) return;
    try {
      await navigator.clipboard.writeText(k);
    } catch {
      toast.error("没能写进剪贴板", { detail: "可以点眼睛图标显示口令后手动选中复制。" });
      return;
    }
    setCopied(true);
    window.clearTimeout(copiedTimer.current);
    copiedTimer.current = window.setTimeout(() => setCopied(false), 1400);
  }

  async function save() {
    if (!portValid) {
      setError("端口要在 1024 到 65535 之间");
      return;
    }
    if (rotate) {
      const ok = await confirm("已经填了旧口令的客户端会立刻收到 401，要到「接入」页重新接入。", {
        title: "保存并更换访问口令？",
        okLabel: "更换并保存",
        danger: true,
      });
      if (!ok) return;
    }
    setSaving(true);
    setError(null);
    try {
      if (settingsDirty) {
        await gatewayApi.updateSettings({
          port,
          bindHost: cleanHost,
          autostart,
          proxyUrl: cleanProxy,
          publicUrl: cleanPublicUrl,
        });
      }
      if (restartOnSave) {
        await gatewayApi.stop();
        await gatewayApi.start();
      }
      const fresh = rotate ? await gatewayApi.rotateKey() : null;
      gatewayChanged();
      await onReload();
      if (fresh) {
        setRotated(fresh);
        setKey(fresh);
        setRotate(false);
        toast.ok("访问口令已更换");
      } else {
        toast.ok(restartOnSave ? "已保存，网关已按新地址重启" : "已保存");
        onClose();
      }
    } catch (e) {
      setError(errorText(e));
    } finally {
      setSaving(false);
    }
  }

  return (
    <Modal
      onClose={onClose}
      compact
      className="gw-modal"
      title="本地网关"
      subtitle={
        <span className="gw-modal-state">
          <span className={`gpod-dot${running ? " is-live" : ""}`} />
          {running ? T.gatewayRunning : T.gatewayStopped}
          <span className="mono">{addr}</span>
        </span>
      }
      footer={
        rotated ? (
          <button type="button" className="btn btn-primary" onClick={onClose}>
            完成
          </button>
        ) : (
          <>
            {error ? <span className="gw-modal-err">{error}</span> : null}
            <button type="button" className="btn" onClick={onClose}>
              取消
            </button>
            <button type="button" className="btn btn-primary" disabled={!dirty || saving} onClick={() => void save()}>
              {saving ? <Spinner /> : null}
              {restartOnSave ? "保存并重启" : "保存"}
            </button>
          </>
        )
      }
    >
      {rotated ? (
        <div style={{ marginBottom: 12 }}>
          <Banner tone="ok" title="新口令已生效" hint="旧口令已作废。到「接入」页给每个客户端点一次「修复接入」，配置里的口令会自动换成新的。" />
        </div>
      ) : null}
      <div className="opts is-flush">
        <Opt
          icon="globe"
          title="端口"
          desc={!portValid ? "1024 – 65535" : restartOnSave ? "保存后网关会重启一次" : `当前监听 ${cleanHost}`}
          tone={!portValid ? "bad" : undefined}
        >
          <input
            className="input num opt-num gw-modal-port"
            inputMode="numeric"
            aria-label="端口"
            aria-invalid={!portValid}
            disabled={Boolean(rotated)}
            value={portInput}
            onChange={(e) => {
              setPortInput(e.target.value.replace(/[^\d]/g, "").slice(0, 5));
              setError(null);
            }}
          />
        </Opt>
        <Opt
          icon="server"
          title="监听地址"
          desc={
            cleanHost === "127.0.0.1" || cleanHost === "::1"
              ? "仅本机回环访问"
              : "对外提供网关服务，所有接口强制校验访问口令"
          }
          tone={cleanHost !== "127.0.0.1" && cleanHost !== "::1" ? "warn" : undefined}
        >
          <span className="opt-acts">
            <input
              className="input gw-modal-proxy mono"
              aria-label="监听地址"
              placeholder="127.0.0.1"
              spellCheck={false}
              disabled={Boolean(rotated)}
              value={hostInput}
              onChange={(e) => {
                setHostInput(e.target.value);
                setError(null);
              }}
            />
            {!rotated ? (
              <button
                type="button"
                className="btn btn-sm btn-quiet"
                onClick={() => {
                  setHostInput(cleanHost === "0.0.0.0" ? "127.0.0.1" : "0.0.0.0");
                  setError(null);
                }}
              >
                {cleanHost === "0.0.0.0" ? "仅本机" : "全网卡"}
              </button>
            ) : null}
          </span>
        </Opt>
        <Opt icon="power" title="随应用启动" desc="打开 AetherHub 时自动开启网关" tone={autostart ? "on" : undefined}>
          <Switch checked={autostart} disabled={Boolean(rotated)} label="随应用启动" onChange={setAutostart} />
        </Opt>
        <Opt
          icon="network"
          title="出站代理"
          desc={proxyTest ? proxyTest.message : undefined}
          tone={proxyTest ? (proxyTest.ok ? "on" : "bad") : undefined}
        >
          <span className="opt-acts">
            <input
              className="input gw-modal-proxy mono"
              aria-label="出站代理"
              placeholder="http://127.0.0.1:7890"
              spellCheck={false}
              disabled={Boolean(rotated)}
              value={proxyInput}
              onChange={(e) => {
                setProxyInput(e.target.value);
                setProxyTest(null);
                setError(null);
              }}
            />
            {cleanProxy && !rotated ? (
              <button
                type="button"
                className="btn btn-sm btn-quiet"
                disabled={testingProxy || saving}
                onClick={() => void runProxyTest()}
              >
                {testingProxy ? <Spinner /> : "测一下"}
              </button>
            ) : null}
          </span>
        </Opt>
        <Opt
          icon="globe"
          title="公网 / 局域网接入地址"
          desc="用于生成移动端接入二维码、云端 Cursor 直连与远端配置（留空则默认本机地址）"
        >
          <span className="opt-acts">
            <input
              className="input gw-modal-proxy mono"
              aria-label="公网或局域网接入基地址"
              placeholder="https://ai.example.com"
              spellCheck={false}
              disabled={Boolean(rotated)}
              value={publicUrlInput}
              onChange={(e) => {
                setPublicUrlInput(e.target.value);
                setError(null);
              }}
            />
          </span>
        </Opt>
        <Opt
          icon="key"
          title={T.accessKey}
          desc={
            rotated
              ? "这是新口令，复制后填进客户端"
              : rotate
                ? "保存后生成新口令，旧口令随即失效"
                : status?.apiKeySet
                  ? "客户端里的 API Key 填它"
                  : "首次开启网关时生成"
          }
          tone={rotate ? "warn" : undefined}
          body={key ? <code className="gw-modal-key mono selectable">{key}</code> : undefined}
        >
          <span className="opt-acts">
            <button
              type="button"
              className="btn btn-sm btn-icon btn-quiet"
              disabled={!status?.apiKeySet}
              onClick={() => (key ? setKey(null) : void revealKey())}
              data-tip={key ? T.hideKey : T.showKey}
              aria-label={key ? T.hideKey : T.showKey}
            >
              <Icon name={key ? "eyeOff" : "eye"} size={13} />
            </button>
            <button
              type="button"
              className={`btn btn-sm btn-icon btn-quiet${copied ? " is-done" : ""}`}
              disabled={!status?.apiKeySet}
              onClick={() => void copyKey()}
              data-tip={copied ? "已复制" : "复制口令"}
              aria-label="复制口令"
            >
              <Icon name={copied ? "check" : "copy"} size={13} />
            </button>
            {rotated ? null : (
              <button
                type="button"
                className={`btn btn-sm${rotate ? "" : " btn-quiet"}`}
                disabled={!status?.apiKeySet || saving}
                aria-pressed={rotate}
                onClick={() => setRotate((v) => !v)}
              >
                {rotate ? "撤回更换" : "更换"}
              </button>
            )}
          </span>
        </Opt>
      </div>
    </Modal>
  );
}
