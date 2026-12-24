/**
 * 统一账号防风控预选控件与卡片风控徽章（覆盖全部 18 个渠道）。
 *
 * - `<RiskPreselectRow />`：在任何导入/添加/扫码/短信登录/本机收割入口前，预选专属代理节点
 *   （跟随全局/直连、自动分配均衡节点 `__auto__`、或具体节点）与「自动生成并锁定 64 位独立机器码」开关；
 * - `useAccountRiskMap()`：统一读取代理节点池、账号线路绑定与固定机器码策略（带模块缓存与网关事件热更新）；
 * - `<AccountRiskBadges />`：在全部 18 渠道卡片末行统一展示 `节点 · <name>` / `未绑线路（强隔离拦截）` / `机码已锁` 胶囊。
 */
import { useCallback, useEffect, useMemo, useState } from "react";
import { gateway } from "../../ipc/api";
import type {
  AccountProxyBinding,
  BindingAllocationMode,
  NodeQualityGrade,
  ProxyNode,
  RoutingPolicy,
} from "../../ipc/types";
import { gatewayChanged, onGatewayChanged } from "../../relay/gatewayBus";
import { Icon } from "../../ui/primitives";
import { Select } from "../../ui/Select";

export interface RiskPreselectValue {
  /** `""` = 跟随全局/直连，`__auto__` = 自动分配均衡节点，否则为具体节点 ID。 */
  proxyNodeId: string;
  /** 是否在导入/添加完成后自动生成并锁定 64 位独立固定机器码（默认开启）。 */
  autoPinMachineId: boolean;
}

export const DEFAULT_RISK_PRESELECT: RiskPreselectValue = {
  proxyNodeId: "",
  autoPinMachineId: true,
};

export interface AccountRiskInfo {
  boundProxyName: string | null;
  boundProxyGrade?: NodeQualityGrade | null;
  allocationMode?: BindingAllocationMode | null;
  machinePinned: boolean;
  strictIsolation: boolean;
}

// 模块级缓存：切品牌页签时卡片上的风控标签不闪烁
let cachedRiskNodes: ProxyNode[] = [];
let cachedRiskBindings: AccountProxyBinding[] = [];
let cachedRiskPolicy: RoutingPolicy | null = null;
let riskLoadedOnce = false;

export function useAccountRiskMap() {
  const [proxyNodes, setProxyNodes] = useState<ProxyNode[]>(() => cachedRiskNodes);
  const [proxyBindings, setProxyBindings] = useState<AccountProxyBinding[]>(() => cachedRiskBindings);
  const [routingPolicy, setRoutingPolicy] = useState<RoutingPolicy | null>(() => cachedRiskPolicy);

  const reload = useCallback(async () => {
    const [nodesRes, bindingsRes, policyRes] = await Promise.allSettled([
      gateway.proxyNodesList(),
      gateway.accountProxyBindingsList(),
      gateway.getRoutingPolicy(),
    ]);
    if (nodesRes.status === "fulfilled") {
      cachedRiskNodes = nodesRes.value;
      setProxyNodes(nodesRes.value);
    }
    if (bindingsRes.status === "fulfilled") {
      cachedRiskBindings = bindingsRes.value;
      setProxyBindings(bindingsRes.value);
    }
    if (policyRes.status === "fulfilled") {
      cachedRiskPolicy = policyRes.value;
      setRoutingPolicy(policyRes.value);
    }
    riskLoadedOnce = true;
  }, []);

  useEffect(() => {
    void reload();
  }, [reload]);

  useEffect(() => onGatewayChanged(() => void reload()), [reload]);

  const strictIsolation = Boolean(routingPolicy?.strictProxyIsolation);

  const nodeById = useMemo(() => {
    const map = new Map<string, ProxyNode>();
    for (const n of proxyNodes) map.set(n.id, n);
    return map;
  }, [proxyNodes]);

  const getRiskInfo = useCallback(
    (
      platform: string,
      accountId: string,
      ...labelCandidates: Array<string | null | undefined>
    ): AccountRiskInfo => {
      const plat = platform.trim().toLowerCase();
      const exact = proxyBindings.find(
        (b) => b.accountId === accountId && b.platform.toLowerCase() === plat,
      );
      const fallback =
        exact ??
        proxyBindings.find(
          (b) => b.accountId === accountId && b.platform.toLowerCase() === "provider",
        );
      const boundNode = fallback ? nodeById.get(fallback.nodeId) : undefined;
      const boundProxyName = fallback ? (boundNode?.name ?? fallback.nodeId) : null;
      const boundProxyGrade = boundNode?.quality?.grade ?? null;
      const allocationMode = fallback?.allocationMode ?? null;

      const pins = routingPolicy?.accountMachinePins;
      let machinePinned = false;
      if (pins) {
        const keys = new Set<string>();
        const idNorm = accountId.trim().toLowerCase();
        if (idNorm) {
          keys.add(idNorm);
          keys.add(`${plat}:${idNorm}`);
        }
        for (const raw of labelCandidates) {
          const norm = raw?.trim().toLowerCase();
          if (norm) {
            keys.add(norm);
            keys.add(`${plat}:${norm}`);
          }
        }
        for (const k of keys) {
          const v = pins[k];
          if (v && v.trim()) {
            machinePinned = true;
            break;
          }
        }
      }

      return { boundProxyName, boundProxyGrade, allocationMode, machinePinned, strictIsolation };
    },
    [proxyBindings, nodeById, routingPolicy, strictIsolation],
  );

  return {
    proxyNodes,
    proxyBindings,
    routingPolicy,
    strictIsolation,
    loaded: riskLoadedOnce,
    reload,
    getRiskInfo,
  };
}

