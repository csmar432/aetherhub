/**
 * 模型分配面板（接入 Tab 2）：网关级、与具体账号无关的路由与模型分配配置中心。
 *
 * - 顶部：网关级策略开关（裸名聚合 / 跨通道替补 / 会话粘性）；
 * - 中部：模型搜索 + 分段筛子（`多源同名` / `全部模型` / `已自定义`）+ 单模型不限槽位「首选 → 替补链」；
 * - 底部折叠高级区：全局默认通道顺序（`channelOrder`）、通用模型别名映射（`modelAliases`）与可选全局强制模型（`forceModel`）。
 */
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { DEFAULT_ROUTING_POLICY } from "../../gateway/routingPolicy";
import { errorText, gateway as gatewayApi } from "../../ipc/api";
import type { ModelChannelOption, ModelRoutingRow, RoutingPolicy } from "../../ipc/types";
import { gatewayChanged, onGatewayChanged } from "../../relay/gatewayBus";
import { Empty, Icon, Spinner } from "../../ui/primitives";
import { Segmented } from "../../ui/Segmented";
import { Select, type SelectOption } from "../../ui/Select";
import { toast } from "../../ui/toast";

type FilterMode = "multi" | "all" | "custom";
type RoutingPresetId = "free_first" | "stable_first" | "cn_first" | "reset";

const ROUTING_PRESETS: Record<
  Exclude<RoutingPresetId, "reset">,
  { label: string; hint: string; order: readonly string[] }
> = {
  free_first: {
    label: "白嫖优先",
    hint: "免费/积分内置号池优先 → 订阅通道 → 付费 API → Mesh",
    order: [
      "opencode-zen",
      "doubao",
      "loomy",
      "quwork",
      "raccoon",
      "catpaw",
      "codearts",
      "workbuddy",
      "trae",
      "qwen-code",
      "iflow",
      "bailian-coding",
      "kimicode",
      "amazon-quick",
      "antigravity",
      "chatgpt",
      "claude",
      "kiro",
      "qoder",
      "zcode",
      "grokbot",
      "provider",
      "mesh",
    ],
  },
  stable_first: {
    label: "稳定优先",
    hint: "官方订阅通道优先 → 付费 API → 内置号池 → Mesh",
    order: [
      "claude",
      "chatgpt",
      "antigravity",
      "amazon-quick",
      "kiro",
      "qoder",
      "zcode",
      "grokbot",
      "provider",
      "bailian-coding",
      "qwen-code",
      "kimicode",
      "iflow",
      "opencode-zen",
      "trae",
      "codearts",
      "workbuddy",
      "quwork",
      "raccoon",
      "loomy",
      "catpaw",
      "doubao",
      "mesh",
    ],
  },
  cn_first: {
    label: "国内直连优先",
    hint: "国内低延迟通道优先 → 海外通道 → Mesh",
    order: [
      "doubao",
      "raccoon",
      "loomy",
      "quwork",
      "codearts",
      "catpaw",
      "workbuddy",
      "trae",
      "qwen-code",
      "iflow",
      "bailian-coding",
      "kimicode",
      "qoder",
      "zcode",
      "provider",
      "amazon-quick",
      "chatgpt",
      "claude",
      "antigravity",
      "kiro",
      "grokbot",
      "opencode-zen",
      "mesh",
    ],
  },
};

function computePresetChannelOrder(
  channels: ReadonlyArray<{ channelId: string; platform?: string }>,
  presetId: Exclude<RoutingPresetId, "reset">,
): string[] {
  const rankMap = new Map<string, number>();
  ROUTING_PRESETS[presetId].order.forEach((id, idx) => rankMap.set(id, idx));
  return channels
    .map((ch, idx) => ({
      channelId: ch.channelId,
      rank:
        rankMap.get(ch.channelId.toLowerCase()) ??
        (ch.platform ? rankMap.get(ch.platform.toLowerCase()) : undefined) ??
        Number.MAX_SAFE_INTEGER,
      idx,
    }))
    .sort((a, b) => (a.rank !== b.rank ? a.rank - b.rank : a.idx - b.idx))
    .map((item) => item.channelId);
}

