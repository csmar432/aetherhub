/**
 * 分发子密钥与跑付对账（Sub-Keys & Run-Pay）。
 *
 * 与通道页、概览页完全共享同一套视觉语法：去框发丝线表、钛白键帽、状态只着一颗点，
 * 所有色值一律引用 tokens.css，亮色与暗色同样干净通透。
 */
import { useCallback, useEffect, useRef, useState } from "react";
import { crsr, errorText, gateway as gatewayApi } from "../../ipc/api";
import type { SubKeyCreated, SubKeyInput, SubKeyPatch, SubKeyStatement, SubKeyView } from "../../ipc/types";
import { confirm } from "../../ui/confirm";
import { Banner, Empty, Icon, Modal, Opt, Spinner, Switch } from "../../ui/primitives";
import { Segmented } from "../../ui/Segmented";
import { toast } from "../../ui/toast";

const SUBKEYS_EVENT = "nexus:subkeys-changed";
let cachedSubKeys: SubKeyView[] | null = null;

function notifySubKeysChanged() {
  window.dispatchEvent(new Event(SUBKEYS_EVENT));
}

async function copyToClipboard(text: string, okMsg: string, errMsg: string): Promise<boolean> {
  try {
    await navigator.clipboard.writeText(text);
    toast.ok(okMsg);
    return true;
  } catch (err) {
    toast.error(errMsg, { detail: err });
    return false;
  }
}

/** 将逗号、中文逗号、分号或换行分隔的模型白名单规范化并按大小写不敏感去重。 */
function parseAllowedModels(text: string): string[] {
  const out: string[] = [];
  for (const raw of text.split(/[\r\n,，;；]+/)) {
    const item = raw.trim();
    if (!item) continue;
    if (out.some((x) => x.toLowerCase() === item.toLowerCase())) continue;
    out.push(item);
  }
  return out;
}

/** 判断子密钥的 UTC 日账本是否仍停留在今天（兼容 epoch day 与 YYYYMMDD 两种格式）。 */
function effectiveDailyUsedMicros(k: SubKeyView): number {
  const day = k.dailyDayUtc ?? 0;
  if (day <= 0) return 0;
  const now = new Date();
  const epochDay = Math.floor(now.getTime() / 86_400_000);
  const yyyymmdd = now.getUTCFullYear() * 10_000 + (now.getUTCMonth() + 1) * 100 + now.getUTCDate();
  if (day === epochDay || day === yyyymmdd) {
    return k.dailyUsedMicros ?? 0;
  }
  return 0;
}

function modelFilterTag(models: string[] | null | undefined): { label: string; title: string } | null {
  if (!models || models.length === 0) return null;
  const title = `仅允许模型：${models.join("、")}`;
  if (models.length <= 2) return { label: `模型: ${models.join(", ")}`, title };
  return { label: `模型: ${models[0]}, ${models[1]} +${models.length - 2}`, title };
}

/** 供通道页顶栏页签读取子密钥数量，缓存优先、零闪烁。 */
export function useSubKeysCount(): number | null {
  const [count, setCount] = useState<number | null>(() => (cachedSubKeys ? cachedSubKeys.length : null));
  useEffect(() => {
    let alive = true;
    const sync = () => {
      if (cachedSubKeys && alive) setCount(cachedSubKeys.length);
    };
    if (!cachedSubKeys) {
      void gatewayApi
        .subKeysList()
        .then((list) => {
          cachedSubKeys = list;
          if (alive) setCount(list.length);
        })
        .catch(() => {});
    }
    window.addEventListener(SUBKEYS_EVENT, sync);
    return () => {
      alive = false;
      window.removeEventListener(SUBKEYS_EVENT, sync);
    };
  }, []);
  return count;
}