/** 批量为刚添加/导入的账号顺序应用预选代理节点与独立固定机器码，避免并发竞态。 */
export async function applyIsolationBatch(
  platform: string,
  items: Array<{ id: string; label: string }>,
  risk: RiskPreselectValue,
): Promise<void> {
  const proxyNodeId = risk.proxyNodeId.trim() || null;
  if (!proxyNodeId && !risk.autoPinMachineId) return;
  if (items.length === 0) return;
  for (const item of items) {
    try {
      await gateway.applyAccountIsolation({
        platform,
        accountId: item.id,
        accountLabel: item.label || item.id,
        proxyNodeId,
        autoPinMachineId: risk.autoPinMachineId,
      });
    } catch {
      // 单条隔离绑定失败不中断批次其余账号
    }
  }
  gatewayChanged();
}

export function RiskPreselectRow({
  value,
  onChange,
  nodes: nodesProp,
  strictIsolation: strictProp,
  disabled = false,
  compact = false,
  hideMachinePin = false,
  title = "防风控预绑定",
}: {
  value: RiskPreselectValue;
  onChange: (next: RiskPreselectValue) => void;
  /** 外部已有节点列表时直接传入，避免重复拉取；缺省时组件自动加载并随网关事件更新。 */
  nodes?: ProxyNode[];
  strictIsolation?: boolean;
  disabled?: boolean;
  compact?: boolean;
  hideMachinePin?: boolean;
  title?: string;
}) {
  const [fetchedNodes, setFetchedNodes] = useState<ProxyNode[]>(() => cachedRiskNodes);
  const [fetchedStrict, setFetchedStrict] = useState<boolean>(() =>
    Boolean(cachedRiskPolicy?.strictProxyIsolation),
  );

  const needsFetch = nodesProp === undefined || strictProp === undefined;

  useEffect(() => {
    if (!needsFetch) return;
    let alive = true;
    const load = () => {
      void Promise.allSettled([gateway.proxyNodesList(), gateway.getRoutingPolicy()]).then(
        ([nodesRes, policyRes]) => {
          if (!alive) return;
          if (nodesRes.status === "fulfilled") {
            cachedRiskNodes = nodesRes.value;
            setFetchedNodes(nodesRes.value);
          }
          if (policyRes.status === "fulfilled") {
            cachedRiskPolicy = policyRes.value;
            setFetchedStrict(Boolean(policyRes.value.strictProxyIsolation));
          }
        },
      );
    };
    load();
    const off = onGatewayChanged(load);
    return () => {
      alive = false;
      off();
    };
  }, [needsFetch]);

  const nodes = nodesProp ?? fetchedNodes;
  const strictIsolation = strictProp ?? fetchedStrict;
  const enabledNodes = useMemo(() => nodes.filter((n) => n.enabled), [nodes]);

  const options = useMemo(
    () => [
      { value: "", label: "跟随全局 / 直连" },
      {
        value: "__auto__",
        label: "自动分配均衡节点",
        meta: enabledNodes.length > 0 ? `${enabledNodes.length} 个可用` : "暂无可用节点",
        disabled: enabledNodes.length === 0,
      },
      ...nodes.map((n) => {
        const q = n.quality;
        const prefix = q
          ? `[${[
              q.grade,
              q.country || n.region || null,
              q.latencyMs != null ? `${q.latencyMs}ms` : null,
            ]
              .filter(Boolean)
              .join(" · ")}] `
          : n.source === "clash_verge" && n.clashListenerPort
            ? `[Clash :${n.clashListenerPort}] `
            : "";
        const metaParts = [
          q && n.source === "clash_verge" && n.clashListenerPort
            ? `Clash :${n.clashListenerPort}`
            : null,
          !q ? n.region : null,
          !n.enabled ? "已停用" : null,
        ].filter(Boolean);
        return {
          value: n.id,
          label: `${prefix}${n.name}`,
          meta: metaParts.join(" · ") || undefined,
          disabled: !n.enabled,
          hint: n.url,
        };
      }),
    ],
    [nodes, enabledNodes.length],
  );

  const showStrictWarn = strictIsolation && !value.proxyNodeId;

  return (
    <div className={`risk-preselect${compact ? " is-compact" : ""}${showStrictWarn ? " is-strict-warn" : ""}`}>
      <div className="risk-preselect-row">
        <span className="risk-preselect-label">
          <Icon name="shield" size={12} />
          <span>{title}</span>
        </span>
        <Select<string>
          value={value.proxyNodeId}
          options={options}
          onChange={(proxyNodeId) => onChange({ ...value, proxyNodeId })}
          label="预选专属代理节点"
          size="sm"
          disabled={disabled}
          className="risk-preselect-select"
        />
        {!hideMachinePin ? (
          <label
            className="risk-preselect-pin"
            title="导入/添加后自动为每个账号生成并锁定独立的 64 位机器码指纹，防止多号同机码关联风控"
          >
            <input
              type="checkbox"
              className="tick"
              checked={value.autoPinMachineId}
              disabled={disabled}
              onChange={(e) => onChange({ ...value, autoPinMachineId: e.target.checked })}
            />
            <span>自动生成并锁定 64 位独立机器码</span>
          </label>
        ) : null}
      </div>
      {showStrictWarn ? (
        <p className="risk-preselect-warn">
          <Icon name="alert" size={11} />
          <span>
            {enabledNodes.length > 0
              ? "强隔离守卫已开启：建议先选定专属节点或「自动分配均衡节点」，未绑节点的账号将被网关拦截。"
              : "强隔离守卫已开启且暂无可用代理节点：请先在顶栏「线路与体检」添加并启用节点。"}
          </span>
        </p>
      ) : null}
    </div>
  );
}