export function RoutingPriorityPanel({ reloadSignal = 0 }: { reloadSignal?: number }) {
  const [policy, setPolicy] = useState<RoutingPolicy>(DEFAULT_ROUTING_POLICY);
  const [rows, setRows] = useState<ModelRoutingRow[]>([]);
  const [forceModelDraft, setForceModelDraft] = useState("");
  const [savedForceModel, setSavedForceModel] = useState("");
  const savedForceModelRef = useRef("");
  const [loading, setLoading] = useState(true);
  const [saving, setSaving] = useState(false);
  const [mode, setMode] = useState<FilterMode>("multi");
  const modeTouchedRef = useRef(false);
  const [search, setSearch] = useState("");
  const [selectedModel, setSelectedModel] = useState<string>("");

  // 高级配置折叠区
  const [advOpen, setAdvOpen] = useState(false);
  const [aliasFrom, setAliasFrom] = useState("");
  const [aliasTo, setAliasTo] = useState("");

  const load = useCallback(async (silent = false) => {
    if (!silent) setLoading(true);
    try {
      const [p, m, st] = await Promise.all([
        gatewayApi.getRoutingPolicy(),
        gatewayApi.modelRoutingMatrix(),
        gatewayApi.status().catch(() => null),
      ]);
      setPolicy({ ...DEFAULT_ROUTING_POLICY, ...p });
      setRows(m);
      const fm = st?.settings.forceModel ?? "";
      const prevSaved = savedForceModelRef.current;
      savedForceModelRef.current = fm;
      setSavedForceModel(fm);
      setForceModelDraft((draft) => (draft === prevSaved ? fm : draft));
      setSelectedModel((prev) =>
        prev && m.some((r) => r.model === prev) ? prev : (m[0]?.model ?? ""),
      );
      if (!modeTouchedRef.current && m.length > 0 && !m.some((r) => r.multiSource)) {
        setMode("all");
      }
    } catch (e) {
      if (!silent) toast.error("加载模型路由优先级失败", { detail: errorText(e) });
    } finally {
      if (!silent) setLoading(false);
    }
  }, []);

  useEffect(() => {
    void load(false);
  }, [load, reloadSignal]);

  useEffect(() => onGatewayChanged(() => void load(true)), [load]);

  async function savePolicy(next: RoutingPolicy, okMsg?: string) {
    setSaving(true);
    try {
      const saved = await gatewayApi.setRoutingPolicy(next);
      setPolicy({ ...DEFAULT_ROUTING_POLICY, ...saved });
      const matrix = await gatewayApi.modelRoutingMatrix();
      setRows(matrix);
      gatewayChanged();
      if (okMsg) toast.ok(okMsg);
    } catch (e) {
      toast.error("保存路由配置失败", { detail: errorText(e) });
    } finally {
      setSaving(false);
    }
  }

  /** 将 `chosenChannelId` 放入 `slotIndex` 槽位，自动去重重排并热保存。 */
  function assignSlot(row: ModelRoutingRow, slotIndex: number, chosenChannelId: string) {
    if (!chosenChannelId) return;
    const key = row.model.toLowerCase();
    const nextOrder = row.channels.map((c) => c.channelId);
    const existingIdx = nextOrder.indexOf(chosenChannelId);
    if (existingIdx === slotIndex) return;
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

  function shiftSlot(row: ModelRoutingRow, fromIdx: number, delta: -1 | 1) {
    const toIdx = fromIdx + delta;
    if (toIdx < 0 || toIdx >= row.channels.length) return;
    const key = row.model.toLowerCase();
    const nextOrder = row.channels.map((c) => c.channelId);
    const [moved] = nextOrder.splice(fromIdx, 1);
    if (!moved) return;
    nextOrder.splice(toIdx, 0, moved);
    void savePolicy(
      {
        ...policy,
        modelPriorities: { ...policy.modelPriorities, [key]: nextOrder },
      },
      `已调整 ${row.model} 渠道顺序`,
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

  // 所有已出现通道（用于全局 channelOrder 排序）
  const knownChannels = useMemo(() => {
    const map = new Map<string, { channelId: string; platform?: string; label: string; ready: boolean }>();
    for (const r of rows) {
      for (const c of r.channels) {
        if (!map.has(c.channelId)) {
          map.set(c.channelId, {
            channelId: c.channelId,
            platform: c.platform,
            label: c.label,
            ready: c.ready,
          });
        }
      }
    }
    const ordered: Array<{ channelId: string; platform?: string; label: string; ready: boolean }> = [];
    for (const id of policy.channelOrder) {
      const hit = map.get(id);
      if (hit) {
        ordered.push(hit);
        map.delete(id);
      } else if (id.trim()) {
        ordered.push({ channelId: id, label: id, ready: false });
      }
    }
    for (const rest of map.values()) ordered.push(rest);
    return ordered;
  }, [rows, policy.channelOrder]);

  function shiftChannelOrder(fromIdx: number, delta: -1 | 1) {
    const toIdx = fromIdx + delta;
    if (toIdx < 0 || toIdx >= knownChannels.length) return;
    const ids = knownChannels.map((c) => c.channelId);
    const [moved] = ids.splice(fromIdx, 1);
    if (!moved) return;
    ids.splice(toIdx, 0, moved);
    void savePolicy({ ...policy, channelOrder: ids }, "已更新全局默认通道顺序");
  }

  function applyPreset(presetId: RoutingPresetId) {
    if (presetId === "reset") {
      void savePolicy({ ...policy, channelOrder: [] }, "已恢复默认全局通道顺序");
      return;
    }
    const meta = ROUTING_PRESETS[presetId];
    const nextOrder = computePresetChannelOrder(knownChannels, presetId);
    if (nextOrder.length === 0) {
      toast.error("当前暂无已聚合的渠道，请先在「聚合号池」勾选账号");
      return;
    }
    void savePolicy(
      { ...policy, channelOrder: nextOrder },
      `已应用「${meta.label}」策略预设（已重排 ${nextOrder.length} 个通道）`,
    );
  }

  const activePresetId = useMemo<Exclude<RoutingPresetId, "reset"> | null>(() => {
    if (policy.channelOrder.length === 0 || knownChannels.length === 0) return null;
    const currentIds = knownChannels.map((c) => c.channelId);
    for (const id of ["free_first", "stable_first", "cn_first"] as const) {
      const target = computePresetChannelOrder(knownChannels, id);
      if (
        target.length === currentIds.length &&
        target.every((cid, idx) => cid === currentIds[idx])
      ) {
        return id;
      }
    }
    return null;
  }, [policy.channelOrder, knownChannels]);

  function addAlias() {
    const from = aliasFrom.trim().toLowerCase();
    const to = aliasTo.trim();
    if (!from || !to) return;
    const nextAliases = { ...(policy.modelAliases ?? {}), [from]: to };
    setAliasFrom("");
    setAliasTo("");
    void savePolicy({ ...policy, modelAliases: nextAliases }, `已添加别名映射 ${from} → ${to}`);
  }

  function removeAlias(aliasKey: string) {
    const nextAliases = { ...(policy.modelAliases ?? {}) };
    delete nextAliases[aliasKey];
    void savePolicy({ ...policy, modelAliases: nextAliases }, `已移除别名 ${aliasKey}`);
  }

  async function saveForceModel(value: string) {
    const clean = value.trim();
    setSaving(true);
    try {
      await gatewayApi.updateSettings({ forceModel: clean });
      savedForceModelRef.current = clean;
      setSavedForceModel(clean);
      setForceModelDraft(clean);
      gatewayChanged();
      toast.ok(clean ? `已设置全局强制模型：${clean}` : "已清除全局强制模型");
    } catch (e) {
      toast.error("保存全局强制模型失败", { detail: errorText(e) });
    } finally {
      setSaving(false);
    }
  }

  const multiCount = useMemo(() => rows.filter((r) => r.multiSource).length, [rows]);
  const customCount = useMemo(() => rows.filter((r) => r.hasOverride).length, [rows]);
  const aliasEntries = useMemo(() => Object.entries(policy.modelAliases ?? {}), [policy.modelAliases]);

  const filtered = useMemo(() => {
    const q = search.trim().toLowerCase();
    return rows.filter((r) => {
      if (mode === "multi" && !r.multiSource) return false;
      if (mode === "custom" && !r.hasOverride) return false;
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
  }, [rows, mode, search]);

  const activeRow =
    filtered.find((r) => r.model === selectedModel) ?? filtered[0] ?? null;

  function buildSlotOptions(row: ModelRoutingRow, slotIdx: number): SelectOption<string>[] {
    return row.channels.map((opt: ModelChannelOption, pos: number) => {
      const assignedElsewhere = pos !== slotIdx;
      const posTag = pos === 0 ? "当前首选" : `当前替补 ${pos}`;
      const metaParts = [
        opt.ready ? "已就绪" : "无可用号",
        assignedElsewhere ? posTag : null,
      ].filter(Boolean);
      return {
        value: opt.channelId,
        label: `${opt.label} (${opt.channelId}/)`,
        text: `${opt.label} ${opt.channelId} ${opt.platform}`,
        meta: metaParts.join(" · "),
      };
    });
  }

  return (
    <div className="rprio">
      {/* 网关级账号无关策略条 */}
      <section className="rprio-policy-strip" aria-label="网关路由策略">
        <label className="upool-check" title="客户端无需手写前缀，裸模型名自动在多厂商聚合池内按优先级路由">
          <input
            type="checkbox"
            checked={policy.unifiedBareRouting}
            disabled={saving}
            onChange={(e) =>
              void savePolicy(
                { ...policy, unifiedBareRouting: e.target.checked },
                e.target.checked ? "已开启裸名多厂商聚合路由" : "已关闭裸名聚合路由",
              )
            }
          />
          <span>裸名聚合路由</span>
        </label>
        <label className="upool-check" title="首选渠道限流、满额或上游故障时，自动无感切换到下一个替补渠道">
          <input
            type="checkbox"
            checked={policy.crossChannelFailover}
            disabled={saving}
            onChange={(e) =>
              void savePolicy(
                { ...policy, crossChannelFailover: e.target.checked },
                e.target.checked ? "已开启跨通道自动替补" : "已关闭跨通道替补",
              )
            }
          />
          <span>跨通道自动替补</span>
        </label>
        <label className="upool-check" title="同一对话持续锁定同一账号与出口线路，提升缓存命中并降低风控">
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
          <span>防风控会话粘性</span>
        </label>

        <div
          className="rprio-preset-strip"
          role="group"
          aria-label="一键策略预设"
          style={{
            display: "flex",
            flexWrap: "wrap",
            alignItems: "center",
            gap: 6,
            flexBasis: "100%",
            paddingTop: 10,
            borderTop: "1px solid var(--line-soft)",
          }}
        >
          <span
            style={{
              fontSize: 12,
              fontWeight: 500,
              color: "var(--color-muted)",
              marginRight: 4,
            }}
          >
            一键策略预设：
          </span>
          {(["free_first", "stable_first", "cn_first"] as const).map((presetId) => {
            const meta = ROUTING_PRESETS[presetId];
            const isActive = activePresetId === presetId;
            return (
              <button
                key={presetId}
                type="button"
                className={`ti-key is-sm${isActive ? " is-ink" : ""}`}
                disabled={saving || knownChannels.length === 0}
                title={meta.hint}
                onClick={() => applyPreset(presetId)}
              >
                {meta.label}
              </button>
            );
          })}
          <button
            type="button"
            className="ti-key is-sm is-quiet"
            disabled={saving || policy.channelOrder.length === 0}
            title="清空全局通道自定义排序，恢复网关默认顺序"
            onClick={() => applyPreset("reset")}
          >
            恢复默认顺序
          </button>
        </div>
      </section>

      {/* 顶部筛子与搜索 */}
      <div className="rprio-bar">
        <Segmented<FilterMode>
          label="筛选模型范围"
          value={mode}
          onChange={(next) => {
            modeTouchedRef.current = true;
            setMode(next);
          }}
          items={[
            { value: "multi", label: "多源同名", count: multiCount },
            { value: "all", label: "全部模型", count: rows.length },
            { value: "custom", label: "已自定义", count: customCount },
          ]}
        />
        <label className="ti-search rprio-search">
          <Icon name="search" size={13} />
          <input
            value={search}
            placeholder="搜索模型名或渠道（如 claude / gpt-5 / deepseek）"
            spellCheck={false}
            onChange={(e) => setSearch(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Escape" && search) {
                e.preventDefault();
                setSearch("");
              }
            }}
          />
          {search ? (
            <button type="button" className="ti-search-x" onClick={() => setSearch("")} aria-label="清空">
              <Icon name="close" size={10} />
            </button>
          ) : null}
        </label>
      </div>

      {loading && rows.length === 0 ? (
        <div className="upool-loading">
          <Spinner />
          <span>正在加载聚合模型矩阵…</span>
        </div>
      ) : filtered.length === 0 ? (
        <Empty
          icon="layers"
          title={
            rows.length === 0
              ? "暂无聚合模型"
              : mode === "multi"
                ? "当前没有多源同名模型"
                : mode === "custom"
                  ? "还没有自定义过模型优先级"
                  : "没有匹配的模型"
          }
          action={
            rows.length > 0 && (mode !== "all" || search) ? (
              <button
                type="button"
                className="btn btn-sm"
                onClick={() => {
                  modeTouchedRef.current = true;
                  setMode("all");
                  setSearch("");
                }}
              >
                查看全部模型
              </button>
            ) : undefined
          }
        >
          {rows.length === 0
            ? "先在「网关选号」勾选至少一个平台的可用账号，模型目录会自动聚合并显示在这里。"
            : "当两个以上通道同时提供同一模型时，可在此自由指定首选与替补顺序。"}
        </Empty>
      ) : (
        <div className="rprio-layout">
          {/* 模型列表 */}
          <aside className="rprio-list-card" aria-label="模型列表">
            <div className="rprio-list-head">
              <span>选择模型</span>
              <span className="rprio-list-count mono">{filtered.length}</span>
            </div>
            <div className="rprio-list" role="listbox" aria-label="模型清单">
              {filtered.map((r) => {
                const isSel = activeRow?.model === r.model;
                return (
                  <button
                    key={r.model}
                    type="button"
                    role="option"
                    aria-selected={isSel}
                    className={`rprio-item${isSel ? " is-active" : ""}`}
                    onClick={() => setSelectedModel(r.model)}
                  >
                    <span className="rprio-item-name mono truncate" title={r.model}>
                      {r.model}
                    </span>
                    <span className="rprio-item-badges">
                      {r.hasOverride ? <span className="upool-tag is-accent">已定</span> : null}
                      <span className="upool-tag mono">{r.channels.length} 源</span>
                    </span>
                  </button>
                );
              })}
            </div>
          </aside>

          {/* 单模型优先级链配置器（不限槽位） */}
          {activeRow ? (
            <section className="rprio-detail" aria-label={`${activeRow.model} 优先级配置`}>
              <header className="rprio-detail-head">
                <div className="rprio-detail-id">
                  <code className="rprio-model-title mono">{activeRow.model}</code>
                  <span className="rprio-detail-meta">
                    共 {activeRow.channels.length} 个来源渠道 · 改完立即热生效
                  </span>
                </div>
                {activeRow.hasOverride ? (
                  <button
                    type="button"
                    className="ti-key is-sm"
                    disabled={saving}
                    onClick={() => resetModelOverride(activeRow.model)}
                  >
                    <Icon name="undo" size={12} />
                    <span>恢复默认</span>
                  </button>
                ) : null}
              </header>

              <div className="rprio-slots">
                {activeRow.channels.map((slotCh, idx) => (
                  <div key={`${activeRow.model}-slot-${idx}`} className="rprio-slot">
                    <div className="rprio-slot-rank">
                      <span className={`rprio-rank-badge${idx === 0 ? " is-primary" : ""}`}>
                        {idx === 0 ? "首选渠道" : `替补 ${idx}`}
                      </span>
                    </div>
                    <div className="rprio-slot-pick">
                      <Select<string>
                        value={slotCh.channelId}
                        options={buildSlotOptions(activeRow, idx)}
                        onChange={(nextId) => assignSlot(activeRow, idx, nextId)}
                        label={idx === 0 ? "首选渠道" : `替补渠道 ${idx}`}
                        size="sm"
                        disabled={saving}
                        className="rprio-select"
                      />
                    </div>
                    <span className={`chn-dot ${slotCh.ready ? "is-ok" : "is-bad"}`} title={slotCh.ready ? "渠道已就绪" : "当前无可用参战号"} />
                    <div className="rprio-slot-move">
                      <button
                        type="button"
                        className="ti-key is-sm is-icon is-quiet"
                        disabled={saving || idx === 0}
                        aria-label="上移优先级"
                        title="上移优先级"
                        onClick={() => shiftSlot(activeRow, idx, -1)}
                      >
                        ↑
                      </button>
                      <button
                        type="button"
                        className="ti-key is-sm is-icon is-quiet"
                        disabled={saving || idx === activeRow.channels.length - 1}
                        aria-label="下移优先级"
                        title="下移优先级"
                        onClick={() => shiftSlot(activeRow, idx, 1)}
                      >
                        ↓
                      </button>
                    </div>
                    <span className="rprio-slot-hint">
                      {idx === 0 ? "优先命中" : "上游限流 / 满额 / 报错时自动降级"}
                    </span>
                  </div>
                ))}
              </div>
            </section>
          ) : null}
        </div>
      )}

      {/* 折叠高级区：全局默认通道顺序、模型别名映射、可选全局强制模型 */}
      <section className="rprio-adv-card" aria-label="全局高级路由配置">
        <button
          type="button"
          className="rprio-adv-head"
          aria-expanded={advOpen}
          onClick={() => setAdvOpen((v) => !v)}
        >
          <Icon name="chevron" size={12} className={`chn-adv-chev${advOpen ? " is-open" : ""}`} />
          <span className="rprio-adv-title">高级：全局默认通道顺序、模型别名与强制模型</span>
          <span className="rprio-adv-summary">
            {policy.channelOrder.length > 0 ? `已自定义顺序` : "默认顺序"}
            {" · "}
            {aliasEntries.length} 条别名
            {savedForceModel ? ` · 强制 ${savedForceModel}` : ""}
          </span>
        </button>

        {advOpen ? (
          <div className="rprio-adv-body">
            {/* 1. 全局默认通道优先级 */}
            <div className="rprio-adv-block">
              <div className="rprio-adv-block-head">
                <div>
                  <div className="rprio-adv-block-title">全局默认通道顺序（channelOrder）</div>
                  <div className="rprio-adv-block-hint">未单独配置模型优先级时，裸名多源模型按此全局顺序依次匹配与替补。</div>
                </div>
                {policy.channelOrder.length > 0 ? (
                  <button
                    type="button"
                    className="ti-key is-sm is-quiet"
                    disabled={saving}
                    onClick={() => void savePolicy({ ...policy, channelOrder: [] }, "已恢复默认全局通道顺序")}
                  >
                    恢复默认
                  </button>
                ) : null}
              </div>
              {knownChannels.length === 0 ? (
                <p className="cgp-none">暂无已聚合的渠道。</p>
              ) : (
                <div className="rprio-order-list">
                  {knownChannels.map((ch, idx) => (
                    <div key={ch.channelId} className="rprio-order-row">
                      <span className="rprio-order-idx mono">#{idx + 1}</span>
                      <i className={`chn-dot ${ch.ready ? "is-ok" : ""}`} aria-hidden />
                      <span className="rprio-order-name truncate">{ch.label}</span>
                      <span className="rprio-order-id mono">{ch.channelId}/</span>
                      <span className="grow" />
                      <button
                        type="button"
                        className="ti-key is-sm is-icon is-quiet"
                        disabled={saving || idx === 0}
                        aria-label="上移通道"
                        onClick={() => shiftChannelOrder(idx, -1)}
                      >
                        ↑
                      </button>
                      <button
                        type="button"
                        className="ti-key is-sm is-icon is-quiet"
                        disabled={saving || idx === knownChannels.length - 1}
                        aria-label="下移通道"
                        onClick={() => shiftChannelOrder(idx, 1)}
                      >
                        ↓
                      </button>
                    </div>
                  ))}
                </div>
              )}
            </div>

            {/* 2. 通用模型别名映射 */}
            <div className="rprio-adv-block">
              <div className="rprio-adv-block-head">
                <div>
                  <div className="rprio-adv-block-title">通用模型别名映射（modelAliases）</div>
                  <div className="rprio-adv-block-hint">请求别名（如 hy3）时自动改写为目标模型名，裸名与带前缀均生效。</div>
                </div>
              </div>
              {aliasEntries.length > 0 ? (
                <div className="rprio-alias-list">
                  {aliasEntries.map(([from, to]) => (
                    <div key={from} className="rprio-alias-row">
                      <code className="mono">{from}</code>
                      <span className="rprio-alias-arrow">→</span>
                      <code className="mono">{to}</code>
                      <span className="grow" />
                      <button
                        type="button"
                        className="ti-key is-sm is-quiet"
                        disabled={saving}
                        onClick={() => removeAlias(from)}
                      >
                        删除
                      </button>
                    </div>
                  ))}
                </div>
              ) : null}
              <div className="rprio-alias-add">
                <input
                  type="text"
                  className="input mono"
                  placeholder="别名（如 hy3）"
                  spellCheck={false}
                  value={aliasFrom}
                  onChange={(e) => setAliasFrom(e.target.value)}
                />
                <span className="rprio-alias-arrow">→</span>
                <input
                  type="text"
                  className="input mono"
                  placeholder="目标模型（如 hy4flash-free）"
                  spellCheck={false}
                  value={aliasTo}
                  onChange={(e) => setAliasTo(e.target.value)}
                />
                <button
                  type="button"
                  className="ti-key is-ink"
                  disabled={saving || !aliasFrom.trim() || !aliasTo.trim()}
                  onClick={addAlias}
                >
                  添加别名
                </button>
              </div>
            </div>

            {/* 3. 可选全局强制模型 */}
            <div className="rprio-adv-block">
              <div className="rprio-adv-block-head">
                <div>
                  <div className="rprio-adv-block-title">全局强制模型（forceModel，可选）</div>
                  <div className="rprio-adv-block-hint">留空则按客户端请求的模型路由；填写后所有经过本地网关的请求将统一改写为此模型。</div>
                </div>
              </div>
              <div className="rprio-force-row">
                <input
                  type="text"
                  className="input mono"
                  placeholder="留空不强制（例如 claude-sonnet-4-5 或 deepseek/deepseek-chat）"
                  spellCheck={false}
                  value={forceModelDraft}
                  onChange={(e) => setForceModelDraft(e.target.value)}
                />
                <button
                  type="button"
                  className="ti-key is-ink"
                  disabled={saving || forceModelDraft.trim() === savedForceModel}
                  onClick={() => void saveForceModel(forceModelDraft)}
                >
                  保存
                </button>
                {savedForceModel ? (
                  <button
                    type="button"
                    className="ti-key is-quiet"
                    disabled={saving}
                    onClick={() => void saveForceModel("")}
                  >
                    清空
                  </button>
                ) : null}
              </div>
            </div>
          </div>
        ) : null}
      </section>
    </div>
  );
}
