import { useCallback, useEffect, useMemo, useState } from "react";
import {
  accounts as accountsApi,
  antigravity as antigravityApi,
  chatgpt as chatgptApi,
  claude as claudeApi,
  errorText,
  gateway as gatewayApi,
  keyProviders as keyProvidersApi,
  kiro as kiroApi,
} from "../../ipc/api";
import type {
  Account,
  AccountProxyBinding,
  AutoAssignMode,
  ChatGptAccount,
  DeviceAccount,
  ExitIpProbe,
  KeyProvider,
  ModelRoutingRow,
  ProxyNode,
  RoutingPolicy,
} from "../../ipc/types";
import { gatewayChanged } from "../../relay/gatewayBus";
import { toast } from "../../ui/toast";

const DEFAULT_POLICY: RoutingPolicy = {
  unifiedBareRouting: true,
  crossChannelFailover: true,
  sessionAffinity: true,
  channelOrder: [],
  modelPriorities: {},
  accountMachinePins: {},
  modelAliases: { hy3: "hy4flash-free", "hy4-preview-f": "hy4flash-free" },
};

const COST_EFFECTIVE_PRESETS = [
  { id: "deepseek", label: "DeepSeek 官方", hint: "deepseek-chat / deepseek-reasoner" },
  { id: "siliconflow", label: "硅基流动 SiliconFlow", hint: "DeepSeek-R1 / V3 / Qwen3（国内直连低价）" },
  { id: "openrouter", label: "OpenRouter", hint: "聚合 Claude / GPT / Gemini / DeepSeek" },
  { id: "zhipu", label: "智谱 BigModel (GLM)", hint: "glm-4.5 / glm-4-plus / glm-4-flash" },
  { id: "bailian", label: "阿里云百炼 (Qwen)", hint: "qwen3-coder-plus / qwen-max / deepseek-r1" },
  { id: "ark", label: "火山方舟 (豆包 API)", hint: "doubao-seed-2.0-pro / deepseek-r1" },
  { id: "moonshot", label: "Kimi / Moonshot", hint: "kimi-k2-0905-preview / moonshot-v1-128k" },
] as const;

type PoolTab = "grokbot" | "antigravity" | "chatgpt" | "workbuddy" | "doubao" | "presets";

function randomHex64(): string {
  const arr = new Uint8Array(32);
  crypto.getRandomValues(arr);
  return Array.from(arr, (b) => b.toString(16).padStart(2, "0")).join("");
}

/**
 * 1. 模型优先级面板：按「单模型 → 首选渠道 + 替补 1 / 替补 2」直观配置。
 */