export function AccountRiskBadges({
  boundProxyName,
  boundProxyGrade,
  allocationMode,
  machinePinned,
  strictIsolation,
}: AccountRiskInfo) {
  if (!boundProxyName && !strictIsolation && !machinePinned) return null;
  return (
    <>
      {boundProxyName ? (
        <span
          className="prov-risk-chip is-bound"
          title={`专属固定代理节点：${boundProxyName}${boundProxyGrade ? `（${boundProxyGrade} 级）` : ""}`}
        >
          节点 · {boundProxyGrade ? `[${boundProxyGrade}] ` : ""}
          {boundProxyName}
        </span>
      ) : strictIsolation ? (
        <span
          className="prov-risk-chip is-warn"
          title="全局强隔离模式已开启，未绑定专属代理节点的账号将被网关拦截"
        >
          未绑线路（强隔离拦截）
        </span>
      ) : null}
      {boundProxyName && allocationMode === "exclusive" ? (
        <span className="prov-risk-chip is-exclusive" title="1:1 独占固定代理节点">
          独占
        </span>
      ) : boundProxyName && allocationMode === "shared_overflow" ? (
        <span className="prov-risk-chip is-shared" title="低额溢出受控共享代理节点">
          共享
        </span>
      ) : null}
      {machinePinned ? (
        <span className="prov-risk-chip is-pin" title="已绑定独立固定机器码指纹">
          机码已锁
        </span>
      ) : null}
    </>
  );
}
