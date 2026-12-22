import { useCallback, useEffect, useMemo, useState } from "react";
import { errorText, gateway as gatewayApi } from "../../ipc/api";
import type { ModelRoutingRow, RoutingPolicy } from "../../ipc/types";
import { gatewayChanged } from "../../relay/gatewayBus";
import { toast } from "../../ui/toast";

const DEFAULT_POLICY: RoutingPolicy = {
  unifiedBareRouting: true,
  crossChannelFailover: true,
  channelOrder: [],
  modelPriorities: {},
};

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
      setPolicy(p);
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
      setPolicy(saved);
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

        <div style={{ display: "flex", gap: 20, flexWrap: "wrap", paddingTop: 4 }}>
          <label
            style={{
              display: "inline-flex",
              alignItems: "center",
              gap: 8,
              cursor: "pointer",
              fontSize: 13,
            }}
          >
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
            <span>开启裸模型名多厂商聚合路由（推荐）</span>
          </label>

          <label
            style={{
              display: "inline-flex",
              alignItems: "center",
              gap: 8,
              cursor: "pointer",
              fontSize: 13,
            }}
          >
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
            <span>高优渠道限流/满额/报错时自动故障转移到下一渠道</span>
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
          placeholder="搜索模型名或通道（例如 claude-opus / deepseek-r1 / doubao / workbuddy / grokbot）"
          value={search}
          onChange={(e) => setSearch(e.target.value)}
          style={{ flex: "1 1 280px", maxWidth: 460 }}
        />
        <label
          style={{
            display: "inline-flex",
            alignItems: "center",
            gap: 6,
            cursor: "pointer",
            fontSize: 13,
          }}
        >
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
 * 融合号池速导面板：本机 Grok Bot 原生反代 + WorkBuddy 号池 + 豆包号池。
 */
export function FusionPoolsPanel() {
  const [wbRealm, setWbRealm] = useState<"cn" | "intl">("cn");
  const [wbLines, setWbLines] = useState("");
  const [wbImporting, setWbImporting] = useState(false);

  const [dbLines, setDbLines] = useState("");
  const [dbImporting, setDbImporting] = useState(false);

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
          rows={4}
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
          rows={4}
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