export function RoutingPriorityPanel() {
  const [policy, setPolicy] = useState<RoutingPolicy>(DEFAULT_POLICY);
  const [rows, setRows] = useState<ModelRoutingRow[]>([]);
  const [loading, setLoading] = useState(true);
  const [saving, setSaving] = useState(false);
  const [onlyMulti, setOnlyMulti] = useState(false);
  const [search, setSearch] = useState("");
  const [selectedModel, setSelectedModel] = useState<string>("");

  const load = useCallback(async () => {
    setLoading(true);
    try {
      const [p, m] = await Promise.all([
        gatewayApi.getRoutingPolicy(),
        gatewayApi.modelRoutingMatrix(),
      ]);
      setPolicy({ ...DEFAULT_POLICY, ...p });
      setRows(m);
      setSelectedModel((prev) =>
        prev && m.some((r) => r.model === prev) ? prev : (m[0]?.model ?? ""),
      );
    } catch (e) {
      toast.error("加载模型路由优先级失败", { detail: errorText(e) });
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  async function savePolicy(next: RoutingPolicy, okMsg?: string) {
    setSaving(true);
    try {
      const saved = await gatewayApi.setRoutingPolicy(next);
      setPolicy({ ...DEFAULT_POLICY, ...saved });
      const matrix = await gatewayApi.modelRoutingMatrix();
      setRows(matrix);
      gatewayChanged();
      if (okMsg) toast.ok(okMsg);
    } catch (e) {
      toast.error("保存路由优先级失败", { detail: errorText(e) });
    } finally {
      setSaving(false);
    }
  }

  /** 按「首选 / 替补1 / 替补2」槽位设置该模型的渠道顺序。 */
  function updateSlot(row: ModelRoutingRow, slotIndex: number, chosenChannelId: string) {
    const key = row.model.toLowerCase();
    const currentOrder = row.channels.map((c) => c.channelId);
    const nextOrder = [...currentOrder];
    if (!chosenChannelId) {
      // 清空该替补槽位 → 仅保留该槽位之前的顺序，把其余放到末尾
      const trimmed = nextOrder.slice(0, Math.max(1, slotIndex));
      void savePolicy(
        {
          ...policy,
          modelPriorities: { ...policy.modelPriorities, [key]: trimmed },
        },
        `已更新 ${row.model} 的首选与替补顺序`,
      );
      return;
    }
    const existingIdx = nextOrder.indexOf(chosenChannelId);
    if (existingIdx !== -1) {
      nextOrder.splice(existingIdx, 1);
    }
    nextOrder.splice(Math.min(slotIndex, nextOrder.length), 0, chosenChannelId);
    void savePolicy(
      {
        ...policy,
        modelPriorities: { ...policy.modelPriorities, [key]: nextOrder },
      },
      `已更新 ${row.model}：${slotIndex === 0 ? "首选" : `替补 ${slotIndex}`} → ${chosenChannelId}`,
    );
  }

  function resetModelOverride(model: string) {
    const key = model.toLowerCase();
    const rest = { ...policy.modelPriorities };
    delete rest[key];
    void savePolicy(
      { ...policy, modelPriorities: rest },
      `已恢复 ${model} 默认渠道顺序`,
    );
  }

  const filtered = useMemo(() => {
    const q = search.trim().toLowerCase();
    return rows.filter((r) => {
      if (onlyMulti && !r.multiSource) return false;
      if (!q) return true;
      return (
        r.model.toLowerCase().includes(q) ||
        r.channels.some(
          (c) =>
            c.channelId.toLowerCase().includes(q) ||
            c.label.toLowerCase().includes(q),
        )
      );
    });
  }, [rows, onlyMulti, search]);

  const activeRow =
    filtered.find((r) => r.model === selectedModel) ?? filtered[0] ?? null;

  const multiCount = useMemo(
    () => rows.filter((r) => r.multiSource).length,
    [rows],
  );

  return (
    <div style={{ display: "flex", flexDirection: "column", gap: 14, minWidth: 0 }}>
      <div className="card" style={{ padding: 14, display: "flex", flexDirection: "column", gap: 10 }}>
        <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center", flexWrap: "wrap", gap: 10 }}>
          <div>
            <div style={{ fontWeight: 600, fontSize: 15 }}>
              单 Key 模型路由：选模型 → 定首选渠道与替补链
            </div>
            <div style={{ opacity: 0.72, fontSize: 12, marginTop: 2 }}>
              客户端只需填 1 条本地网关 Key，选中下方任意模型即可指定「首选渠道 → 替补 1 → 替补 2」，改完立刻热生效。
            </div>
          </div>
          <button type="button" className="ti-key" disabled={loading || saving} onClick={() => void load()}>
            刷新
          </button>
        </div>
        <div style={{ display: "flex", gap: 16, flexWrap: "wrap" }}>
          <label style={{ display: "inline-flex", alignItems: "center", gap: 6, cursor: "pointer", fontSize: 12 }}>
            <input
              type="checkbox"
              checked={policy.unifiedBareRouting}
              disabled={saving}
              onChange={(e) =>
                void savePolicy(
                  { ...policy, unifiedBareRouting: e.target.checked },
                  e.target.checked ? "已开启裸模型名多厂商聚合" : "已关闭裸模型名聚合",
                )
              }
            />
            <span>单 Key 裸名聚合路由</span>
          </label>
          <label style={{ display: "inline-flex", alignItems: "center", gap: 6, cursor: "pointer", fontSize: 12 }}>
            <input
              type="checkbox"
              checked={policy.crossChannelFailover}
              disabled={saving}
              onChange={(e) =>
                void savePolicy(
                  { ...policy, crossChannelFailover: e.target.checked },
                  e.target.checked ? "已开启自动替补容灾" : "已关闭自动替补",
                )
              }
            />
            <span>首选失败自动切替补</span>
          </label>
          <label style={{ display: "inline-flex", alignItems: "center", gap: 6, cursor: "pointer", fontSize: 12 }}>
            <input
              type="checkbox"
              checked={policy.sessionAffinity}
              disabled={saving}
              onChange={(e) =>
                void savePolicy(
                  { ...policy, sessionAffinity: e.target.checked },
                  e.target.checked ? "已开启同会话锁同号" : "已关闭会话粘性",
                )
              }
            />
            <span>防风控会话粘性</span>
          </label>
        </div>
      </div>

      <div style={{ display: "flex", gap: 10, flexWrap: "wrap", alignItems: "center" }}>
        <input
          type="text"
          className="ti-input"
          placeholder="搜索模型名（如 claude-opus-4-6 / deepseek-r1 / gpt-5）"
          value={search}
          onChange={(e) => setSearch(e.target.value)}
          style={{ flex: "1 1 240px", minWidth: 0 }}
        />
        <label style={{ display: "inline-flex", alignItems: "center", gap: 6, cursor: "pointer", fontSize: 12 }}>
          <input type="checkbox" checked={onlyMulti} onChange={(e) => setOnlyMulti(e.target.checked)} />
          <span>仅看多源同名模型（{multiCount}）</span>
        </label>
      </div>

      {loading ? (
        <div className="card" style={{ padding: 20, opacity: 0.7 }}>正在加载聚合模型…</div>
      ) : filtered.length === 0 ? (
        <div className="card" style={{ padding: 20, opacity: 0.72 }}>
          暂无匹配模型，请先在「融合号池」或「账号」页导入可用账号。
        </div>
      ) : (
        <div style={{ display: "flex", flexDirection: "column", gap: 12 }}>
          {/* 1. 选择模型 */}
          <div className="card" style={{ padding: 14, display: "flex", flexDirection: "column", gap: 10 }}>
            <div style={{ fontSize: 12, opacity: 0.72 }}>第一步：选择要配置优先级的模型（共 {filtered.length} 个）</div>
            <div style={{ display: "flex", flexWrap: "wrap", gap: 6, maxHeight: 168, overflowY: "auto" }}>
              {filtered.map((r) => {
                const isSel = activeRow?.model === r.model;
                return (
                  <button
                    key={r.model}
                    type="button"
                    className={`ti-key ${isSel ? "is-ink" : ""}`}
                    style={{ fontSize: 12, display: "inline-flex", alignItems: "center", gap: 5 }}
                    onClick={() => setSelectedModel(r.model)}
                  >
                    <span>{r.model}</span>
                    {r.multiSource && (
                      <span style={{ opacity: 0.75, fontSize: 11 }}>({r.channels.length}源)</span>
                    )}
                  </button>
                );
              })}
            </div>
          </div>

          {/* 2. 为选中模型配置 首选渠道 + 替补1 + 替补2 */}
          {activeRow && (
            <div className="card" style={{ padding: 16, display: "flex", flexDirection: "column", gap: 12 }}>
              <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center", flexWrap: "wrap", gap: 8 }}>
                <div style={{ display: "flex", alignItems: "center", gap: 8 }}>
                  <code style={{ fontWeight: 700, fontSize: 14 }}>{activeRow.model}</code>
                  <span style={{ fontSize: 12, opacity: 0.7 }}>
                    共 {activeRow.channels.length} 个来源渠道
                  </span>
                </div>
                {activeRow.hasOverride && (
                  <button
                    type="button"
                    className="ti-key"
                    disabled={saving}
                    onClick={() => resetModelOverride(activeRow.model)}
                  >
                    恢复默认顺序
                  </button>
                )}
              </div>

              <div style={{ display: "flex", flexDirection: "column", gap: 10 }}>
                {activeRow.channels.slice(0, 4).map((slotCh, idx) => (
                  <div
                    key={`${activeRow.model}-slot-${idx}`}
                    style={{
                      display: "flex",
                      alignItems: "center",
                      gap: 10,
                      flexWrap: "wrap",
                    }}
                  >
                    <div style={{ width: 92, fontSize: 13, fontWeight: idx === 0 ? 600 : 400 }}>
                      {idx === 0 ? "首选渠道" : `替补渠道 ${idx}`}
                    </div>
                    <select
                      className="ti-input"
                      disabled={saving}
                      value={slotCh.channelId}
                      onChange={(e) => updateSlot(activeRow, idx, e.target.value)}
                      style={{ flex: "1 1 220px", maxWidth: 360 }}
                    >
                      {activeRow.channels.map((opt) => (
                        <option key={opt.channelId} value={opt.channelId}>
                          {opt.ready ? "● [已就绪] " : "○ [无可用号] "}
                          {opt.label} ({opt.channelId}/)
                        </option>
                      ))}
                    </select>
                    <span style={{ fontSize: 12, opacity: 0.7 }}>
                      {idx === 0
                        ? "优先走此渠道"
                        : "上一渠道限流 / 满额 / 报错时自动切换"}
                    </span>
                  </div>
                ))}
              </div>
            </div>
          )}
        </div>
      )}
    </div>
  );
}

/**
 * 2. 融合号池面板：Grok Bot / Antigravity / ChatGPT / WorkBuddy / 豆包 / 划算渠道 全部同级平权。
 */
export function FusionPoolsPanel() {
  const [poolTab, setPoolTab] = useState<PoolTab>("antigravity");
  const [cursorAccts, setCursorAccts] = useState<Account[]>([]);
  const [agyAccts, setAgyAccts] = useState<DeviceAccount[]>([]);
  const [gptAccts, setGptAccts] = useState<ChatGptAccount[]>([]);
  const [providers, setProviders] = useState<KeyProvider[]>([]);
  const [bindings, setBindings] = useState<AccountProxyBinding[]>([]);
  const [nodes, setNodes] = useState<ProxyNode[]>([]);
  const [busy, setBusy] = useState(false);

  const [agyInput, setAgyInput] = useState("");
  const [gptInput, setGptInput] = useState("");
  const [wbRealm, setWbRealm] = useState<"cn" | "intl">("cn");
  const [wbLines, setWbLines] = useState("");
  const [dbLines, setDbLines] = useState("");
  const [presetId, setPresetId] = useState<string>("deepseek");
  const [presetLines, setPresetLines] = useState("");

  const refresh = useCallback(async () => {
    try {
      const [c, a, g, p, b, n] = await Promise.all([
        accountsApi.list().catch(() => [] as Account[]),
        antigravityApi.list().catch(() => [] as DeviceAccount[]),
        chatgptApi.list().catch(() => [] as ChatGptAccount[]),
        keyProvidersApi.list().catch(() => [] as KeyProvider[]),
        gatewayApi.accountProxyBindingsList().catch(() => [] as AccountProxyBinding[]),
        gatewayApi.proxyNodesList().catch(() => [] as ProxyNode[]),
      ]);
      setCursorAccts(c);
      setAgyAccts(a);
      setGptAccts(g);
      setProviders(p);
      setBindings(b);
      setNodes(n);
    } catch {
      /* ignore */
    }
  }, []);

  useEffect(() => {
    void refresh();
  }, [refresh]);

  const wbList = useMemo(() => providers.filter((p) => p.apiFormat === "workbuddy"), [providers]);
  const dbList = useMemo(() => providers.filter((p) => p.apiFormat === "doubao"), [providers]);
  const otherProviders = useMemo(
    () => providers.filter((p) => p.apiFormat !== "workbuddy" && p.apiFormat !== "doubao"),
    [providers],
  );
  const enabledNodesCount = useMemo(() => nodes.filter((n) => n.enabled).length, [nodes]);

  function boundCountFor(platform: string): number {
    return bindings.filter((b) => b.platform === platform).length;
  }

  async function autoBindPlatform(platform: string) {
    setBusy(true);
    try {
      const res = await gatewayApi.accountProxyAutoAssign(platform, "unbound_only");
      toast.ok(`已为 ${platform} 补齐固定线路：新绑 ${res.assigned}/${res.totalAccounts} 个账号`);
      await refresh();
      gatewayChanged();
    } catch (e) {
      toast.error("补齐固定线路失败", { detail: errorText(e) });
    } finally {
      setBusy(false);
    }
  }

  async function importAntigravityLines() {
    const raw = agyInput.trim();
    if (!raw) {
      toast.error("请粘贴 Antigravity 凭证（支持 1//...、JSON、回调 URL，可多行）");
      return;
    }
    setBusy(true);
    try {
      // 若是整段 JSON 直接单次导入，否则按行逐个导入
      const chunks =
        raw.startsWith("{") || raw.startsWith("[")
          ? [raw]
          : raw.split(/\r?\n/).map((l) => l.trim()).filter((l) => l && !l.startsWith("#"));
      let ok = 0;
      let lastErr = "";
      for (const item of chunks) {
        try {
          await antigravityApi.importText(item);
          ok += 1;
        } catch (e) {
          lastErr = errorText(e);
        }
      }
      if (ok > 0) {
        toast.ok(`Antigravity 号池已导入 ${ok} 个账号`);
        setAgyInput("");
        await refresh();
        gatewayChanged();
      } else {
        toast.error("Antigravity 导入失败", { detail: lastErr });
      }
    } finally {
      setBusy(false);
    }
  }

  async function importChatGptLines() {
    if (!gptInput.trim()) {
      toast.error("请粘贴 ChatGPT / Codex 凭证（支持 auth.json、任意分隔符 refresh_token）");
      return;
    }
    setBusy(true);
    try {
      const res = await chatgptApi.importText(gptInput);
      toast.ok(`ChatGPT 号池导入完成：新增/更新 ${res.created + res.updated} 个账号`);
      setGptInput("");
      await refresh();
      gatewayChanged();
    } catch (e) {
      toast.error("ChatGPT 导入失败", { detail: errorText(e) });
    } finally {
      setBusy(false);
    }
  }

  async function importWorkbuddy() {
    if (!wbLines.trim()) {
      toast.error("请先粘贴至少一行 WorkBuddy Token");
      return;
    }
    setBusy(true);
    try {
      const baseUrl =
        wbRealm === "cn" ? "https://copilot.tencent.com/v1" : "https://www.workbuddy.ai/v1";
      const res = await gatewayApi.batchImportWorkbuddyPool(wbLines, baseUrl);
      if (res.imported > 0) {
        toast.ok(`WorkBuddy 号池已导入 ${res.imported} 个账号`);
        setWbLines("");
        await refresh();
        gatewayChanged();
      } else {
        toast.error("未导入任何 WorkBuddy 账号", { detail: res.errors[0] || "请检查格式" });
      }
    } catch (e) {
      toast.error("WorkBuddy 导入失败", { detail: errorText(e) });
    } finally {
      setBusy(false);
    }
  }

  async function importDoubao() {
    if (!dbLines.trim()) {
      toast.error("请先粘贴至少一行豆包 Cookie");
      return;
    }
    setBusy(true);
    try {
      const res = await gatewayApi.batchImportDoubaoPool(dbLines);
      if (res.imported > 0) {
        toast.ok(`豆包号池已导入 ${res.imported} 个账号`);
        setDbLines("");
        await refresh();
        gatewayChanged();
      } else {
        toast.error("未导入任何豆包账号", { detail: res.errors[0] || "请检查 Cookie" });
      }
    } catch (e) {
      toast.error("豆包导入失败", { detail: errorText(e) });
    } finally {
      setBusy(false);
    }
  }

  async function importPreset() {
    const currentPreset =
      COST_EFFECTIVE_PRESETS.find((p) => p.id === presetId) ?? COST_EFFECTIVE_PRESETS[0];
    if (!presetLines.trim()) {
      toast.error(`请粘贴至少一把 ${currentPreset.label} API Key`);
      return;
    }
    setBusy(true);
    try {
      const res = await gatewayApi.batchImportPresetPool(presetId, presetLines);
      if (res.imported > 0) {
        toast.ok(`${currentPreset.label} 已导入 ${res.imported} 把 Key`);
        setPresetLines("");
        await refresh();
        gatewayChanged();
      } else {
        toast.error("未导入任何 Key", { detail: res.errors[0] || "请检查格式" });
      }
    } catch (e) {
      toast.error("划算渠道导入失败", { detail: errorText(e) });
    } finally {
      setBusy(false);
    }
  }

  const tabs: { id: PoolTab; label: string; count: number }[] = [
    { id: "antigravity", label: "Antigravity 反重力", count: agyAccts.length },
    { id: "chatgpt", label: "ChatGPT / GPT", count: gptAccts.length },
    { id: "grokbot", label: "Grok Bot 反代", count: cursorAccts.length },
    { id: "workbuddy", label: "WorkBuddy", count: wbList.length },
    { id: "doubao", label: "豆包号池", count: dbList.length },
    { id: "presets", label: "高性价比渠道", count: otherProviders.length },
  ];

  const currentPreset =
    COST_EFFECTIVE_PRESETS.find((p) => p.id === presetId) ?? COST_EFFECTIVE_PRESETS[0];

  return (
    <div style={{ display: "flex", flexDirection: "column", gap: 14, minWidth: 0 }}>
      <div style={{ display: "flex", gap: 6, flexWrap: "wrap" }}>
        {tabs.map((t) => (
          <button
            key={t.id}
            type="button"
            className={`ti-key ${poolTab === t.id ? "is-ink" : ""}`}
            onClick={() => setPoolTab(t.id)}
          >
            {t.label} ({t.count})
          </button>
        ))}
      </div>

      {poolTab === "antigravity" && (
        <div className="card" style={{ padding: 16, display: "flex", flexDirection: "column", gap: 12 }}>
          <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center", flexWrap: "wrap", gap: 8 }}>
            <div>
              <div style={{ fontWeight: 600, fontSize: 15 }}>Antigravity（反重力）融合号池</div>
              <div style={{ fontSize: 12, opacity: 0.74, marginTop: 2 }}>
                风控保险：已导入 {agyAccts.length} 个号 · 已锁固定线路 {boundCountFor("antigravity")}/{agyAccts.length}（可用节点 {enabledNodesCount} 个）
              </div>
            </div>
            <button
              type="button"
              className="ti-key"
              disabled={busy || enabledNodesCount === 0}
              onClick={() => void autoBindPlatform("antigravity")}
            >
              一键补齐固定线路（防风控）
            </button>
          </div>
          {agyAccts.length > 0 && (
            <div style={{ display: "flex", flexWrap: "wrap", gap: 6 }}>
              {agyAccts.slice(0, 12).map((a) => (
                <span
                  key={a.id}
                  style={{
                    fontSize: 12,
                    padding: "3px 8px",
                    borderRadius: 6,
                    border: "1px solid var(--line, rgba(128,128,128,0.25))",
                  }}
                >
                  {a.enabled ? "● " : "○ "}
                  {a.email || a.id}
                </span>
              ))}
              {agyAccts.length > 12 && <span style={{ fontSize: 12, opacity: 0.65 }}>…等 {agyAccts.length} 个</span>}
            </div>
          )}
          <textarea
            className="ti-input"
            rows={3}
            placeholder="自由粘贴 Antigravity 凭证：支持 1//...、email----1//...----备注、CLIProxyAPI JSON、回调 URL（支持多行）"
            value={agyInput}
            onChange={(e) => setAgyInput(e.target.value)}
            style={{ width: "100%", fontFamily: "monospace", fontSize: 12 }}
          />
          <div>
            <button type="button" className="ti-key is-ink" disabled={busy} onClick={() => void importAntigravityLines()}>
              {busy ? "导入中…" : "自由格式导入 Antigravity 号池"}
            </button>
          </div>
        </div>
      )}

      {poolTab === "chatgpt" && (
        <div className="card" style={{ padding: 16, display: "flex", flexDirection: "column", gap: 12 }}>
          <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center", flexWrap: "wrap", gap: 8 }}>
            <div>
              <div style={{ fontWeight: 600, fontSize: 15 }}>ChatGPT / Codex（GPT）融合号池</div>
              <div style={{ fontSize: 12, opacity: 0.74, marginTop: 2 }}>
                风控保险：已导入 {gptAccts.length} 个号 · 已锁固定线路 {boundCountFor("chatgpt")}/{gptAccts.length} · 独立 Cookie 罐 + 会话粘性已启用
              </div>
            </div>
            <button
              type="button"
              className="ti-key"
              disabled={busy || enabledNodesCount === 0}
              onClick={() => void autoBindPlatform("chatgpt")}
            >
              一键补齐固定线路（防风控）
            </button>
          </div>
          {gptAccts.length > 0 && (
            <div style={{ display: "flex", flexWrap: "wrap", gap: 6 }}>
              {gptAccts.slice(0, 12).map((a) => (
                <span
                  key={a.id}
                  style={{
                    fontSize: 12,
                    padding: "3px 8px",
                    borderRadius: 6,
                    border: "1px solid var(--line, rgba(128,128,128,0.25))",
                  }}
                >
                  {a.enabled ? "● " : "○ "}
                  {a.email || a.id}
                </span>
              ))}
              {gptAccts.length > 12 && <span style={{ fontSize: 12, opacity: 0.65 }}>…等 {gptAccts.length} 个</span>}
            </div>
          )}
          <textarea
            className="ti-input"
            rows={3}
            placeholder="自由粘贴 GPT 凭证：支持 auth.json、sub2api JSON、email----refresh_token、| 或逗号分隔、Bearer/rt= 前缀（支持多行）"
            value={gptInput}
            onChange={(e) => setGptInput(e.target.value)}
            style={{ width: "100%", fontFamily: "monospace", fontSize: 12 }}
          />
          <div>
            <button type="button" className="ti-key is-ink" disabled={busy} onClick={() => void importChatGptLines()}>
              {busy ? "导入中…" : "自由格式导入 GPT 号池"}
            </button>
          </div>
        </div>
      )}

      {poolTab === "grokbot" && (
        <div className="card" style={{ padding: 16, display: "flex", flexDirection: "column", gap: 12 }}>
          <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center", flexWrap: "wrap", gap: 8 }}>
            <div>
              <div style={{ fontWeight: 600, fontSize: 15 }}>Grok Bot 原生反代号池（<code>grokbot/</code>）</div>
              <div style={{ fontSize: 12, opacity: 0.74, marginTop: 2 }}>
                复用已导入的 {cursorAccts.length} 个 Cursor / Grok 账号 · 已锁固定线路 {boundCountFor("cursor")}/{cursorAccts.length} · 内置 Opus 5.5 三档保真引擎
              </div>
            </div>
            <button
              type="button"
              className="ti-key"
              disabled={busy || enabledNodesCount === 0}
              onClick={() => void autoBindPlatform("cursor")}
            >
              一键补齐固定线路
            </button>
          </div>
          <div style={{ fontSize: 12, opacity: 0.78 }}>
            暴露模型：<code>claude-opus-5-5</code>、<code>grok-bot-new</code>、<code>opus</code>、<code>claude-opus-4-6</code>（已在「模型优先级」中与其他渠道平权排序）。
          </div>
          {cursorAccts.length > 0 && (
            <div style={{ display: "flex", flexWrap: "wrap", gap: 6, maxHeight: 140, overflowY: "auto" }}>
              {cursorAccts.slice(0, 18).map((a) => (
                <span
                  key={a.id}
                  style={{
                    fontSize: 12,
                    padding: "3px 8px",
                    borderRadius: 6,
                    border: "1px solid var(--line, rgba(128,128,128,0.25))",
                  }}
                >
                  ● {a.email}
                </span>
              ))}
              {cursorAccts.length > 18 && <span style={{ fontSize: 12, opacity: 0.65 }}>…共 {cursorAccts.length} 个号</span>}
            </div>
          )}
        </div>
      )}

      {poolTab === "workbuddy" && (
        <div className="card" style={{ padding: 16, display: "flex", flexDirection: "column", gap: 10 }}>
          <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center", flexWrap: "wrap", gap: 8 }}>
            <div>
              <div style={{ fontWeight: 600, fontSize: 15 }}>WorkBuddy 独立号池（<code>workbuddy/</code> · 已导入 {wbList.length} 个）</div>
              <div style={{ fontSize: 12, opacity: 0.72, marginTop: 2 }}>
                每行支持 <code>token</code>、<code>token::uid</code> 或 <code>备注----token::uid</code>，自动多号接力。
              </div>
            </div>
            <div style={{ display: "flex", gap: 6 }}>
              <button type="button" className={`ti-key ${wbRealm === "cn" ? "is-ink" : ""}`} onClick={() => setWbRealm("cn")}>国内版</button>
              <button type="button" className={`ti-key ${wbRealm === "intl" ? "is-ink" : ""}`} onClick={() => setWbRealm("intl")}>国际版</button>
            </div>
          </div>
          <textarea
            className="ti-input"
            rows={3}
            placeholder={"wb-1----eyJhbGciOi...::uid123\neyJhbGciOi..."}
            value={wbLines}
            onChange={(e) => setWbLines(e.target.value)}
            style={{ width: "100%", fontFamily: "monospace", fontSize: 12 }}
          />
          <div>
            <button type="button" className="ti-key is-ink" disabled={busy} onClick={() => void importWorkbuddy()}>
              {busy ? "导入中…" : "批量导入 WorkBuddy 号池"}
            </button>
          </div>
        </div>
      )}

      {poolTab === "doubao" && (
        <div className="card" style={{ padding: 16, display: "flex", flexDirection: "column", gap: 10 }}>
          <div>
            <div style={{ fontWeight: 600, fontSize: 15 }}>豆包独立号池（<code>doubao/</code> · 已导入 {dbList.length} 个）</div>
            <div style={{ fontSize: 12, opacity: 0.72, marginTop: 2 }}>
              每行粘贴豆包网页版 <code>Cookie</code>（支持 <code>备注----Cookie</code>），自动支持 <code>doubao-seed-2.0-pro</code> / <code>deepseek-r1</code> / <code>deepseek-v3</code>。
            </div>
          </div>
          <textarea
            className="ti-input"
            rows={3}
            placeholder={"豆包主号----sessionid=...; ttwid=...\nsessionid=...; ttwid=..."}
            value={dbLines}
            onChange={(e) => setDbLines(e.target.value)}
            style={{ width: "100%", fontFamily: "monospace", fontSize: 12 }}
          />
          <div>
            <button type="button" className="ti-key is-ink" disabled={busy} onClick={() => void importDoubao()}>
              {busy ? "导入中…" : "批量导入豆包号池"}
            </button>
          </div>
        </div>
      )}

      {poolTab === "presets" && (
        <div className="card" style={{ padding: 16, display: "flex", flexDirection: "column", gap: 10 }}>
          <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center", flexWrap: "wrap", gap: 8 }}>
            <div>
              <div style={{ fontWeight: 600, fontSize: 15 }}>高性价比划算渠道一键速导（已接入 {otherProviders.length} 项）</div>
              <div style={{ fontSize: 12, opacity: 0.72, marginTop: 2 }}>{currentPreset.hint} · 每行一把 Key，自动并入统一单 Key 网关。</div>
            </div>
            <select className="ti-input" value={presetId} onChange={(e) => setPresetId(e.target.value)} style={{ minWidth: 200 }}>
              {COST_EFFECTIVE_PRESETS.map((p) => (
                <option key={p.id} value={p.id}>{p.label}</option>
              ))}
            </select>
          </div>
          <textarea
            className="ti-input"
            rows={3}
            placeholder={`每行粘贴一把 ${currentPreset.label} API Key（可带 备注----Key）`}
            value={presetLines}
            onChange={(e) => setPresetLines(e.target.value)}
            style={{ width: "100%", fontFamily: "monospace", fontSize: 12 }}
          />
          <div>
            <button type="button" className="ti-key is-ink" disabled={busy} onClick={() => void importPreset()}>
              {busy ? "导入中…" : `一键导入 ${currentPreset.label} 号池`}
            </button>
          </div>
        </div>
      )}
    </div>
  );
}

/**
 * 3. 线路与风控精简面板：出口 IP 体检 + 直接从已有账号下拉选择绑定固定线路与固定机器码。
 */
export function NetworkRiskPanel() {
  const [probeUrl, setProbeUrl] = useState("");
  const [probing, setProbing] = useState(false);
  const [probeRes, setProbeRes] = useState<ExitIpProbe | null>(null);

  const [nodes, setNodes] = useState<ProxyNode[]>([]);
  const [bindings, setBindings] = useState<AccountProxyBinding[]>([]);
  const [policy, setPolicy] = useState<RoutingPolicy>(DEFAULT_POLICY);

  const [platform, setPlatform] = useState("antigravity");
  const [accountOptions, setAccountOptions] = useState<{ id: string; label: string }[]>([]);
  const [selectedAcctId, setSelectedAcctId] = useState("");
  const [selectedNodeId, setSelectedNodeId] = useState("");
  const [pinMachineId, setPinMachineId] = useState("");
  const [assignMode, setAssignMode] = useState<AutoAssignMode>("unbound_only");
  const [busy, setBusy] = useState(false);

  const loadBase = useCallback(async () => {
    try {
      const [n, b, p] = await Promise.all([
        gatewayApi.proxyNodesList(),
        gatewayApi.accountProxyBindingsList(),
        gatewayApi.getRoutingPolicy(),
      ]);
      setNodes(n);
      setBindings(b);
      setPolicy({ ...DEFAULT_POLICY, ...p });
    } catch (e) {
      toast.error("加载线路与风控配置失败", { detail: errorText(e) });
    }
  }, []);

  const loadPlatformAccounts = useCallback(async (plat: string) => {
    try {
      let opts: { id: string; label: string }[] = [];
      if (plat === "antigravity") {
        const list = await antigravityApi.list();
        opts = list.map((a) => ({ id: a.id, label: a.email || a.id }));
      } else if (plat === "chatgpt") {
        const list = await chatgptApi.list();
        opts = list.map((a) => ({ id: a.id, label: a.email || a.id }));
      } else if (plat === "cursor") {
        const list = await accountsApi.list();
        opts = list.map((a) => ({ id: a.id, label: a.email }));
      } else if (plat === "claude") {
        const list = await claudeApi.list();
        opts = list.map((a) => ({ id: a.id, label: a.email || a.id }));
      } else if (plat === "kiro") {
        const list = await kiroApi.list();
        opts = list.map((a) => ({ id: a.id, label: a.email || a.id }));
      }
      setAccountOptions(opts);
      setSelectedAcctId(opts[0]?.id ?? "");
    } catch {
      setAccountOptions([]);
      setSelectedAcctId("");
    }
  }, []);

  useEffect(() => {
    void loadBase();
  }, [loadBase]);

  useEffect(() => {
    void loadPlatformAccounts(platform);
  }, [platform, loadPlatformAccounts]);

  const selectedAcct = accountOptions.find((a) => a.id === selectedAcctId) ?? null;

  useEffect(() => {
    if (!selectedAcct) {
      setSelectedNodeId("");
      setPinMachineId("");
      return;
    }
    const existingBind = bindings.find(
      (b) => b.platform === platform && b.accountId === selectedAcct.id,
    );
    setSelectedNodeId(existingBind?.nodeId ?? "");
    const existingPin = policy.accountMachinePins?.[selectedAcct.label.toLowerCase()] ?? "";
    setPinMachineId(existingPin);
  }, [selectedAcct, platform, bindings, policy]);

  async function runProbe(urlOverride?: string | null) {
    const target = urlOverride !== undefined ? urlOverride : probeUrl.trim() || null;
    setProbing(true);
    try {
      const res = await gatewayApi.probeExitIp(target);
      setProbeRes(res);
      toast.ok(`探测完成：${res.ip || "未知 IP"}（${res.country || "?"} · ${res.latencyMs}ms）`);
    } catch (e) {
      toast.error("出口 IP 探测失败", { detail: errorText(e) });
    } finally {
      setProbing(false);
    }
  }

  async function bindSelectedAccount() {
    if (!selectedAcct) {
      toast.error("当前平台暂无可选择的账号");
      return;
    }
    setBusy(true);
    try {
      await gatewayApi.accountProxyBind(platform, selectedAcct.id, selectedNodeId || null);
      const mid = pinMachineId.trim().toLowerCase();
      const nextPins = { ...(policy.accountMachinePins || {}) };
      if (mid.length >= 16) {
        nextPins[selectedAcct.label.toLowerCase()] = mid;
      } else if (!mid) {
        delete nextPins[selectedAcct.label.toLowerCase()];
      }
      const saved = await gatewayApi.setRoutingPolicy({
        ...policy,
        accountMachinePins: nextPins,
      });
      setPolicy({ ...DEFAULT_POLICY, ...saved });
      await loadBase();
      gatewayChanged();
      toast.ok(`已保存 ${selectedAcct.label} 的固定线路与机器码配置`);
    } catch (e) {
      toast.error("保存账号风控配置失败", { detail: errorText(e) });
    } finally {
      setBusy(false);
    }
  }

  async function runAutoAssign() {
    setBusy(true);
    try {
      const res = await gatewayApi.accountProxyAutoAssign(platform, assignMode);
      toast.ok(
        `已为 ${platform} 分配固定线路：新绑 ${res.assigned}/${res.totalAccounts} 个账号（可用节点 ${res.enabledNodes} 个）`,
      );
      await loadBase();
      gatewayChanged();
    } catch (e) {
      toast.error("批量分配线路失败", { detail: errorText(e) });
    } finally {
      setBusy(false);
    }
  }

  async function removeMachinePin(acct: string) {
    const rest = { ...policy.accountMachinePins };
    delete rest[acct];
    setBusy(true);
    try {
      const saved = await gatewayApi.setRoutingPolicy({ ...policy, accountMachinePins: rest });
      setPolicy({ ...DEFAULT_POLICY, ...saved });
      toast.ok(`已解除 ${acct} 的固定机器码`);
    } catch (e) {
      toast.error("解除失败", { detail: errorText(e) });
    } finally {
      setBusy(false);
    }
  }

  const pinEntries = Object.entries(policy.accountMachinePins || {});

  return (
    <div style={{ display: "flex", flexDirection: "column", gap: 14, minWidth: 0 }}>
      {/* 1. 出口 IP 体检 */}
      <div className="card" style={{ padding: 14, display: "flex", flexDirection: "column", gap: 10 }}>
        <div style={{ fontWeight: 600, fontSize: 15 }}>出口 IP &amp; 地区风控体检</div>
        <div style={{ display: "flex", gap: 8, flexWrap: "wrap" }}>
          <input
            type="text"
            className="ti-input"
            placeholder="留空测直连，或填代理如 http://127.0.0.1:7897"
            value={probeUrl}
            onChange={(e) => setProbeUrl(e.target.value)}
            style={{ flex: "1 1 220px", minWidth: 0 }}
          />
          <button type="button" className="ti-key is-ink" disabled={probing} onClick={() => void runProbe()}>
            {probing ? "探测中…" : "探测出口 IP"}
          </button>
        </div>
        {nodes.length > 0 && (
          <div style={{ display: "flex", gap: 6, flexWrap: "wrap", alignItems: "center" }}>
            <span style={{ fontSize: 12, opacity: 0.7 }}>速测节点：</span>
            {nodes.filter((n) => n.enabled).map((n) => (
              <button
                key={n.id}
                type="button"
                className="ti-key"
                disabled={probing}
                onClick={() => {
                  setProbeUrl(n.url);
                  void runProbe(n.url);
                }}
              >
                {n.name}
              </button>
            ))}
          </div>
        )}
        {probeRes && (
          <div style={{ padding: "8px 10px", borderRadius: 8, border: "1px solid var(--line, rgba(128,128,128,0.25))", fontSize: 12, lineHeight: 1.6 }}>
            <div>
              <strong>IP：</strong><code>{probeRes.ip || "-"}</code> ·{" "}
              <strong>地区：</strong><code>{probeRes.country || "-"}</code> ·{" "}
              <strong>机房：</strong><code>{probeRes.colo || "-"}</code> ·{" "}
              <strong>延迟：</strong><code>{probeRes.latencyMs}ms</code>
            </div>
            <div style={{ marginTop: 2, opacity: 0.85 }}>
              <strong>风控评估（{probeRes.riskLevel.toUpperCase()}）：</strong>{probeRes.riskHint}
            </div>
          </div>
        )}
      </div>

      {/* 2. 直接从已有账号库选择 → 固定线路 + 固定机器码 */}
      <div className="card" style={{ padding: 14, display: "flex", flexDirection: "column", gap: 10 }}>
        <div style={{ fontWeight: 600, fontSize: 15 }}>单号固定线路 &amp; 固定机器码（直接选已有账号）</div>
        <div style={{ display: "flex", gap: 8, flexWrap: "wrap" }}>
          <select className="ti-input" value={platform} onChange={(e) => setPlatform(e.target.value)}>
            <option value="antigravity">Antigravity（反重力）</option>
            <option value="chatgpt">ChatGPT / Codex（GPT）</option>
            <option value="cursor">Cursor / Grok Bot</option>
            <option value="claude">Claude</option>
            <option value="kiro">Kiro</option>
          </select>
          <select
            className="ti-input"
            value={selectedAcctId}
            onChange={(e) => setSelectedAcctId(e.target.value)}
            style={{ flex: "1 1 200px", minWidth: 0 }}
          >
            {accountOptions.length === 0 ? (
              <option value="">当前平台暂无已导入账号</option>
            ) : (
              accountOptions.map((a) => (
                <option key={a.id} value={a.id}>{a.label}</option>
              ))
            )}
          </select>
        </div>

        <div style={{ display: "flex", gap: 8, flexWrap: "wrap", alignItems: "center" }}>
          <select
            className="ti-input"
            value={selectedNodeId}
            onChange={(e) => setSelectedNodeId(e.target.value)}
            style={{ flex: "1 1 180px", minWidth: 0 }}
          >
            <option value="">跟随全局代理 / 直连（未锁单线）</option>
            {nodes.filter((n) => n.enabled).map((n) => (
              <option key={n.id} value={n.id}>固定线路：{n.name} ({n.url})</option>
            ))}
          </select>
          <input
            type="text"
            className="ti-input"
            placeholder="64 位固定机器码（留空不锁，点右侧可生成）"
            value={pinMachineId}
            onChange={(e) => setPinMachineId(e.target.value)}
            style={{ flex: "1 1 200px", minWidth: 0, fontFamily: "monospace", fontSize: 12 }}
          />
          <button type="button" className="ti-key" onClick={() => setPinMachineId(randomHex64())}>
            生成机器码
          </button>
          <button type="button" className="ti-key is-ink" disabled={busy || !selectedAcct} onClick={() => void bindSelectedAccount()}>
            保存单号绑定
          </button>
        </div>

        {/* 整平台一键分配 */}
        <div style={{ display: "flex", gap: 8, flexWrap: "wrap", alignItems: "center", paddingTop: 6, borderTop: "1px solid var(--line, rgba(128,128,128,0.18))" }}>
          <span style={{ fontSize: 12, opacity: 0.75 }}>整平台批量分配：</span>
          <select className="ti-input" value={assignMode} onChange={(e) => setAssignMode(e.target.value as AutoAssignMode)}>
            <option value="unbound_only">仅给未绑线路的号分配</option>
            <option value="rebalance_all">全平台均衡重排</option>
          </select>
          <button type="button" className="ti-key" disabled={busy} onClick={() => void runAutoAssign()}>
            {busy ? "分配中…" : `一键给 ${platform} 分配固定线路`}
          </button>
        </div>

        {pinEntries.length > 0 && (
          <div style={{ display: "flex", flexDirection: "column", gap: 6 }}>
            <div style={{ fontSize: 12, opacity: 0.7 }}>已锁定固定机器码的账号（{pinEntries.length}）：</div>
            {pinEntries.map(([acct, mid]) => (
              <div
                key={acct}
                style={{
                  display: "flex",
                  justifyContent: "space-between",
                  alignItems: "center",
                  gap: 8,
                  padding: "5px 10px",
                  borderRadius: 6,
                  border: "1px solid var(--line, rgba(128,128,128,0.22))",
                  fontSize: 12,
                }}
              >
                <span style={{ overflow: "hidden", textOverflow: "ellipsis" }}>
                  <strong>{acct}</strong> · <code>{mid.slice(0, 14)}…{mid.slice(-8)}</code>
                </span>
                <button type="button" className="ti-key" disabled={busy} onClick={() => void removeMachinePin(acct)}>
                  解除
                </button>
              </div>
            ))}
          </div>
        )}
      </div>
    </div>
  );
}
