import { useCallback, useEffect, useMemo, useState } from "react";
import { errorText, gateway as gatewayApi } from "../../ipc/api";
import type {
  AutoAssignMode,
  ExitIpProbe,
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
};

const COST_EFFECTIVE_PRESETS = [
  { id: "deepseek", label: "DeepSeek 官方", hint: "deepseek-chat / deepseek-reasoner（高性价比主力）" },
  { id: "siliconflow", label: "硅基流动 SiliconFlow", hint: "DeepSeek-R1 / V3 / Qwen3（国内直连低价）" },
  { id: "openrouter", label: "OpenRouter", hint: "聚合 Claude / GPT / Gemini / DeepSeek 免费与低价池" },
  { id: "zhipu", label: "智谱 BigModel (GLM)", hint: "glm-4.5 / glm-4-plus / glm-4-flash（含免费档）" },
  { id: "bailian", label: "阿里云百炼 (Qwen)", hint: "qwen3-coder-plus / qwen-max / deepseek-r1" },
  { id: "ark", label: "火山方舟 (豆包 API)", hint: "doubao-seed-2.0-pro / deepseek-r1 官方企业线路" },
  { id: "moonshot", label: "Kimi / Moonshot", hint: "kimi-k2-0905-preview / moonshot-v1-128k" },
] as const;

function randomHex64(): string {
  const arr = new Uint8Array(32);
  crypto.getRandomValues(arr);
  return Array.from(arr, (b) => b.toString(16).padStart(2, "0")).join("");
}

/**
 * 多厂商统一网关：单 Key 模型路由优先级与跨通道容灾面板。
 */