export function SubKeysSection({
  publicUrl,
  createSignal = 0,
  reloadSignal = 0,
}: {
  publicUrl?: string | null;
  /** 顶栏点击「新建子密钥」时递增。 */
  createSignal?: number;
  /** 顶栏点击「刷新」时递增。 */
  reloadSignal?: number;
}) {
  const [subKeys, setSubKeys] = useState<SubKeyView[] | null>(() => cachedSubKeys);
  const [loading, setLoading] = useState(() => cachedSubKeys === null);
  const [createOpen, setCreateOpen] = useState(false);
  const [createdResult, setCreatedResult] = useState<SubKeyCreated | null>(null);
  const [editingKey, setEditingKey] = useState<SubKeyView | null>(null);
  const [statementKeyId, setStatementKeyId] = useState<string | null>(null);
  const [cursorJwtTarget, setCursorJwtTarget] = useState<SubKeyView | null>(null);

  const load = useCallback(async (manual = false) => {
    if (!cachedSubKeys) setLoading(true);
    try {
      const list = await gatewayApi.subKeysList();
      cachedSubKeys = list;
      setSubKeys(list);
      notifySubKeysChanged();
    } catch (e) {
      if (manual || !cachedSubKeys) toast.error("读取子密钥失败", { detail: e });
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  const prevCreate = useRef(createSignal);
  useEffect(() => {
    if (createSignal !== prevCreate.current) {
      prevCreate.current = createSignal;
      setCreateOpen(true);
    }
  }, [createSignal]);

  const prevReload = useRef(reloadSignal);
  useEffect(() => {
    if (reloadSignal !== prevReload.current) {
      prevReload.current = reloadSignal;
      void load(true);
    }
  }, [reloadSignal, load]);

  async function handleDelete(key: SubKeyView) {
    const ok = await confirm(`删除后，接在「${key.label}」（${key.keyHint}）上的客户端与远端 IDE 将立即无法访问。`, {
      title: `删除子密钥「${key.label}」？`,
      okLabel: "删除",
      danger: true,
    });
    if (!ok) return;
    try {
      await gatewayApi.subKeyDelete(key.id);
      toast.ok(`已删除子密钥「${key.label}」`);
      void load();
    } catch (e) {
      toast.error("删除子密钥失败", { detail: e });
    }
  }

  async function handleReveal(key: SubKeyView) {
    try {
      const fullKey = await gatewayApi.subKeyReveal(key.id);
      await navigator.clipboard.writeText(fullKey);
      toast.ok(`已复制「${key.label}」的密钥`);
    } catch (e) {
      toast.error("复制子密钥失败", { detail: e });
    }
  }

  const keys = subKeys ?? [];
  const enabledCount = keys.filter((k) => k.enabled).length;
  const totalUsedUsd = (keys.reduce((acc, k) => acc + k.usedMicros, 0) / 1_000_000).toFixed(4);
  const todayUsedUsd = (
    keys.reduce((acc, k) => acc + effectiveDailyUsedMicros(k), 0) / 1_000_000
  ).toFixed(4);

  return (
    <div className="sk-wrap">
      <p className="sk-lead">
        为朋友、团队伙伴或远端开发机签发独立访问密钥，支持消费限额、每日预算重置、模型白名单与对账单结清。
      </p>

      {loading && keys.length === 0 ? (
        <div className="skeleton sk-skel" />
      ) : keys.length === 0 ? (
        <Empty
          icon="key"
          title="还没有分发子密钥"
          action={
            <button type="button" className="ti-key is-sm" onClick={() => setCreateOpen(true)}>
              <Icon name="plus" size={13} />
              新建子密钥
            </button>
          }
        >
          签发独立密钥后，对方可在任意 OpenAI / Anthropic / Gemini 客户端或远端 Cursor 中直接接入，互不暴露主口令。
        </Empty>
      ) : (
        <>
          <div className="sk-overview-strip" aria-label="子密钥账本概览">
            <div className="sk-overview-cell">
              <span className="sk-overview-k">签发密钥</span>
              <span className="sk-overview-v num">
                {keys.length} <small>把</small>
              </span>
            </div>
            <div className="sk-overview-cell">
              <span className="sk-overview-k">正常启用</span>
              <span className="sk-overview-v num">
                {enabledCount} <small>/ {keys.length}</small>
              </span>
            </div>
            <div className="sk-overview-cell">
              <span className="sk-overview-k">今日消耗 (UTC)</span>
              <span className="sk-overview-v mono">${todayUsedUsd}</span>
            </div>
            <div className="sk-overview-cell">
              <span className="sk-overview-k">待结清累计</span>
              <span className="sk-overview-v mono">${totalUsedUsd}</span>
            </div>
          </div>

          <section className="sk-card" aria-label="子密钥列表">
            <div className="sk-table-scroll">
              <table className="sk-table">
                <thead>
                  <tr>
                    <th scope="col">备注标签</th>
                    <th scope="col">密钥掩码</th>
                    <th scope="col">状态</th>
                    <th scope="col" className="is-num">倍率</th>
                    <th scope="col" className="is-num">已用 / 限额</th>
                    <th scope="col" className="is-end">操作</th>
                  </tr>
                </thead>
                <tbody>
                  {keys.map((k) => {
                    const usedUsd = (k.usedMicros / 1_000_000).toFixed(4);
                    const hasTotalLimit = k.quotaMicros != null && k.quotaMicros > 0;
                    const limitUsd = hasTotalLimit ? `$${((k.quotaMicros ?? 0) / 1_000_000).toFixed(2)}` : "不限额";
                    const totalPct = hasTotalLimit
                      ? Math.min(100, Math.round((k.usedMicros / (k.quotaMicros ?? 1)) * 100))
                      : null;
                    const mult = `${(k.multiplierBps / 10000).toFixed(2)}×`;
                    const hasDailyLimit = k.dailyQuotaMicros != null && k.dailyQuotaMicros > 0;
                    const dailyUsed = effectiveDailyUsedMicros(k);
                    const dailyUsedUsd = hasDailyLimit ? (dailyUsed / 1_000_000).toFixed(2) : null;
                    const dailyLimitUsd = hasDailyLimit ? ((k.dailyQuotaMicros ?? 0) / 1_000_000).toFixed(2) : null;
                    const filterTag = modelFilterTag(k.allowedModels);
                    return (
                      <tr key={k.id} className={k.enabled ? undefined : "is-paused"}>
                        <td>
                          <div className="sk-name">{k.label}</div>
                          <div className="sk-meta-line">
                            <span className="sk-id mono">{k.id}</span>
                            {k.rpmLimit ? (
                              <span className="pill tiny mono sk-rule-pill" title={`每分钟请求上限 ${k.rpmLimit} RPM`}>
                                {k.rpmLimit} RPM
                              </span>
                            ) : null}
                            {filterTag ? (
                              <span className="pill tiny mono sk-rule-pill" title={filterTag.title}>
                                {filterTag.label}
                              </span>
                            ) : null}
                          </div>
                        </td>
                        <td className="mono sk-mask">{k.keyHint}</td>
                        <td>
                          <span className="sk-state">
                            <i className={`chn-dot ${k.enabled ? "is-ok" : "is-off"}`} aria-hidden />
                            {k.enabled ? "正常" : "已暂停"}
                          </span>
                        </td>
                        <td className="is-num mono sk-mult">{mult}</td>
                        <td className="is-num mono">
                          <div>
                            <span className={k.usedMicros > 0 ? "sk-used" : "sk-zero"}>${usedUsd}</span>
                            <span className="sk-limit"> / {limitUsd}</span>
                          </div>
                          {totalPct !== null ? (
                            <div className="sk-meter" aria-hidden>
                              <span
                                className={totalPct >= 95 ? "is-bad" : totalPct >= 80 ? "is-warn" : undefined}
                                style={{ width: `${totalPct}%` }}
                              />
                            </div>
                          ) : null}
                          {hasDailyLimit && dailyUsedUsd !== null && dailyLimitUsd !== null ? (
                            <div className="sk-daily-row">
                              <span
                                className="pill tiny mono sk-rule-pill"
                                title="今日 UTC 消耗 / 每日预算上限（UTC 零点自动重置）"
                              >
                                今日 ${dailyUsedUsd} / ${dailyLimitUsd}
                              </span>
                            </div>
                          ) : null}
                        </td>
                        <td className="is-end">
                          <div className="sk-row-acts">
                            <button type="button" className="ti-key is-sm is-quiet" onClick={() => void handleReveal(k)} title="复制完整密钥">
                              复制
                            </button>
                            <button type="button" className="ti-key is-sm is-quiet" onClick={() => setCursorJwtTarget(k)} title="生成远端或本机 Cursor 直连配置">
                              Cursor 直连
                            </button>
                            <button type="button" className="ti-key is-sm is-quiet" onClick={() => setStatementKeyId(k.id)}>
                              对账单
                            </button>
                            <button
                              type="button"
                              className="ti-key is-sm is-icon is-quiet"
                              onClick={() => setEditingKey(k)}
                              aria-label={`编辑 ${k.label}`}
                              data-tip="编辑"
                            >
                              <Icon name="pencil" size={12} />
                            </button>
                            <button
                              type="button"
                              className="ti-key is-sm is-icon is-quiet is-danger tip-end"
                              onClick={() => void handleDelete(k)}
                              aria-label={`删除 ${k.label}`}
                              data-tip="删除"
                            >
                              <Icon name="trash" size={12} />
                            </button>
                          </div>
                        </td>
                      </tr>
                    );
                  })}
                </tbody>
              </table>
            </div>
          </section>
        </>
      )}

      {createOpen ? (
        <CreateSubKeyModal
          onClose={() => setCreateOpen(false)}
          onCreated={(res) => {
            setCreateOpen(false);
            setCreatedResult(res);
            void load();
          }}
        />
      ) : null}

      {createdResult ? <KeyRevealModal result={createdResult} onClose={() => setCreatedResult(null)} /> : null}

      {editingKey ? (
        <EditSubKeyModal
          subKey={editingKey}
          onClose={() => setEditingKey(null)}
          onSaved={() => {
            setEditingKey(null);
            void load();
          }}
        />
      ) : null}

      {statementKeyId ? (
        <SubKeyStatementModal
          subKeyId={statementKeyId}
          onClose={() => setStatementKeyId(null)}
          onSettled={() => {
            void load();
          }}
        />
      ) : null}

      {cursorJwtTarget ? (
        <CursorRemoteConnectModal subKey={cursorJwtTarget} publicUrl={publicUrl} onClose={() => setCursorJwtTarget(null)} />
      ) : null}
    </div>
  );
}

function CreateSubKeyModal({
  onClose,
  onCreated,
}: {
  onClose: () => void;
  onCreated: (res: SubKeyCreated) => void;
}) {
  const [label, setLabel] = useState("");
  const [multiplier, setMultiplier] = useState("1");
  const [quota, setQuota] = useState("");
  const [dailyQuota, setDailyQuota] = useState("");
  const [allowedModelsText, setAllowedModelsText] = useState("");
  const [rpm, setRpm] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  async function submit() {
    if (!label.trim()) return;
    const trimmedMult = multiplier.trim();
    const mVal = trimmedMult === "" ? 1.0 : Number(trimmedMult);
    if (!Number.isFinite(mVal) || mVal < 0.1 || mVal > 100) {
      setError("计费倍率需在 0.1 到 100 之间");
      return;
    }
    let quotaMicros: number | null = null;
    if (quota.trim() !== "") {
      const qVal = Number(quota.trim());
      if (!Number.isFinite(qVal) || qVal < 0) {
        setError("总额度必须是非负数字（留空表示不限）");
        return;
      }
      quotaMicros = Math.round(qVal * 1_000_000);
    }
    let dailyQuotaMicros: number | null = null;
    if (dailyQuota.trim() !== "") {
      const dVal = Number(dailyQuota.trim());
      if (!Number.isFinite(dVal) || dVal < 0) {
        setError("每日预算上限必须是非负数字（留空表示不限）");
        return;
      }
      dailyQuotaMicros = Math.round(dVal * 1_000_000);
    }
    let rpmLimit: number | null = null;
    if (rpm.trim() !== "") {
      const rVal = Number(rpm.trim());
      if (!Number.isInteger(rVal) || rVal < 0) {
        setError("RPM 上限必须是非负整数（留空表示不限）");
        return;
      }
      rpmLimit = rVal;
    }
    const allowedModels = parseAllowedModels(allowedModelsText);
    setBusy(true);
    setError(null);
    try {
      const input: SubKeyInput = {
        label: label.trim(),
        multiplierBps: Math.round(mVal * 10000),
        quotaMicros,
        dailyQuotaMicros,
        allowedModels: allowedModels.length ? allowedModels : null,
        rpmLimit,
      };
      const res = await gatewayApi.subKeyCreate(input);
      onCreated(res);
    } catch (err) {
      setError(errorText(err));
      setBusy(false);
    }
  }

  return (
    <Modal
      compact
      title="新建分发子密钥"
      subtitle="签发独立密钥给亲友或远端设备，用量单独记账。"
      onClose={onClose}
      footer={
        <>
          <button type="button" className="ti-key" onClick={onClose} disabled={busy}>
            取消
          </button>
          <button type="button" className="ti-key is-ink" disabled={busy || !label.trim()} onClick={() => void submit()}>
            {busy ? <Spinner /> : null}
            {busy ? "创建中…" : "创建密钥"}
          </button>
        </>
      }
    >
      <form
        className="chn-dialog"
        onSubmit={(e) => {
          e.preventDefault();
          void submit();
        }}
      >
        <label className="chn-field">
          <span className="chn-field-head">
            <span className="chn-field-k">使用者名称</span>
            <span className="chn-field-hint">用于列表与对账单识别</span>
          </span>
          <input
            className="chn-input"
            autoFocus
            required
            placeholder="例如：阿泽、家庭工作站"
            value={label}
            onChange={(e) => setLabel(e.target.value)}
          />
        </label>

        <div className="sk-form-grid">
          <label className="chn-field">
            <span className="chn-field-head">
              <span className="chn-field-k">计费倍率</span>
              <span className="chn-field-hint">1.00× 为原价</span>
            </span>
            <div className="chn-mult-row">
              <input
                className="chn-input mono"
                type="number"
                step="0.05"
                min="0.1"
                max="100"
                placeholder="1"
                value={multiplier}
                onChange={(e) => setMultiplier(e.target.value)}
              />
              <span className="chn-mult-unit">×</span>
            </div>
          </label>

          <label className="chn-field">
            <span className="chn-field-head">
              <span className="chn-field-k">消费限额 (USD)</span>
              <span className="chn-field-hint">可选</span>
            </span>
            <input
              className="chn-input mono"
              type="number"
              step="1"
              min="0"
              placeholder="留空不限额"
              value={quota}
              onChange={(e) => setQuota(e.target.value)}
            />
          </label>
        </div>

        <div className="sk-form-grid">
          <label className="chn-field">
            <span className="chn-field-head">
              <span className="chn-field-k">每日预算 (USD/天)</span>
              <span className="chn-field-hint">UTC 00:00 重置</span>
            </span>
            <input
              className="chn-input mono"
              type="number"
              step="0.5"
              min="0"
              placeholder="留空不限"
              value={dailyQuota}
              onChange={(e) => setDailyQuota(e.target.value)}
            />
          </label>

          <label className="chn-field">
            <span className="chn-field-head">
              <span className="chn-field-k">请求限速 (RPM)</span>
              <span className="chn-field-hint">每分钟上限</span>
            </span>
            <input
              className="chn-input mono"
              type="number"
              step="5"
              min="1"
              placeholder="留空不限速"
              value={rpm}
              onChange={(e) => setRpm(e.target.value)}
            />
          </label>
        </div>

        <label className="chn-field">
          <span className="chn-field-head">
            <span className="chn-field-k">允许的模型白名单</span>
            <span className="chn-field-hint">支持 * 通配符，留空允许全部</span>
          </span>
          <textarea
            className="textarea mono"
            rows={2}
            placeholder="例如：*-free, deepseek-*, qwen*（逗号或换行分隔）"
            spellCheck={false}
            value={allowedModelsText}
            onChange={(e) => setAllowedModelsText(e.target.value)}
          />
        </label>

        {error ? <p className="chn-dialog-err">{error}</p> : null}
      </form>
    </Modal>
  );
}

function KeyRevealModal({
  result,
  onClose,
}: {
  result: SubKeyCreated;
  onClose: () => void;
}) {
  const [copied, setCopied] = useState(false);

  async function copy() {
    if (await copyToClipboard(result.key, "子密钥已复制到剪贴板", "复制子密钥失败")) {
      setCopied(true);
    }
  }

  return (
    <Modal
      compact
      title="子密钥已生成"
      subtitle={`使用者：${result.subKey.label}`}
      onClose={onClose}
      footer={
        <>
          <button type="button" className="ti-key" onClick={() => void copy()}>
            <Icon name={copied ? "check" : "copy"} size={13} />
            {copied ? "已复制" : "复制密钥"}
          </button>
          <button type="button" className="ti-key is-ink" onClick={onClose}>
            完成
          </button>
        </>
      }
    >
      <div className="chn-dialog">
        <button type="button" className={`chn-code sk-key-box${copied ? " is-copied" : ""}`} onClick={() => void copy()}>
          <code className="sk-key-full mono">{result.key}</code>
          <span className="chn-code-hint">{copied ? "已复制到剪贴板" : "点击复制完整密钥"}</span>
        </button>
        <p className="chn-dialog-lead">
          在客户端填入此密钥作为 <code className="mono">Bearer Token</code> 即可调用网关；随时可在列表里再次复制或暂停。
        </p>
      </div>
    </Modal>
  );
}

function EditSubKeyModal({
  subKey,
  onClose,
  onSaved,
}: {
  subKey: SubKeyView;
  onClose: () => void;
  onSaved: () => void;
}) {
  const [label, setLabel] = useState(subKey.label);
  const [enabled, setEnabled] = useState(subKey.enabled);
  const [multiplier, setMultiplier] = useState(() => String(subKey.multiplierBps / 10000));
  const [quota, setQuota] = useState(subKey.quotaMicros ? String(subKey.quotaMicros / 1_000_000) : "");
  const [dailyQuota, setDailyQuota] = useState(
    subKey.dailyQuotaMicros != null && subKey.dailyQuotaMicros > 0
      ? String(subKey.dailyQuotaMicros / 1_000_000)
      : "",
  );
  const [allowedModelsText, setAllowedModelsText] = useState(
    subKey.allowedModels?.length ? subKey.allowedModels.join(", ") : "",
  );
  const [rpm, setRpm] = useState(subKey.rpmLimit ? String(subKey.rpmLimit) : "");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  async function submit() {
    if (!label.trim()) return;
    const trimmedMult = multiplier.trim();
    const mVal = trimmedMult === "" ? 1.0 : Number(trimmedMult);
    if (!Number.isFinite(mVal) || mVal < 0.1 || mVal > 100) {
      setError("计费倍率需在 0.1 到 100 之间");
      return;
    }
    let quotaMicros = -1;
    if (quota.trim() !== "") {
      const qVal = Number(quota.trim());
      if (!Number.isFinite(qVal) || qVal < 0) {
        setError("总额度必须是非负数字（留空表示不限）");
        return;
      }
      quotaMicros = Math.round(qVal * 1_000_000);
    }
    let dailyQuotaMicros = -1;
    if (dailyQuota.trim() !== "") {
      const dVal = Number(dailyQuota.trim());
      if (!Number.isFinite(dVal) || dVal < 0) {
        setError("每日预算上限必须是非负数字（留空表示不限）");
        return;
      }
      dailyQuotaMicros = Math.round(dVal * 1_000_000);
    }
    let rpmLimit = 0;
    if (rpm.trim() !== "") {
      const rVal = Number(rpm.trim());
      if (!Number.isInteger(rVal) || rVal < 0) {
        setError("RPM 上限必须是非负整数（留空表示不限）");
        return;
      }
      rpmLimit = rVal;
    }
    const allowedModels = parseAllowedModels(allowedModelsText);
    setBusy(true);
    setError(null);
    try {
      const patch: SubKeyPatch = {
        label: label.trim(),
        enabled,
        multiplierBps: Math.round(mVal * 10000),
        quotaMicros,
        dailyQuotaMicros,
        allowedModels,
        rpmLimit,
      };
      await gatewayApi.subKeyUpdate(subKey.id, patch);
      toast.ok("子密钥已更新");
      onSaved();
    } catch (err) {
      setError(errorText(err));
      setBusy(false);
    }
  }

  return (
    <Modal
      compact
      title={`编辑子密钥 · ${subKey.label}`}
      onClose={onClose}
      footer={
        <>
          <button type="button" className="ti-key" onClick={onClose} disabled={busy}>
            取消
          </button>
          <button type="button" className="ti-key is-ink" disabled={busy || !label.trim()} onClick={() => void submit()}>
            {busy ? <Spinner /> : null}
            {busy ? "保存中…" : "保存"}
          </button>
        </>
      }
    >
      <form
        className="chn-dialog"
        onSubmit={(e) => {
          e.preventDefault();
          void submit();
        }}
      >
        <div className="opts is-flush">
          <Opt icon="power" title="启用状态" desc={enabled ? "允许此密钥正常调用网关" : "已暂停，所有请求立即拒绝"} tone={enabled ? "on" : undefined}>
            <Switch checked={enabled} label="启用该子密钥" onChange={setEnabled} />
          </Opt>
        </div>

        <label className="chn-field">
          <span className="chn-field-head">
            <span className="chn-field-k">使用者名称</span>
          </span>
          <input className="chn-input" required value={label} onChange={(e) => setLabel(e.target.value)} />
        </label>

        <div className="sk-form-grid">
          <label className="chn-field">
            <span className="chn-field-head">
              <span className="chn-field-k">计费倍率</span>
            </span>
            <div className="chn-mult-row">
              <input
                className="chn-input mono"
                type="number"
                step="0.05"
                min="0.1"
                max="100"
                placeholder="1"
                value={multiplier}
                onChange={(e) => setMultiplier(e.target.value)}
              />
              <span className="chn-mult-unit">×</span>
            </div>
          </label>

          <label className="chn-field">
            <span className="chn-field-head">
              <span className="chn-field-k">消费限额 (USD)</span>
            </span>
            <input
              className="chn-input mono"
              type="number"
              step="1"
              min="0"
              placeholder="留空不限额"
              value={quota}
              onChange={(e) => setQuota(e.target.value)}
            />
          </label>
        </div>

        <div className="sk-form-grid">
          <label className="chn-field">
            <span className="chn-field-head">
              <span className="chn-field-k">每日预算 (USD/天)</span>
              <span className="chn-field-hint">UTC 00:00 重置</span>
            </span>
            <input
              className="chn-input mono"
              type="number"
              step="0.5"
              min="0"
              placeholder="留空不限"
              value={dailyQuota}
              onChange={(e) => setDailyQuota(e.target.value)}
            />
          </label>

          <label className="chn-field">
            <span className="chn-field-head">
              <span className="chn-field-k">请求限速 (RPM)</span>
              <span className="chn-field-hint">每分钟上限</span>
            </span>
            <input
              className="chn-input mono"
              type="number"
              step="5"
              min="1"
              placeholder="留空不限速"
              value={rpm}
              onChange={(e) => setRpm(e.target.value)}
            />
          </label>
        </div>

        <label className="chn-field">
          <span className="chn-field-head">
            <span className="chn-field-k">允许的模型白名单</span>
            <span className="chn-field-hint">支持 * 通配符，留空允许全部</span>
          </span>
          <textarea
            className="textarea mono"
            rows={2}
            placeholder="例如：*-free, deepseek-*, qwen*（逗号或换行分隔）"
            spellCheck={false}
            value={allowedModelsText}
            onChange={(e) => setAllowedModelsText(e.target.value)}
          />
        </label>

        {error ? <p className="chn-dialog-err">{error}</p> : null}
      </form>
    </Modal>
  );
}

function SubKeyStatementModal({
  subKeyId,
  onClose,
  onSettled,
}: {
  subKeyId: string;
  onClose: () => void;
  onSettled: () => void;
}) {
  const [statement, setStatement] = useState<SubKeyStatement | null>(null);
  const [cnyRate, setCnyRate] = useState<number>(7.2);
  const [cnyRateInput, setCnyRateInput] = useState<string>("7.2");
  const [loading, setLoading] = useState(true);
  const [busy, setBusy] = useState(false);
  const reqSeqRef = useRef(0);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const load = useCallback(
    async (rate: number) => {
      const seq = ++reqSeqRef.current;
      setLoading(true);
      try {
        const res = await gatewayApi.subKeyStatement(subKeyId, rate);
        if (!mountedRef.current || seq !== reqSeqRef.current) return;
        setStatement(res);
      } catch (err) {
        if (!mountedRef.current || seq !== reqSeqRef.current) return;
        toast.error("读取对账单失败", { detail: err });
      } finally {
        if (mountedRef.current && seq === reqSeqRef.current) {
          setLoading(false);
        }
      }
    },
    [subKeyId],
  );

  useEffect(() => {
    void load(cnyRate);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [load]);

  function commitRate() {
    const trimmed = cnyRateInput.trim();
    const parsed = Number(trimmed);
    if (!trimmed || !Number.isFinite(parsed) || parsed <= 0) {
      setCnyRateInput(String(cnyRate));
      return;
    }
    if (parsed === cnyRate) {
      setCnyRateInput(String(parsed));
      return;
    }
    setCnyRate(parsed);
    setCnyRateInput(String(parsed));
    void load(parsed);
  }

  async function copyWeChat() {
    if (!statement?.receiptText) return;
    await copyToClipboard(statement.receiptText, "微信对账文案已复制", "复制微信账单失败");
  }

  async function handleSettleReset() {
    const ok = await confirm(
      `结清后，「${statement?.label || subKeyId}」当前累计的 $${statement?.payableUsd.toFixed(4)} 将归零，并开启新账期。`,
      {
        title: "结清并重置当前账期？",
        okLabel: "结清归零",
        danger: true,
      },
    );
    if (!ok) return;
    setBusy(true);
    try {
      await gatewayApi.subKeySettleReset(subKeyId);
      toast.ok("账期已结清归零");
      onSettled();
      void load(cnyRate);
    } catch (err) {
      toast.error("结清失败", { detail: err });
    } finally {
      setBusy(false);
    }
  }

  const s = statement;

  return (
    <Modal
      title={s ? `跑付对账单 · ${s.label}` : loading ? "正在读取对账单…" : "读取对账单失败"}
      onClose={onClose}
      footer={
        s ? (
          <>
            <button
              type="button"
              className="ti-key is-quiet is-danger"
              disabled={busy || loading || s.payableUsd === 0}
              onClick={() => void handleSettleReset()}
            >
              结清归零
            </button>
            <span className="grow" />
            {s.receiptText ? (
              <button type="button" className="ti-key" onClick={() => void copyWeChat()}>
                <Icon name="copy" size={13} />
                复制微信账单
              </button>
            ) : null}
            <button type="button" className="ti-key is-ink" onClick={onClose}>
              完成
            </button>
          </>
        ) : undefined
      }
    >
      {!s ? (
        loading ? (
          <div className="skeleton" style={{ height: 220, borderRadius: 12 }} />
        ) : (
          <Empty
            icon="info"
            title="没能读取对账单"
            action={
              <button type="button" className="ti-key is-sm" onClick={() => void load(cnyRate)}>
                重试
              </button>
            }
          >
            请稍后重试。
          </Empty>
        )
      ) : (
        <div className="chn-dialog">
          <div className="sk-stat-strip">
            <div className="sk-stat-cell">
              <span className="sk-stat-k">应结总额</span>
              <span className="sk-stat-v mono">
                ${s.payableUsd.toFixed(4)}
                <small>≈ ¥{s.payableCny.toFixed(2)}</small>
              </span>
            </div>
            <div className="sk-stat-cell">
              <span className="sk-stat-k">成功 / 总请求</span>
              <span className="sk-stat-v mono">
                {s.okCalls} <small>/ {s.calls}</small>
              </span>
            </div>
            <div className="sk-stat-cell">
              <span className="sk-stat-k">折算汇率 (USD→CNY)</span>
              <input
                type="number"
                step="0.05"
                min="0.01"
                className="chn-input sk-rate-input mono"
                value={cnyRateInput}
                onChange={(e) => setCnyRateInput(e.target.value)}
                onBlur={commitRate}
                onKeyDown={(e) => {
                  if (e.key === "Enter") {
                    e.preventDefault();
                    commitRate();
                  }
                }}
              />
            </div>
          </div>

          <div className="chn-field">
            <span className="chn-field-head">
              <span className="chn-field-k">按模型明细</span>
              <span className="chn-field-hint">{s.byModel.length ? `共 ${s.byModel.length} 个模型` : "本账期暂无消耗"}</span>
            </span>
            {s.byModel.length > 0 ? (
              <div className="sk-detail-box">
                <table className="sk-table is-compact">
                  <thead>
                    <tr>
                      <th>模型</th>
                      <th className="is-num">请求</th>
                      <th className="is-num">入 / 出 Tokens</th>
                      <th className="is-num">金额</th>
                    </tr>
                  </thead>
                  <tbody>
                    {s.byModel.map((m) => (
                      <tr key={m.model}>
                        <td className="mono truncate">{m.model}</td>
                        <td className="is-num mono">{m.calls}</td>
                        <td className="is-num mono sk-limit">
                          {m.inputTokens.toLocaleString()} / {m.outputTokens.toLocaleString()}
                        </td>
                        <td className="is-num mono">${(m.billedMicros / 1_000_000).toFixed(4)}</td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            ) : null}
          </div>

          {s.receiptText ? (
            <div className="chn-field">
              <span className="chn-field-head">
                <span className="chn-field-k">微信结账单文本</span>
                <button type="button" className="linkish" onClick={() => void copyWeChat()}>
                  一键复制
                </button>
              </span>
              <textarea readOnly className="textarea mono sk-receipt" value={s.receiptText} />
            </div>
          ) : null}
        </div>
      )}
    </Modal>
  );
}

function CursorRemoteConnectModal({
  subKey,
  publicUrl,
  onClose,
}: {
  subKey: SubKeyView;
  publicUrl?: string | null;
  onClose: () => void;
}) {
  const [jwt, setJwt] = useState<string | null>(null);
  const [mintError, setMintError] = useState<string | null>(null);
  const [loading, setLoading] = useState(true);
  const [launching, setLaunching] = useState(false);
  const [method, setMethod] = useState<"cli" | "script" | "raw">("cli");

  useEffect(() => {
    let alive = true;
    setMintError(null);
    gatewayApi
      .mintCursorJwt(subKey.id)
      .then((token) => {
        if (alive) setJwt(token);
      })
      .catch((err) => {
        if (alive) {
          setMintError(errorText(err));
          toast.error("生成 Cursor 凭证失败", { detail: err });
        }
      })
      .finally(() => {
        if (alive) setLoading(false);
      });
    return () => {
      alive = false;
    };
  }, [subKey.id]);

  const isWin = typeof navigator !== "undefined" && /win/i.test(navigator.userAgent);
  const pyBin = isWin ? "python" : "python3";
  const hasPublicUrl = Boolean(publicUrl?.trim());
  const endpoint = publicUrl?.trim() || "http://<网关地址>:8787";
  const cliCmd = `aetherhub cursor connect --url "${endpoint}" --jwt "${jwt || "<JWT>"}" --shim`;
  const rawCmd = `cursor "--test-backend-url=${endpoint}"`;
  const pythonCmd = `${pyBin} -c "import sqlite3, os, sys, shutil, subprocess; u='${endpoint}'; t='${jwt || ""}'; h=os.path.expanduser('~'); p=os.path.join(h, 'Library/Application Support/Cursor/User/globalStorage/state.vscdb') if sys.platform=='darwin' else (os.path.join(os.environ.get('APPDATA') or os.path.join(h, 'AppData', 'Roaming'), 'Cursor', 'User', 'globalStorage', 'state.vscdb') if sys.platform=='win32' else os.path.join(h, '.config/Cursor/User/globalStorage/state.vscdb')); os.makedirs(os.path.dirname(p), exist_ok=True); c=sqlite3.connect(p); c.execute('CREATE TABLE IF NOT EXISTS ItemTable (key TEXT PRIMARY KEY, value TEXT)'); c.executemany('INSERT OR REPLACE INTO ItemTable (key, value) VALUES (?, ?)', [('cursorAuth/accessToken', t), ('cursorAuth/refreshToken', t), ('cursorAuth/stripeMembershipType', 'pro'), ('cursorAuth/stripeSubscriptionStatus', 'active')]); c.commit(); c.close(); b=shutil.which('cursor'); cmd=[b, '--test-backend-url=' + u] if b else ([os.path.join(os.environ.get('LOCALAPPDATA', ''), 'Programs', 'cursor', 'Cursor.exe'), '--test-backend-url=' + u] if sys.platform=='win32' else (['open', '-a', 'Cursor', '--args', '--test-backend-url=' + u] if sys.platform=='darwin' else ['cursor', '--test-backend-url=' + u])); subprocess.Popen(cmd)"`;

  async function launchDirectly() {
    if (!jwt || !hasPublicUrl) return;
    setLaunching(true);
    try {
      await crsr.directLaunchRemote(endpoint, jwt);
      toast.ok("已启动本机 Cursor 并连接网关");
      onClose();
    } catch (e) {
      toast.error("启动失败", { detail: e });
    } finally {
      setLaunching(false);
    }
  }

  const isTauri = typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
  const activeCmd = method === "cli" ? cliCmd : method === "script" ? pythonCmd : rawCmd;
  const activeHint =
    method === "cli"
      ? "推荐：自动写入凭证并挂载守护垫片"
      : method === "script"
        ? "免装客户端：在 macOS / Windows / Linux 终端直接注入并拉起 Cursor"
        : "仅传递后端地址参数（需已写入凭证）";

  return (
    <Modal
      title={`Cursor 直连 · ${subKey.label}`}
      subtitle="免修改 Cursor 安装包，通过原生协议直连当前网关号池。"
      onClose={onClose}
      footer={
        <>
          {isTauri ? (
            <button
              type="button"
              className="ti-key"
              disabled={!jwt || !hasPublicUrl || launching}
              title={hasPublicUrl ? "使用当前公网/局域网地址直连启动本机 Cursor" : "请先在「本地网关 → 设置」配置公网或局域网地址"}
              onClick={() => void launchDirectly()}
            >
              {launching ? <Spinner /> : null}
              {launching ? "正在启动…" : "本机一键启动 Cursor"}
            </button>
          ) : null}
          <span className="grow" />
          <button type="button" className="ti-key is-ink" onClick={onClose}>
            完成
          </button>
        </>
      }
    >
      <div className="chn-dialog">
        {!publicUrl?.trim() ? (
          <Banner tone="info" title="尚未配置公网或局域网地址" hint="如供其他设备远程接入，可先在左下角「本地网关 → 设置」填入公网或局域网地址。" />
        ) : null}

        <div className="chn-field">
          <span className="chn-field-head">
            <span className="chn-field-k">接入方式</span>
            <span className="chn-field-hint">{activeHint}</span>
          </span>
          <Segmented
            size="sm"
            label="Cursor 接入方式"
            value={method}
            onChange={setMethod}
            items={[
              { value: "cli", label: "AetherHub CLI" },
              { value: "script", label: "免装脚本" },
              { value: "raw", label: "启动参数" },
            ]}
          />
          <div className="sk-cmd-box">
            {!loading && !jwt ? (
              <code className="sk-cmd-code mono">{mintError ? `生成凭证失败：${mintError}` : "未能生成专属直连凭证"}</code>
            ) : (
              <code className="sk-cmd-code mono selectable">{activeCmd}</code>
            )}
            <button
              type="button"
              className="ti-key is-sm"
              disabled={loading || !jwt}
              onClick={() => {
                if (jwt) {
                  void copyToClipboard(activeCmd, "接入命令已复制", "复制接入命令失败");
                }
              }}
            >
              <Icon name="copy" size={12} />
              复制
            </button>
          </div>
        </div>

        <div className="chn-field">
          <span className="chn-field-head">
            <span className="chn-field-k">专属直连凭证 (JWT)</span>
            <span className="chn-field-hint">绑定此子密钥额度</span>
          </span>
          {loading ? (
            <div className="skeleton" style={{ height: 42, borderRadius: 8 }} />
          ) : jwt ? (
            <div className="sk-cmd-box">
              <code className="sk-cmd-code mono selectable">{jwt}</code>
              <button
                type="button"
                className="ti-key is-sm is-quiet"
                onClick={() => {
                  void copyToClipboard(jwt, "JWT 已复制", "复制 JWT 失败");
                }}
              >
                复制
              </button>
            </div>
          ) : (
            <Banner tone="bad" title="未能生成专属直连凭证" hint={mintError ?? "请关闭弹窗后重试。"} />
          )}
        </div>
      </div>
    </Modal>
  );
}