export function RoutingPriorityPanel() {
  const [policy, setPolicy] = useState<RoutingPolicy>(DEFAULT_POLICY);
  const [rows, setRows] = useState<ModelRoutingRow[]>([]);
  const [loading, setLoading] = useState(true);
  const [saving, setSaving] = useState(false);
  const [onlyMulti, setOnlyMulti] = useState(false);
  const [search, setSearch] = useState("");

  const load = useCallback(async () => {
    setLoading(true);
    try {
      const [p, m] = await Promise.all([
        gatewayApi.getRoutingPolicy(),
        gatewayApi.modelRoutingMatrix(),
      ]);
      setPolicy({ ...DEFAULT_POLICY, ...p });
      setRows(m);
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

  function moveChannel(row: ModelRoutingRow, index: number, delta: -1 | 1) {
    const target = index + delta;
    if (target < 0 || target >= row.channels.length) return;
    const ids = row.channels.map((c) => c.channelId);
    const [moved] = ids.splice(index, 1);
    if (!moved) return;
    ids.splice(target, 0, moved);
    const key = row.model.toLowerCase();
    const next: RoutingPolicy = {
      ...policy,
      modelPriorities: {
        ...policy.modelPriorities,
        [key]: ids,
      },
    };
    void savePolicy(next, `已调整 ${row.model} 渠道优先级`);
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

  const multiCount = useMemo(
    () => rows.filter((r) => r.multiSource).length,
    [rows],
  );

  return (
    <div style={{ display: "flex", flexDirection: "column", gap: 16 }}>
      <div
        className="card"
        style={{
          padding: 16,
          display: "flex",
          flexDirection: "column",
          gap: 12,
        }}
      >
        <div
          style={{
            display: "flex",
            justifyContent: "space-between",
            alignItems: "center",
            flexWrap: "wrap",
            gap: 12,
          }}
        >
          <div>
            <div style={{ fontWeight: 600, fontSize: 15 }}>
              单 Key 多厂商聚合网关 &amp; 同名模型优先级
            </div>
            <div style={{ opacity: 0.72, fontSize: 12, marginTop: 4 }}>
              客户端只需配置 1 条本地网关 Key，即可统一调用全部已联通厂商模型；同名模型按下方顺序依次调度，无需重启网关。
            </div>
          </div>
          <button
            type="button"
            className="ti-key"
            disabled={loading || saving}
            onClick={() => void load()}
          >
            刷新矩阵
          </button>
        </div>

        <div style={{ display: "flex", gap: 18, flexWrap: "wrap", paddingTop: 4 }}>
          <label style={{ display: "inline-flex", alignItems: "center", gap: 8, cursor: "pointer", fontSize: 13 }}>
            <input
              type="checkbox"
              checked={policy.unifiedBareRouting}
              disabled={saving}
              onChange={(e) =>
                void savePolicy(
                  { ...policy, unifiedBareRouting: e.target.checked },
                  e.target.checked ? "已开启单 Key 多厂商裸名聚合路由" : "已关闭裸名聚合路由",
                )
              }
            />
            <span>裸模型名多厂商聚合路由</span>
          </label>

          <label style={{ display: "inline-flex", alignItems: "center", gap: 8, cursor: "pointer", fontSize: 13 }}>
            <input
              type="checkbox"
              checked={policy.crossChannelFailover}
              disabled={saving}
              onChange={(e) =>
                void savePolicy(
                  { ...policy, crossChannelFailover: e.target.checked },
                  e.target.checked ? "已开启跨通道自动故障转移" : "已关闭跨通道自动故障转移",
                )
              }
            />
            <span>跨通道自动故障转移（Failover）</span>
          </label>

          <label style={{ display: "inline-flex", alignItems: "center", gap: 8, cursor: "pointer", fontSize: 13 }}>
            <input
              type="checkbox"
              checked={policy.sessionAffinity}
              disabled={saving}
              onChange={(e) =>
                void savePolicy(
                  { ...policy, sessionAffinity: e.target.checked },
                  e.target.checked ? "已开启防风控会话粘性" : "已关闭会话粘性",
                )
              }
            />
            <span>防风控会话粘性（同会话锁同号）</span>
          </label>
        </div>
      </div>

      <div
        style={{
          display: "flex",
          alignItems: "center",
          justifyContent: "space-between",
          gap: 12,
          flexWrap: "wrap",
        }}
      >
        <input
          type="text"
          className="ti-input"
          placeholder="搜索模型名或通道（如 claude-opus / deepseek-r1 / antigravity / chatgpt / workbuddy / doubao）"
          value={search}
          onChange={(e) => setSearch(e.target.value)}
          style={{ flex: "1 1 280px", maxWidth: 480 }}
        />
        <label style={{ display: "inline-flex", alignItems: "center", gap: 6, cursor: "pointer", fontSize: 13 }}>
          <input
            type="checkbox"
            checked={onlyMulti}
            onChange={(e) => setOnlyMulti(e.target.checked)}
          />
          <span>仅看多厂商同名模型（{multiCount}）</span>
        </label>
      </div>

      {loading ? (
        <div className="card" style={{ padding: 24, opacity: 0.7 }}>
          正在读取聚合模型矩阵…
        </div>
      ) : filtered.length === 0 ? (
        <div className="card" style={{ padding: 24, opacity: 0.72 }}>
          当前没有匹配的聚合模型。请先在「融合号池」或「账号」页导入至少一个平台的可用账号。
        </div>
      ) : (
        <div style={{ display: "flex", flexDirection: "column", gap: 10 }}>
          {filtered.map((row) => (
            <div
              key={row.model}
              className="card"
              style={{
                padding: "12px 14px",
                display: "flex",
                flexDirection: "column",
                gap: 8,
              }}
            >
              <div
                style={{
                  display: "flex",
                  justifyContent: "space-between",
                  alignItems: "center",
                  gap: 8,
                  flexWrap: "wrap",
                }}
              >
                <div style={{ display: "flex", alignItems: "center", gap: 8 }}>
                  <code style={{ fontWeight: 600, fontSize: 13 }}>{row.model}</code>
                  {row.multiSource && (
                    <span
                      style={{
                        fontSize: 11,
                        padding: "2px 7px",
                        borderRadius: 999,
                        background: "rgba(99, 102, 241, 0.16)",
                        color: "var(--ink, inherit)",
                      }}
                    >
                      {row.channels.length} 源同名
                    </span>
                  )}
                  {row.hasOverride && (
                    <span style={{ fontSize: 11, opacity: 0.7 }}>已自定义优先级</span>
                  )}
                </div>
                {row.hasOverride && (
                  <button
                    type="button"
                    className="ti-key"
                    disabled={saving}
                    onClick={() => resetModelOverride(row.model)}
                  >
                    恢复默认
                  </button>
                )}
              </div>

              <div style={{ display: "flex", flexWrap: "wrap", gap: 8 }}>
                {row.channels.map((ch, idx) => (
                  <div
                    key={`${row.model}-${ch.channelId}`}
                    style={{
                      display: "inline-flex",
                      alignItems: "center",
                      gap: 6,
                      padding: "4px 8px",
                      borderRadius: 8,
                      border: "1px solid var(--line, rgba(128,128,128,0.25))",
                      fontSize: 12,
                    }}
                  >
                    <span
                      style={{
                        width: 7,
                        height: 7,
                        borderRadius: "50%",
                        background: ch.ready ? "#22c55e" : "#9ca3af",
                        display: "inline-block",
                      }}
                      title={ch.ready ? "通道已就绪" : "当前无可用号"}
                    />
                    <strong>#{idx + 1}</strong>
                    <span>{ch.label}</span>
                    <code style={{ opacity: 0.65 }}>{ch.channelId}/</code>
                    {row.channels.length > 1 && (
                      <>
                        <button
                          type="button"
                          className="ti-key"
                          style={{ padding: "1px 5px", fontSize: 11 }}
                          disabled={saving || idx === 0}
                          onClick={() => moveChannel(row, idx, -1)}
                          title="提高优先级"
                        >
                          ↑
                        </button>
                        <button
                          type="button"
                          className="ti-key"
                          style={{ padding: "1px 5px", fontSize: 11 }}
                          disabled={saving || idx === row.channels.length - 1}
                          onClick={() => moveChannel(row, idx, 1)}
                          title="降低优先级"
                        >
                          ↓
                        </button>
                      </>
                    )}
                  </div>
                ))}
              </div>
            </div>
          ))}
        </div>
      )}
    </div>
  );
}

/**
 * 融合号池速导面板：本机 Grok Bot 原生反代 + WorkBuddy 号池 + 豆包号池 + 高性价比划算渠道一键速导。
 */
export function FusionPoolsPanel() {
  const [wbRealm, setWbRealm] = useState<"cn" | "intl">("cn");
  const [wbLines, setWbLines] = useState("");
  const [wbImporting, setWbImporting] = useState(false);

  const [dbLines, setDbLines] = useState("");
  const [dbImporting, setDbImporting] = useState(false);

  const [presetId, setPresetId] = useState<string>("deepseek");
  const [presetLines, setPresetLines] = useState("");
  const [presetImporting, setPresetImporting] = useState(false);

  const currentPreset =
    COST_EFFECTIVE_PRESETS.find((p) => p.id === presetId) ?? COST_EFFECTIVE_PRESETS[0];

  async function importWorkbuddy() {
    if (!wbLines.trim()) {
      toast.error("请先粘贴至少一行 WorkBuddy Token");
      return;
    }
    setWbImporting(true);
    try {
      const baseUrl =
        wbRealm === "cn"
          ? "https://copilot.tencent.com/v1"
          : "https://www.workbuddy.ai/v1";
      const res = await gatewayApi.batchImportWorkbuddyPool(wbLines, baseUrl);
      if (res.imported > 0) {
        toast.ok(`WorkBuddy 号池已导入 ${res.imported} 个账号，立即可通过统一网关调用`);
        setWbLines("");
        gatewayChanged();
      } else {
        toast.error("未导入任何 WorkBuddy 账号", { detail: res.errors[0] || "请检查粘贴格式" });
      }
    } catch (e) {
      toast.error("WorkBuddy 批量导入失败", { detail: errorText(e) });
    } finally {
      setWbImporting(false);
    }
  }

  async function importDoubao() {
    if (!dbLines.trim()) {
      toast.error("请先粘贴至少一行豆包 Cookie");
      return;
    }
    setDbImporting(true);
    try {
      const res = await gatewayApi.batchImportDoubaoPool(dbLines);
      if (res.imported > 0) {
        toast.ok(`豆包号池已导入 ${res.imported} 个账号，立即可通过统一网关调用`);
        setDbLines("");
        gatewayChanged();
      } else {
        toast.error("未导入任何豆包账号", { detail: res.errors[0] || "请检查 Cookie 格式" });
      }
    } catch (e) {
      toast.error("豆包批量导入失败", { detail: errorText(e) });
    } finally {
      setDbImporting(false);
    }
  }

  async function importPreset() {
    if (!presetLines.trim()) {
      toast.error(`请先粘贴至少一把 ${currentPreset.label} API Key`);
      return;
    }
    setPresetImporting(true);
    try {
      const res = await gatewayApi.batchImportPresetPool(presetId, presetLines);
      if (res.imported > 0) {
        toast.ok(`${currentPreset.label} 已导入 ${res.imported} 把 Key，已自动并入单 Key 多厂商网关`);
        setPresetLines("");
        gatewayChanged();
      } else {
        toast.error("未导入任何 Key", { detail: res.errors[0] || "请检查粘贴格式" });
      }
    } catch (e) {
      toast.error("划算渠道导入失败", { detail: errorText(e) });
    } finally {
      setPresetImporting(false);
    }
  }

  return (
    <div style={{ display: "flex", flexDirection: "column", gap: 16 }}>
      <div className="card" style={{ padding: 16, display: "flex", flexDirection: "column", gap: 8 }}>
        <div style={{ fontWeight: 600, fontSize: 15 }}>
          本机 Grok Bot 原生反代（<code>grokbot/</code>）
        </div>
        <div style={{ fontSize: 13, opacity: 0.8, lineHeight: 1.6 }}>
          已内置原生 Rust <code>GrokBotService</code> 反代引擎与 Opus 5.5 三档系统提示词保真策略（<code>native</code> / <code>passthrough</code> / <code>strip</code>），
          <strong>自动复用你已导入的 Cursor / Grok Build 账号池</strong>，无需再单独开启 3010 端口或重复导入账号。
        </div>
        <div style={{ fontSize: 12, opacity: 0.7 }}>
          暴露模型：<code>claude-opus-5-5</code>、<code>grok-bot-new</code>、<code>opus</code>、<code>claude-opus-4-6</code>（已自动接入统一单 Key 网关与优先级矩阵）。
        </div>
      </div>

      <div className="card" style={{ padding: 16, display: "flex", flexDirection: "column", gap: 10 }}>
        <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center", flexWrap: "wrap", gap: 8 }}>
          <div>
            <div style={{ fontWeight: 600, fontSize: 15 }}>
              高性价比划算渠道一键速导（多 Key 轮换号池）
            </div>
            <div style={{ fontSize: 12, opacity: 0.72, marginTop: 2 }}>
              {currentPreset.hint} · 每行一把 Key（支持 <code>备注----sk-...</code> 或裸 Key），自动并入统一单 Key 优先级网关。
            </div>
          </div>
          <select
            className="ti-input"
            value={presetId}
            onChange={(e) => setPresetId(e.target.value)}
            style={{ minWidth: 210 }}
          >
            {COST_EFFECTIVE_PRESETS.map((p) => (
              <option key={p.id} value={p.id}>
                {p.label}
              </option>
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
          <button
            type="button"
            className="ti-key is-ink"
            disabled={presetImporting}
            onClick={() => void importPreset()}
          >
            {presetImporting ? "正在导入…" : `一键导入 ${currentPreset.label} 号池`}
          </button>
        </div>
      </div>

      <div className="card" style={{ padding: 16, display: "flex", flexDirection: "column", gap: 10 }}>
        <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center", flexWrap: "wrap", gap: 8 }}>
          <div>
            <div style={{ fontWeight: 600, fontSize: 15 }}>
              WorkBuddy 独立号池（<code>workbuddy/</code>）
            </div>
            <div style={{ fontSize: 12, opacity: 0.72, marginTop: 2 }}>
              每行一个账号，支持 <code>token</code>、<code>token::uid</code> 或 <code>备注----token::uid</code>，自动多号轮换接力。
            </div>
          </div>
          <div style={{ display: "flex", gap: 6 }}>
            <button
              type="button"
              className={`ti-key ${wbRealm === "cn" ? "is-ink" : ""}`}
              onClick={() => setWbRealm("cn")}
            >
              国内版 (copilot.tencent.com)
            </button>
            <button
              type="button"
              className={`ti-key ${wbRealm === "intl" ? "is-ink" : ""}`}
              onClick={() => setWbRealm("intl")}
            >
              国际版 (workbuddy.ai)
            </button>
          </div>
        </div>
        <textarea
          className="ti-input"
          rows={3}
          placeholder={"示例：\nwb-1----eyJhbGciOi...::uid123\neyJhbGciOi..."}
          value={wbLines}
          onChange={(e) => setWbLines(e.target.value)}
          style={{ width: "100%", fontFamily: "monospace", fontSize: 12 }}
        />
        <div>
          <button
            type="button"
            className="ti-key is-ink"
            disabled={wbImporting}
            onClick={() => void importWorkbuddy()}
          >
            {wbImporting ? "正在导入…" : "批量导入 WorkBuddy 号池"}
          </button>
        </div>
      </div>

      <div className="card" style={{ padding: 16, display: "flex", flexDirection: "column", gap: 10 }}>
        <div>
          <div style={{ fontWeight: 600, fontSize: 15 }}>
            豆包网页端独立号池（<code>doubao/</code>）
          </div>
          <div style={{ fontSize: 12, opacity: 0.72, marginTop: 2 }}>
            每行一个账号，粘贴浏览器抓到的豆包 <code>Cookie</code>（支持 <code>备注----Cookie</code>），自动支持 <code>doubao-seed-2.0-pro</code> / <code>deepseek-r1</code> / <code>deepseek-v3</code> 多号轮换。
          </div>
        </div>
        <textarea
          className="ti-input"
          rows={3}
          placeholder={"示例：\n豆包主号----sessionid=...; ttwid=...\nsessionid=...; ttwid=..."}
          value={dbLines}
          onChange={(e) => setDbLines(e.target.value)}
          style={{ width: "100%", fontFamily: "monospace", fontSize: 12 }}
        />
        <div>
          <button
            type="button"
            className="ti-key is-ink"
            disabled={dbImporting}
            onClick={() => void importDoubao()}
          >
            {dbImporting ? "正在导入…" : "批量导入豆包号池"}
          </button>
        </div>
      </div>
    </div>
  );
}

/**
 * 线路与风控精简面板：出口 IP / 地区风控探测 + 平台固定线路批量分配 + 账号固定机器码锁定。
 */
export function NetworkRiskPanel() {
  const [probeUrl, setProbeUrl] = useState("");
  const [probing, setProbing] = useState(false);
  const [probeRes, setProbeRes] = useState<ExitIpProbe | null>(null);

  const [nodes, setNodes] = useState<ProxyNode[]>([]);
  const [assignPlatform, setAssignPlatform] = useState("antigravity");
  const [assignMode, setAssignMode] = useState<AutoAssignMode>("unbound_only");
  const [assigning, setAssigning] = useState(false);

  const [policy, setPolicy] = useState<RoutingPolicy>(DEFAULT_POLICY);
  const [pinAccount, setPinAccount] = useState("");
  const [pinMachineId, setPinMachineId] = useState("");
  const [savingPin, setSavingPin] = useState(false);

  const loadAll = useCallback(async () => {
    try {
      const [n, p] = await Promise.all([
        gatewayApi.proxyNodesList(),
        gatewayApi.getRoutingPolicy(),
      ]);
      setNodes(n);
      setPolicy({ ...DEFAULT_POLICY, ...p });
    } catch (e) {
      toast.error("加载线路与风控配置失败", { detail: errorText(e) });
    }
  }, []);

  useEffect(() => {
    void loadAll();
  }, [loadAll]);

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

  async function runAutoAssign() {
    setAssigning(true);
    try {
      const res = await gatewayApi.accountProxyAutoAssign(assignPlatform, assignMode);
      toast.ok(
        `已为 ${assignPlatform} 分配固定线路：新绑 ${res.assigned}/${res.totalAccounts} 个账号（可用节点 ${res.enabledNodes} 个）`,
      );
      gatewayChanged();
    } catch (e) {
      toast.error("批量分配线路失败", { detail: errorText(e) });
    } finally {
      setAssigning(false);
    }
  }

  async function saveMachinePin() {
    const acct = pinAccount.trim().toLowerCase();
    const mid = (pinMachineId.trim() || randomHex64()).toLowerCase();
    if (!acct) {
      toast.error("请输入要锁定机器码的账号邮箱或标识");
      return;
    }
    setSavingPin(true);
    try {
      const next: RoutingPolicy = {
        ...policy,
        accountMachinePins: {
          ...policy.accountMachinePins,
          [acct]: mid,
        },
      };
      const saved = await gatewayApi.setRoutingPolicy(next);
      setPolicy({ ...DEFAULT_POLICY, ...saved });
      setPinAccount("");
      setPinMachineId("");
      toast.ok(`已为 ${acct} 锁定固定机器码`);
    } catch (e) {
      toast.error("保存固定机器码失败", { detail: errorText(e) });
    } finally {
      setSavingPin(false);
    }
  }

  async function removeMachinePin(acct: string) {
    const rest = { ...policy.accountMachinePins };
    delete rest[acct];
    setSavingPin(true);
    try {
      const saved = await gatewayApi.setRoutingPolicy({
        ...policy,
        accountMachinePins: rest,
      });
      setPolicy({ ...DEFAULT_POLICY, ...saved });
      toast.ok(`已解除 ${acct} 的固定机器码绑定`);
    } catch (e) {
      toast.error("解除固定机器码失败", { detail: errorText(e) });
    } finally {
      setSavingPin(false);
    }
  }

  const pinEntries = Object.entries(policy.accountMachinePins || {});

  return (
    <div style={{ display: "flex", flexDirection: "column", gap: 16 }}>
      <div className="card" style={{ padding: 16, display: "flex", flexDirection: "column", gap: 10 }}>
        <div style={{ fontWeight: 600, fontSize: 15 }}>
          出口 IP &amp; 地区风控探测（Antigravity / ChatGPT 线路体检）
        </div>
        <div style={{ display: "flex", gap: 8, flexWrap: "wrap" }}>
          <input
            type="text"
            className="ti-input"
            placeholder="留空测本机直连，或填代理如 http://127.0.0.1:7897 / socks5://..."
            value={probeUrl}
            onChange={(e) => setProbeUrl(e.target.value)}
            style={{ flex: "1 1 280px" }}
          />
          <button
            type="button"
            className="ti-key is-ink"
            disabled={probing}
            onClick={() => void runProbe()}
          >
            {probing ? "探测中…" : "一键探测出口 IP"}
          </button>
        </div>
        {nodes.length > 0 && (
          <div style={{ display: "flex", gap: 6, flexWrap: "wrap", alignItems: "center" }}>
            <span style={{ fontSize: 12, opacity: 0.7 }}>快速测已有节点：</span>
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
          <div
            style={{
              padding: "10px 12px",
              borderRadius: 8,
              border: "1px solid var(--line, rgba(128,128,128,0.25))",
              fontSize: 12,
              lineHeight: 1.6,
            }}
          >
            <div>
              <strong>出口 IP：</strong><code>{probeRes.ip || "-"}</code> ·{" "}
              <strong>地区：</strong><code>{probeRes.country || "-"}</code> ·{" "}
              <strong>机房：</strong><code>{probeRes.colo || "-"}</code> ·{" "}
              <strong>延迟：</strong><code>{probeRes.latencyMs} ms</code>
            </div>
            <div style={{ marginTop: 4, opacity: 0.85 }}>
              <strong>风控评估（{probeRes.riskLevel.toUpperCase()}）：</strong>
              {probeRes.riskHint}
            </div>
          </div>
        )}
      </div>

      <div className="card" style={{ padding: 16, display: "flex", flexDirection: "column", gap: 10 }}>
        <div style={{ fontWeight: 600, fontSize: 15 }}>
          平台线路自动分配（单号单线防关联）
        </div>
        <div style={{ fontSize: 12, opacity: 0.74 }}>
          把代理节点池按策略固定绑定到指定平台的每个账号（支持 Antigravity / ChatGPT / Cursor / Claude / Kiro），每个账号走独立 HTTP 连接池与 Cookie 罐，互不串线。当前已有 {nodes.filter((n) => n.enabled).length} 个启用节点。
        </div>
        <div style={{ display: "flex", gap: 8, flexWrap: "wrap", alignItems: "center" }}>
          <select
            className="ti-input"
            value={assignPlatform}
            onChange={(e) => setAssignPlatform(e.target.value)}
          >
            <option value="antigravity">Antigravity（反重力）</option>
            <option value="chatgpt">ChatGPT / Codex（GPT）</option>
            <option value="cursor">Cursor / Grok Build</option>
            <option value="claude">Claude</option>
            <option value="kiro">Kiro</option>
          </select>
          <select
            className="ti-input"
            value={assignMode}
            onChange={(e) => setAssignMode(e.target.value as AutoAssignMode)}
          >
            <option value="unbound_only">仅给未绑定账号分配（保留已固定线路）</option>
            <option value="rebalance_all">全平台均衡重新分配</option>
          </select>
          <button
            type="button"
            className="ti-key is-ink"
            disabled={assigning}
            onClick={() => void runAutoAssign()}
          >
            {assigning ? "分配中…" : "立即分配固定线路"}
          </button>
        </div>
      </div>

      <div className="card" style={{ padding: 16, display: "flex", flexDirection: "column", gap: 10 }}>
        <div style={{ fontWeight: 600, fontSize: 15 }}>
          部分账号固定机器码锁定（防漂移风控）
        </div>
        <div style={{ fontSize: 12, opacity: 0.74 }}>
          为重点账号锁死 64 位 <code>machineId</code>，网关出站时恒定使用该指纹，不随环境或切机变化。
        </div>
        <div style={{ display: "flex", gap: 8, flexWrap: "wrap" }}>
          <input
            type="text"
            className="ti-input"
            placeholder="账号邮箱 / 标识（如 user@outlook.com）"
            value={pinAccount}
            onChange={(e) => setPinAccount(e.target.value)}
            style={{ flex: "1 1 200px" }}
          />
          <input
            type="text"
            className="ti-input"
            placeholder="64 位机器码（留空自动生成）"
            value={pinMachineId}
            onChange={(e) => setPinMachineId(e.target.value)}
            style={{ flex: "1 1 240px", fontFamily: "monospace", fontSize: 12 }}
          />
          <button
            type="button"
            className="ti-key"
            onClick={() => setPinMachineId(randomHex64())}
          >
            生成随机码
          </button>
          <button
            type="button"
            className="ti-key is-ink"
            disabled={savingPin}
            onClick={() => void saveMachinePin()}
          >
            锁定机器码
          </button>
        </div>
        {pinEntries.length > 0 && (
          <div style={{ display: "flex", flexDirection: "column", gap: 6 }}>
            {pinEntries.map(([acct, mid]) => (
              <div
                key={acct}
                style={{
                  display: "flex",
                  justifyContent: "space-between",
                  alignItems: "center",
                  gap: 8,
                  padding: "6px 10px",
                  borderRadius: 6,
                  border: "1px solid var(--line, rgba(128,128,128,0.22))",
                  fontSize: 12,
                }}
              >
                <span>
                  <strong>{acct}</strong> · <code>{mid.slice(0, 16)}…{mid.slice(-8)}</code>
                </span>
                <button
                  type="button"
                  className="ti-key"
                  disabled={savingPin}
                  onClick={() => void removeMachinePin(acct)}
                >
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
