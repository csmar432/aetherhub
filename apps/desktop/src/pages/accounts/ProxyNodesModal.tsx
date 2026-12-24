/**
 * 代理节点池（Clash Verge 多端口集成 + S/A/B/C/F 质量评级）、
 * 智能 1:1 独占 / 低额溢出批量线路分配与出口 IP 风控体检弹窗。
 */
import { useCallback, useEffect, useMemo, useState } from "react";
import { errorText, gateway } from "../../ipc/api";
import type {
  AccountPriorityProfile,
  AccountProxyBinding,
  AccountValueTier,
  AutoAssignOutcome,
  BindingAllocationMode,
  ClashApplyListenersOutcome,
  ClashVergeDetection,
  ExitIpProbe,
  IpPurityClass,
  NodeQualityGrade,
  ProxyNode,
  RoutingPolicy,
} from "../../ipc/types";
import { DEFAULT_ROUTING_POLICY } from "../../gateway/routingPolicy";
import { ASSIGNABLE_PLATFORMS } from "../../registry/channels";
import { gatewayChanged } from "../../relay/gatewayBus";
import { Banner, Icon, Modal, Spinner, Switch } from "../../ui/primitives";
import { shownEmail, useEmailMask } from "../../ui/privacy";
import { Segmented } from "../../ui/Segmented";
import { Select } from "../../ui/Select";
import { toast } from "../../ui/toast";

type Tab = "nodes" | "assign" | "probe";
type ListenerStrategy = "merge" | "script";
type ListenerType = "socks" | "mixed" | "http";

const GRADE_ORDER: NodeQualityGrade[] = ["S", "A", "B", "C", "F"];
const OVERFLOW_LIMIT_OPTIONS = [2, 3, 4, 5];

function purityMeta(purity: IpPurityClass): { label: string; cls: string } | null {
  switch (purity) {
    case "residential":
      return { label: "住宅", cls: "is-residential" };
    case "isp":
      return { label: "ISP", cls: "is-isp" };
    case "datacenter":
      return { label: "机房", cls: "is-datacenter" };
    case "risk_flagged":
      return { label: "风控", cls: "is-risk" };
    default:
      return null;
  }
}

function tierMeta(tier: AccountValueTier): { label: string; cls: string } {
  switch (tier) {
    case "high_value":
      return { label: "高价值", cls: "is-high" };
    case "standard":
      return { label: "标准", cls: "is-std" };
    case "low_quota_overflow":
      return { label: "低额溢出", cls: "is-low" };
    case "inactive":
      return { label: "未激活", cls: "is-inactive" };
  }
}

function allocModeMeta(mode?: BindingAllocationMode): { label: string; cls: string } {
  switch (mode) {
    case "exclusive":
      return { label: "1:1 独占", cls: "is-exclusive" };
    case "shared_overflow":
      return { label: "低额共享", cls: "is-shared" };
    case "manual":
      return { label: "手动", cls: "is-manual" };
    default:
      return { label: "未绑定", cls: "is-unbound" };
  }
}

function formatNodeSelectLabel(n: ProxyNode): string {
  const q = n.quality;
  if (q) {
    const parts = [
      q.grade,
      q.country || n.region || null,
      q.latencyMs != null ? `${q.latencyMs}ms` : null,
    ].filter(Boolean);
    return `[${parts.join(" · ")}] ${n.name}`;
  }
  if (n.source === "clash_verge" && n.clashListenerPort) {
    return `[Clash :${n.clashListenerPort}] ${n.name}`;
  }
  return n.name;
}

export function ProxyNodesModal({
  currentPlatform,
  onClose,
}: {
  currentPlatform: string;
  onClose: () => void;
}) {
  const normalizedCurrent = currentPlatform.trim().toLowerCase().replace(/_/g, "-");
  const currentPlatformMatch = useMemo(
    () =>
      ASSIGNABLE_PLATFORMS.find(
        (p) => p.id === currentPlatform || p.id === normalizedCurrent,
      ) ?? null,
    [currentPlatform, normalizedCurrent],
  );

  const [tab, setTab] = useState<Tab>("nodes");
  const [masked] = useEmailMask();
  const [nodes, setNodes] = useState<ProxyNode[]>([]);
  const [bindings, setBindings] = useState<AccountProxyBinding[]>([]);
  const [policy, setPolicy] = useState<RoutingPolicy | null>(null);
  const [savingStrict, setSavingStrict] = useState(false);
  const [loading, setLoading] = useState(true);
  const [err, setErr] = useState<string | null>(null);

  // Clash Verge 智能对接态
  const [clashDetect, setClashDetect] = useState<ClashVergeDetection | null>(null);
  const [detectingClash, setDetectingClash] = useState(false);
  const [showCustomDir, setShowCustomDir] = useState(false);
  const [customDir, setCustomDir] = useState("");
  const [importingClash, setImportingClash] = useState(false);
  const [showListenerDrawer, setShowListenerDrawer] = useState(false);
  const [listenerStrategy, setListenerStrategy] = useState<ListenerStrategy>("merge");
  const [listenerType, setListenerType] = useState<ListenerType>("socks");
  const [basePort, setBasePort] = useState("18200");
  const [applyingListeners, setApplyingListeners] = useState(false);
  const [rollingBackListeners, setRollingBackListeners] = useState(false);
  const [listenerOutcome, setListenerOutcome] = useState<ClashApplyListenersOutcome | null>(null);
  const [copiedYaml, setCopiedYaml] = useState(false);

  // 节点质量体检态
  const [evaluatingAll, setEvaluatingAll] = useState(false);
  const [evaluatingNodeId, setEvaluatingNodeId] = useState<string | null>(null);

  // 新增节点表单
  const [name, setName] = useState("");
  const [url, setUrl] = useState("");
  const [region, setRegion] = useState("");
  const [saving, setSaving] = useState(false);
  const [testingId, setTestingId] = useState<string | null>(null);

  // 智能分层分配态（默认 "all" 全渠道）
  const [assignPlatform, setAssignPlatform] = useState<string>("all");
  const [priorityProfiles, setPriorityProfiles] = useState<AccountPriorityProfile[]>([]);
  const [loadingProfiles, setLoadingProfiles] = useState(false);
  const [maxOverflow, setMaxOverflow] = useState<number>(3);
  const [preserveManual, setPreserveManual] = useState<boolean>(true);
  const [skipGradeFNodes, setSkipGradeFNodes] = useState<boolean>(true);
  const [assigning, setAssigning] = useState(false);
  const [pinning, setPinning] = useState(false);
  const [smartOutcome, setSmartOutcome] = useState<AutoAssignOutcome | null>(null);

  // 出口 IP 体检态
  const [probeUrl, setProbeUrl] = useState("");
  const [probing, setProbing] = useState(false);
  const [probeRes, setProbeRes] = useState<ExitIpProbe | null>(null);

  const platformLabelMap = useMemo(() => {
    const map = new Map<string, string>();
    for (const p of ASSIGNABLE_PLATFORMS) map.set(p.id.toLowerCase(), p.label);
    return map;
  }, []);

  const reload = useCallback(async () => {
    setLoading(true);
    setErr(null);
    try {
      const [n, b, p] = await Promise.all([
        gateway.proxyNodesList(),
        gateway.accountProxyBindingsList(),
        gateway.getRoutingPolicy().catch(() => null),
      ]);
      setNodes(n);
      setBindings(b);
      if (p) setPolicy(p);
    } catch (e) {
      setErr(errorText(e));
    } finally {
      setLoading(false);
    }
  }, []);

  const detectClash = useCallback(async (dirOverride?: string) => {
    setDetectingClash(true);
    try {
      const dir = (dirOverride !== undefined ? dirOverride : customDir).trim() || null;
      const res = await gateway.clashVergeDetect(dir);
      setClashDetect(res);
    } catch (e) {
      toast.error("识别 Clash Verge 配置失败", { detail: e });
    } finally {
      setDetectingClash(false);
    }
  }, [customDir]);

  const reloadProfiles = useCallback(async (targetPlatform: string) => {
    setLoadingProfiles(true);
    try {
      const list = await gateway.accountPriorityProfiles(targetPlatform);
      setPriorityProfiles(list);
    } catch (e) {
      toast.error("读取账号优先级画像失败", { detail: e });
    } finally {
      setLoadingProfiles(false);
    }
  }, []);

  useEffect(() => {
    void reload();
    void detectClash("");
  }, [reload]);

  useEffect(() => {
    if (tab !== "assign") return;
    void reloadProfiles(assignPlatform);
  }, [tab, assignPlatform, reloadProfiles]);

  async function toggleStrictIsolation(next: boolean) {
    if (savingStrict) return;
    setSavingStrict(true);
    try {
      const base: RoutingPolicy = policy ?? DEFAULT_ROUTING_POLICY;
      const saved = await gateway.setRoutingPolicy({
        ...base,
        strictProxyIsolation: next,
      });
      setPolicy(saved);
      gatewayChanged();
      toast.ok(
        next
          ? "已开启「强隔离守卫」：未绑独立代理节点的账号将拒绝出站"
          : "已关闭「强隔离守卫」：未绑节点账号可回退全局代理或直连",
      );
    } catch (e) {
      toast.error("保存强隔离策略失败", { detail: e });
    } finally {
      setSavingStrict(false);
    }
  }

  async function importClashNodes() {
    setImportingClash(true);
    setErr(null);
    try {
      const out = await gateway.clashVergeImportNodes({
        customDir: customDir.trim() || null,
        onlyWithListeners: true,
      });
      await reload();
      gatewayChanged();
      toast.ok(`新增 ${out.created} 个，更新 ${out.updated} 个`);
    } catch (e) {
      toast.error("导入 Clash Verge 多端口节点失败", { detail: e });
    } finally {
      setImportingClash(false);
    }
  }

  async function runApplyListeners(dryRun: boolean) {
    const parsedPort = Number.parseInt(basePort, 10);
    const safePort = Number.isFinite(parsedPort) && parsedPort >= 1024 && parsedPort <= 65000
      ? parsedPort
      : 18200;
    setApplyingListeners(true);
    setErr(null);
    try {
      const out = await gateway.clashVergeApplyListeners({
        customDir: customDir.trim() || null,
        strategy: listenerStrategy,
        listenerType,
        basePort: safePort,
        dryRun,
      });
      setListenerOutcome(out);
      if (dryRun) {
        toast.ok(`已生成配置预览（共 ${out.listenersCount} 个监听端口）`);
      } else {
        toast.ok(
          out.reloaded
            ? `已写入 ${out.listenersCount} 个多端口监听并完成热重载`
            : `已写入 ${out.listenersCount} 个多端口监听（请在 Clash Verge 中重载配置）`,
        );
        await detectClash();
      }
    } catch (e) {
      toast.error(dryRun ? "生成多端口配置预览失败" : "写入多端口监听配置失败", { detail: e });
    } finally {
      setApplyingListeners(false);
    }
  }

  async function rollbackListeners() {
    setRollingBackListeners(true);
    setErr(null);
    try {
      const out = await gateway.clashVergeRollbackListeners(customDir.trim() || null);
      toast.ok(out.message || (out.restored ? "已回滚上次写入的多端口配置" : "无可回滚的备份"));
      await detectClash();
    } catch (e) {
      toast.error("回滚 Clash Verge 配置失败", { detail: e });
    } finally {
      setRollingBackListeners(false);
    }
  }

  async function copyYamlPreview() {
    if (!listenerOutcome?.yamlPreview) return;
    try {
      await navigator.clipboard.writeText(listenerOutcome.yamlPreview);
      setCopiedYaml(true);
      toast.ok("已复制 YAML 配置预览");
      window.setTimeout(() => setCopiedYaml(false), 1800);
    } catch {
      toast.error("复制失败，请手动选中复制");
    }
  }

  async function evaluateAllNodes() {
    if (nodes.length === 0) return;
    setEvaluatingAll(true);
    setErr(null);
    try {
      const results = await gateway.proxyNodesEvaluate();
      await reload();
      gatewayChanged();
      const counts: Record<NodeQualityGrade, number> = { S: 0, A: 0, B: 0, C: 0, F: 0 };
      for (const r of results) {
        counts[r.quality.grade] = (counts[r.quality.grade] ?? 0) + 1;
      }
      toast.ok(
        `全量质量体检完成（${results.length} 节点）：S ${counts.S} · A ${counts.A} · B ${counts.B} · C ${counts.C} · F ${counts.F}`,
      );
    } catch (e) {
      toast.error("全量节点质量体检失败", { detail: e });
    } finally {
      setEvaluatingAll(false);
    }
  }

  async function evaluateSingleNode(node: ProxyNode) {
    setEvaluatingNodeId(node.id);
    try {
      const results = await gateway.proxyNodesEvaluate([node.id], 1);
      await reload();
      gatewayChanged();
      const hit = results[0];
      if (hit) {
        toast.ok(
          `${node.name} 体检完成：${hit.quality.grade} 级（${hit.quality.score}分${
            hit.quality.latencyMs != null ? ` · ${hit.quality.latencyMs}ms` : ""
          }）`,
        );
      }
    } catch (e) {
      toast.error(`${node.name} 质量体检失败`, { detail: e });
    } finally {
      setEvaluatingNodeId(null);
    }
  }

  async function addNode() {
    if (!name.trim() || !url.trim()) return;
    setSaving(true);
    setErr(null);
    try {
      await gateway.proxyNodeUpsert({
        name: name.trim(),
        url: url.trim(),
        region: region.trim() || null,
        enabled: true,
      });
      setName("");
      setUrl("");
      setRegion("");
      await reload();
      gatewayChanged();
      toast.ok("已添加代理节点");
    } catch (e) {
      setErr(errorText(e));
    } finally {
      setSaving(false);
    }
  }

  async function toggleNode(node: ProxyNode) {
    try {
      await gateway.proxyNodeUpsert({
        id: node.id,
        name: node.name,
        url: node.url,
        region: node.region ?? null,
        enabled: !node.enabled,
        note: node.note ?? null,
        source: node.source ?? null,
        clashProxyName: node.clashProxyName ?? null,
        clashListenerPort: node.clashListenerPort ?? null,
        quality: node.quality ?? null,
      });
      await reload();
      gatewayChanged();
    } catch (e) {
      toast.error("更新节点失败", { detail: e });
    }
  }

  async function removeNode(node: ProxyNode) {
    try {
      await gateway.proxyNodeDelete(node.id);
      await reload();
      gatewayChanged();
      toast.ok(`已删除节点「${node.name}」`);
    } catch (e) {
      toast.error("删除节点失败", { detail: e });
    }
  }

  async function testNode(node: ProxyNode) {
    setTestingId(node.id);
    try {
      const res = await gateway.testProxy(node.url);
      toast.ok(`${node.name} 连通：${res.latencyMs}ms`);
    } catch (e) {
      toast.error(`${node.name} 连通测试失败`, { detail: e });
    } finally {
      setTestingId(null);
    }
  }

  async function bindOne(targetPlatform: string, accountId: string, nodeId: string) {
    try {
      const updated = await gateway.accountProxyBind(
        targetPlatform,
        accountId,
        nodeId ? nodeId : null,
      );
      setBindings(updated);
      gatewayChanged();
      toast.ok(nodeId ? "已更新账号固定线路（手动绑定）" : "已恢复跟随全局代理");
    } catch (e) {
      toast.error("更新账号线路失败", { detail: e });
    }
  }

  async function runSmartAssign() {
    setAssigning(true);
    setErr(null);
    try {
      const out = await gateway.accountProxySmartAssign({
        platform: assignPlatform,
        mode: "smart_exclusive",
        preserveManual,
        maxAccountsPerOverflowNode: maxOverflow,
        allowLowQuotaOverflow: true,
        skipGradeFNodes,
      });
      setBindings(out.bindings);
      setSmartOutcome(out);
      gatewayChanged();
      void reloadProfiles(assignPlatform);
      toast.ok(
        `智能分配完成：1:1 独占 ${out.exclusiveAssigned ?? 0} · 低额共享 ${
          out.sharedOverflowAssigned ?? 0
        } · 未分配 ${out.unassignedDueToCap ?? 0}`,
      );
    } catch (e) {
      toast.error("智能 1:1 独占分配失败", { detail: e });
    } finally {
      setAssigning(false);
    }
  }

  async function autoPinMachines(targetPlatform: string | null) {
    setPinning(true);
    try {
      const out = await gateway.autoPinMachineIds(targetPlatform);
      await reload();
      gatewayChanged();
      const scope = targetPlatform
        ? ASSIGNABLE_PLATFORMS.find((p) => p.id === targetPlatform)?.label ?? targetPlatform
        : "全平台";
      toast.ok(
        out.pinned > 0
          ? `${scope}已为 ${out.pinned} 个账号生成独立固定机器码（原有 ${out.alreadyPinned} 个已锁定，共 ${out.total} 个）`
          : `${scope}全部 ${out.total} 个账号均已锁定独立固定机器码`,
      );
    } catch (e) {
      toast.error("批量生成独立固定机器码失败", { detail: e });
    } finally {
      setPinning(false);
    }
  }

  async function runProbe(urlOverride?: string | null) {
    const target = urlOverride !== undefined ? urlOverride : probeUrl.trim() || null;
    setProbing(true);
    try {
      const res = await gateway.probeExitIp(target);
      setProbeRes(res);
      toast.ok(`探测完成：${res.ip || "未知 IP"}（${res.country || "?"} · ${res.latencyMs}ms）`);
    } catch (e) {
      toast.error("出口 IP 探测失败", { detail: errorText(e) });
    } finally {
      setProbing(false);
    }
  }

  const enabledNodes = useMemo(() => nodes.filter((n) => n.enabled), [nodes]);
  const healthyNodesCount = useMemo(
    () => enabledNodes.filter((n) => n.quality?.grade !== "F").length,
    [enabledNodes],
  );

  const nodeById = useMemo(() => {
    const map = new Map<string, ProxyNode>();
    for (const n of nodes) map.set(n.id, n);
    return map;
  }, [nodes]);

  const bindingsByNode = useMemo(() => {
    const map = new Map<string, AccountProxyBinding[]>();
    for (const b of bindings) {
      const arr = map.get(b.nodeId);
      if (arr) arr.push(b);
      else map.set(b.nodeId, [b]);
    }
    return map;
  }, [bindings]);

  const bindingLookup = useMemo(() => {
    const map = new Map<string, AccountProxyBinding>();
    for (const b of bindings) {
      map.set(`${b.platform.toLowerCase()}:${b.accountId}`, b);
    }
    return map;
  }, [bindings]);

  const gradeSummary = useMemo(() => {
    const counts: Record<NodeQualityGrade, number> = { S: 0, A: 0, B: 0, C: 0, F: 0 };
    for (const n of nodes) {
      if (n.quality?.grade) {
        counts[n.quality.grade] = (counts[n.quality.grade] ?? 0) + 1;
      }
    }
    return counts;
  }, [nodes]);

  const profileBreakdown = useMemo(() => {
    let high = 0;
    let standard = 0;
    let low = 0;
    for (const p of priorityProfiles) {
      if (p.valueTier === "high_value") high += 1;
      else if (p.valueTier === "standard") standard += 1;
      else if (p.valueTier === "low_quota_overflow") low += 1;
    }
    return { high, standard, low };
  }, [priorityProfiles]);

  const assignPlatformOptions = useMemo(
    () => [
      { value: "all", label: `全部 ${ASSIGNABLE_PLATFORMS.length} 渠道` },
      ...ASSIGNABLE_PLATFORMS.map((p) => ({
        value: p.id,
        label: p.label,
        meta: currentPlatformMatch?.id === p.id ? "当前页" : undefined,
      })),
    ],
    [currentPlatformMatch],
  );

  const nodeSelectOptions = useMemo(
    () => [
      { value: "", label: "跟随全局 / 直连" },
      ...nodes.map((n) => ({
        value: n.id,
        label: formatNodeSelectLabel(n),
        meta: [
          n.source === "clash_verge" && n.clashListenerPort && n.quality
            ? `Clash :${n.clashListenerPort}`
            : null,
          !n.quality ? n.region : null,
          !n.enabled ? "已停用" : null,
        ]
          .filter(Boolean)
          .join(" · ") || undefined,
        disabled: !n.enabled,
        hint: n.url,
      })),
    ],
    [nodes],
  );

  return (
    <Modal
      title="固定线路与出口 IP 体检"
      subtitle="Clash Verge 多端口集成、S/A/B/C/F 质量分级、高价值 1:1 独占分配与出口 IP 风控体检。"
      wide
      className="pxy-modal-box"
      onClose={onClose}
      footer={
        <div style={{ display: "flex", justifyContent: "flex-end", width: "100%" }}>
          <button type="button" className="btn btn-soft" onClick={onClose}>
            完成
          </button>
        </div>
      }
    >
      <div className="pxy-modal">
        <div
          style={{
            display: "flex",
            alignItems: "center",
            justifyContent: "space-between",
            gap: 12,
            padding: "10px 14px",
            borderRadius: 10,
            border: policy?.strictProxyIsolation
              ? "1px solid var(--ok-bd, rgba(45, 212, 191, 0.4))"
              : "1px solid var(--bd)",
            background: policy?.strictProxyIsolation
              ? "var(--ok-bg, rgba(45, 212, 191, 0.08))"
              : "var(--surface-2, rgba(255, 255, 255, 0.02))",
          }}
        >
          <div style={{ display: "flex", flexDirection: "column", gap: 3 }}>
            <strong style={{ fontSize: 13 }}>强隔离守卫（未绑代理节点拒绝出站）</strong>
            <span style={{ fontSize: 12, color: "var(--ink-3)" }}>
              开启后，所有账号必须绑定专属出口代理节点才允许发起推理与探测，绝不静默回退到共用全局代理或本机直连 IP。
            </span>
          </div>
          <Switch
            checked={Boolean(policy?.strictProxyIsolation)}
            disabled={savingStrict || loading}
            onChange={(next) => void toggleStrictIsolation(next)}
            label="强隔离守卫开关"
          />
        </div>

        <Segmented<Tab>
          value={tab}
          label="代理节点管理模式"
          items={[
            { value: "nodes", label: "节点池", count: nodes.length || null },
            { value: "assign", label: "批量线路分配" },
            { value: "probe", label: "出口 IP 体检" },
          ]}
          onChange={setTab}
        />

        {err ? <Banner tone="bad" title={err} /> : null}

        {loading ? (
          <div className="pxy-loading">
            <Spinner />
            <span>正在加载代理节点配置…</span>
          </div>
        ) : tab === "nodes" ? (
          <>
            {/* ── Clash Verge 智能对接卡片 ── */}
            <div className="pxy-clash-card">
              <div className="pxy-clash-head">
                <div className="pxy-clash-status">
                  <div className="pxy-clash-title-row">
                    <Icon name="gateway" size={14} />
                    <strong className="pxy-clash-title">
                      {detectingClash && !clashDetect
                        ? "正在识别本机 Clash Verge…"
                        : clashDetect?.found
                          ? `Clash Verge Rev 已识别 · 活跃订阅：${
                              clashDetect.activeProfileName || "默认订阅"
                            }`
                          : "Clash Verge 智能对接（未检测到配置目录）"}
                    </strong>
                    {clashDetect?.found ? (
                      <span
                        className={`pxy-ctrl-badge ${
                          clashDetect.controllerReachable ? "is-live" : "is-file"
                        }`}
                      >
                        {clashDetect.controllerReachable ? "控制器在线" : "仅读取配置"}
                      </span>
                    ) : null}
                  </div>
                  {clashDetect?.found ? (
                    <div className="pxy-clash-metrics mono">
                      <span>现有多端口监听：{clashDetect.existingListeners.length} 个</span>
                      <span>·</span>
                      <span>真实节点：{clashDetect.proxies.length} 个</span>
                      {clashDetect.mixedPort ? (
                        <>
                          <span>·</span>
                          <span>混合端口 :{clashDetect.mixedPort}</span>
                        </>
                      ) : null}
                    </div>
                  ) : clashDetect?.notes?.length ? (
                    <div className="pxy-clash-note">{clashDetect.notes[0]}</div>
                  ) : null}
                </div>

                <div className="pxy-clash-tools">
                  <button
                    type="button"
                    className="btn btn-sm btn-soft"
                    disabled={detectingClash}
                    title="重新识别本机 Clash Verge 配置"
                    onClick={() => void detectClash()}
                  >
                    {detectingClash ? <Spinner /> : <Icon name="refresh" size={12} />}
                  </button>
                  <button
                    type="button"
                    className="btn btn-sm btn-soft"
                    onClick={() => setShowCustomDir((v) => !v)}
                  >
                    <Icon name="folder" size={12} />
                    <span>自定义目录</span>
                  </button>
                </div>
              </div>

              {showCustomDir ? (
                <div className="pxy-clash-dir-row">
                  <input
                    className="input mono"
                    placeholder="留空自动探测，或填入 Clash Verge 配置目录绝对路径"
                    value={customDir}
                    onChange={(e) => setCustomDir(e.target.value)}
                  />
                  <button
                    type="button"
                    className="btn btn-sm btn-soft"
                    disabled={detectingClash}
                    onClick={() => void detectClash(customDir)}
                  >
                    {detectingClash ? <Spinner /> : "重新识别"}
                  </button>
                </div>
              ) : null}

              <div className="pxy-clash-acts">
                {clashDetect && clashDetect.existingListeners.length > 0 ? (
                  <button
                    type="button"
                    className="btn btn-sm btn-primary"
                    disabled={importingClash}
                    onClick={() => void importClashNodes()}
                  >
                    {importingClash ? <Spinner /> : <Icon name="download" size={12} />}
                    <span>
                      一键导入 Clash Verge 多端口节点（{clashDetect.existingListeners.length} 个）
                    </span>
                  </button>
                ) : null}
                <button
                  type="button"
                  className="btn btn-sm btn-soft"
                  onClick={() => setShowListenerDrawer((v) => !v)}
                >
                  <Icon
                    name="chevron"
                    size={11}
                    className={`prov-manual-chev${showListenerDrawer ? " is-open" : ""}`}
                  />
                  <span>生成/补齐多端口监听配置</span>
                </button>
              </div>

              {showListenerDrawer ? (
                <div className="pxy-clash-drawer">
                  <div className="pxy-clash-drawer-grid">
                    <label className="pxy-mini-field">
                      <span>写入策略</span>
                      <select
                        className="ka-select"
                        value={listenerStrategy}
                        onChange={(e) => setListenerStrategy(e.target.value as ListenerStrategy)}
                      >
                        <option value="merge">Merge YAML</option>
                        <option value="script">Script.js</option>
                      </select>
                    </label>
                    <label className="pxy-mini-field">
                      <span>监听类型</span>
                      <select
                        className="ka-select mono"
                        value={listenerType}
                        onChange={(e) => setListenerType(e.target.value as ListenerType)}
                      >
                        <option value="socks">socks</option>
                        <option value="mixed">mixed</option>
                        <option value="http">http</option>
                      </select>
                    </label>
                    <label className="pxy-mini-field">
                      <span>起始端口</span>
                      <input
                        type="number"
                        className="ka-select mono pxy-port-input"
                        min={1024}
                        max={65000}
                        value={basePort}
                        onChange={(e) => setBasePort(e.target.value)}
                      />
                    </label>
                  </div>

                  <div className="pxy-clash-drawer-acts">
                    <button
                      type="button"
                      className="btn btn-sm btn-soft"
                      disabled={applyingListeners || rollingBackListeners}
                      onClick={() => void runApplyListeners(true)}
                    >
                      {applyingListeners ? <Spinner /> : "预览配置"}
                    </button>
                    <button
                      type="button"
                      className="btn btn-sm btn-primary"
                      disabled={applyingListeners || rollingBackListeners}
                      onClick={() => void runApplyListeners(false)}
                    >
                      {applyingListeners ? <Spinner /> : "写入并热重载"}
                    </button>
                    <button
                      type="button"
                      className="btn btn-sm btn-soft"
                      disabled={applyingListeners || rollingBackListeners}
                      onClick={() => void rollbackListeners()}
                    >
                      {rollingBackListeners ? <Spinner /> : <Icon name="undo" size={12} />}
                      <span>回滚上次写入</span>
                    </button>
                  </div>

                  {listenerOutcome ? (
                    <div className="pxy-yaml-box">
                      <div className="pxy-yaml-head">
                        <span className="truncate" title={listenerOutcome.message}>
                          {listenerOutcome.message}
                        </span>
                        <button
                          type="button"
                          className="btn btn-sm btn-soft"
                          onClick={() => void copyYamlPreview()}
                        >
                          <Icon name={copiedYaml ? "check" : "copy"} size={11} />
                          <span>{copiedYaml ? "已复制" : "复制 YAML"}</span>
                        </button>
                      </div>
                      <pre className="pxy-yaml-pre mono">{listenerOutcome.yamlPreview}</pre>
                    </div>
                  ) : null}
                </div>
              ) : null}
            </div>

            {/* ── 手动添加节点 ── */}
            <div className="pxy-add-grid">
              <input
                className="input"
                placeholder="节点名（如 JP-01）"
                value={name}
                onChange={(e) => setName(e.target.value)}
              />
              <input
                className="input mono"
                placeholder="http://127.0.0.1:7890 或 socks5://..."
                value={url}
                onChange={(e) => setUrl(e.target.value)}
              />
              <input
                className="input"
                placeholder="地区（可选）"
                value={region}
                onChange={(e) => setRegion(e.target.value)}
              />
              <button
                type="button"
                className="btn btn-primary"
                disabled={saving || !name.trim() || !url.trim()}
                onClick={() => void addNode()}
              >
                {saving ? <Spinner /> : "添加"}
              </button>
            </div>

            {/* ── 节点质量体检工具栏 ── */}
            <div className="pxy-eval-bar">
              <button
                type="button"
                className="btn btn-sm btn-primary"
                disabled={evaluatingAll || nodes.length === 0}
                onClick={() => void evaluateAllNodes()}
              >
                {evaluatingAll ? <Spinner /> : <Icon name="shield" size={12} />}
                <span>
                  {evaluatingAll ? "正在并发质量体检…" : "全量质量体检 (S/A/B/C/F)"}
                </span>
              </button>
              <div className="pxy-grade-summary mono">
                {GRADE_ORDER.map((g) => (
                  <span key={g} className={`pxy-grade-pill is-${g.toLowerCase()}`}>
                    {g}: {gradeSummary[g]}
                  </span>
                ))}
              </div>
            </div>

            {/* ── 增强节点列表 ── */}
            {nodes.length === 0 ? (
              <Banner
                tone="info"
                title="暂无代理节点"
                hint="可一键从上方 Clash Verge 导入多端口节点，或手动添加 HTTP / SOCKS5 节点后进行 S/A/B/C/F 质量体检。"
              />
            ) : (
              <div className="pxy-list">
                {nodes.map((node) => {
                  const q = node.quality ?? null;
                  const purity = q ? purityMeta(q.purity) : null;
                  const nodeBindings = bindingsByNode.get(node.id) ?? [];
                  const bindCount = nodeBindings.length;
                  const isSharedLoad =
                    bindCount > 1 ||
                    nodeBindings.some((b) => b.allocationMode === "shared_overflow");
                  const loadLabel =
                    bindCount === 0
                      ? "空闲"
                      : isSharedLoad
                        ? `共享 ${bindCount} 账号`
                        : "独占 1/1";
                  const loadCls =
                    bindCount === 0
                      ? "is-idle"
                      : isSharedLoad
                        ? "is-shared"
                        : "is-exclusive";
                  const svcEntries: Array<{ key: string; label: string; ok: boolean | null | undefined }> = q
                    ? [
                        { key: "openai", label: "OAI", ok: q.services.openai },
                        { key: "claude", label: "Claude", ok: q.services.claude },
                        { key: "google", label: "Google", ok: q.services.google },
                        { key: "cursor", label: "Cursor", ok: q.services.cursor },
                        { key: "cn", label: "CN", ok: q.services.cn },
                      ].filter((s) => s.ok !== null && s.ok !== undefined)
                    : [];

                  return (
                    <div key={node.id} className="pxy-row">
                      <div className="pxy-row-main">
                        <div className="pxy-row-title">
                          {q ? (
                            <span
                              className={`pxy-grade-pill is-${q.grade.toLowerCase()} mono`}
                              title={q.summary || `评分 ${q.score}`}
                            >
                              {q.grade} · {q.score}分
                            </span>
                          ) : null}
                          <span className="truncate">{node.name}</span>
                          {node.source === "clash_verge" ? (
                            <span className="pxy-src-pill mono">
                              Clash Verge
                              {node.clashListenerPort ? ` :${node.clashListenerPort}` : ""}
                            </span>
                          ) : null}
                          {!q && node.region ? <span className="badge">{node.region}</span> : null}
                          <span className={`pxy-load-pill ${loadCls}`}>{loadLabel}</span>
                          {!node.enabled ? <span className="badge">已停用</span> : null}
                        </div>

                        {q ? (
                          <div className="pxy-quality-line">
                            {q.latencyMs != null ? (
                              <span className="pxy-q-meta mono">{q.latencyMs}ms</span>
                            ) : null}
                            {q.exitIp || q.country ? (
                              <span className="pxy-q-meta mono">
                                {[q.country, q.exitIp].filter(Boolean).join(" · ")}
                              </span>
                            ) : null}
                            {purity ? (
                              <span className={`pxy-purity-pill ${purity.cls}`}>
                                {purity.label}
                              </span>
                            ) : null}
                            {svcEntries.length > 0 ? (
                              <span className="pxy-svc-list">
                                {svcEntries.map((s) => (
                                  <span
                                    key={s.key}
                                    className={`pxy-svc-pill ${s.ok ? "is-ok" : "is-bad"}`}
                                  >
                                    {s.label} {s.ok ? "✓" : "✗"}
                                  </span>
                                ))}
                              </span>
                            ) : null}
                          </div>
                        ) : null}

                        <div className="mono pxy-row-url truncate" title={node.url}>
                          {node.url}
                        </div>
                      </div>

                      <div className="pxy-row-acts">
                        <button
                          type="button"
                          className="btn btn-sm btn-soft"
                          disabled={evaluatingNodeId === node.id || evaluatingAll}
                          title="重新评估该节点的延迟、纯净度、目标服务可用性与 S/A/B/C/F 评级"
                          onClick={() => void evaluateSingleNode(node)}
                        >
                          {evaluatingNodeId === node.id ? <Spinner /> : "体检"}
                        </button>
                        <button
                          type="button"
                          className="btn btn-sm btn-soft"
                          disabled={testingId === node.id}
                          onClick={() => void testNode(node)}
                        >
                          {testingId === node.id ? <Spinner /> : "测试"}
                        </button>
                        <button
                          type="button"
                          className="btn btn-sm btn-soft"
                          onClick={() => void toggleNode(node)}
                        >
                          {node.enabled ? "停用" : "启用"}
                        </button>
                        <button
                          type="button"
                          className="btn btn-sm btn-soft"
                          aria-label={`删除 ${node.name}`}
                          onClick={() => void removeNode(node)}
                        >
                          <Icon name="trash" size={13} />
                        </button>
                      </div>
                    </div>
                  );
                })}
              </div>
            )}
          </>
        ) : tab === "assign" ? (
          <>
            {/* ── 智能分层分配区 ── */}
            <div className="pxy-smart-card">
              <div className="pxy-smart-stats">
                <span className="pxy-smart-chip is-high">
                  高价值账号 <strong>{profileBreakdown.high}</strong> 个
                </span>
                <span className="pxy-smart-chip is-std">
                  标准账号 <strong>{profileBreakdown.standard}</strong> 个
                </span>
                <span className="pxy-smart-chip is-low">
                  低额/免费溢出池 <strong>{profileBreakdown.low}</strong> 个
                </span>
                <span className="pxy-smart-chip is-nodes">
                  可用健康节点 <strong>{healthyNodesCount}</strong> 个
                </span>
              </div>

              <div className="pxy-smart-explain">
                <Icon name="info" size={13} />
                <span>
                  优先为高价值与高额度账号 1:1 独占 S/A 级纯净节点（海外通道自动避开
                  HK/CN）；仅当账号数超过节点数时，才让低额度/免费号在溢出节点受控共享。
                </span>
              </div>

              <div className="pxy-smart-controls">
                <Select<string>
                  value={assignPlatform}
                  onChange={setAssignPlatform}
                  label="分配范围"
                  size="sm"
                  className="pxy-plat-select"
                  options={assignPlatformOptions}
                />

                <label className="pxy-inline-ctl">
                  <span>单溢出节点共享上限</span>
                  <select
                    className="ka-select mono"
                    value={maxOverflow}
                    onChange={(e) => setMaxOverflow(Number(e.target.value))}
                  >
                    {OVERFLOW_LIMIT_OPTIONS.map((n) => (
                      <option key={n} value={n}>
                        {n} 账号
                      </option>
                    ))}
                  </select>
                </label>

                <label className="pxy-check-ctl">
                  <input
                    type="checkbox"
                    className="tick"
                    checked={preserveManual}
                    onChange={(e) => setPreserveManual(e.target.checked)}
                  />
                  <span>保留手动绑定</span>
                </label>

                <label className="pxy-check-ctl">
                  <input
                    type="checkbox"
                    className="tick"
                    checked={skipGradeFNodes}
                    onChange={(e) => setSkipGradeFNodes(e.target.checked)}
                  />
                  <span>跳过 F 级死节点</span>
                </label>
              </div>

              <div className="pxy-smart-acts">
                <button
                  type="button"
                  className="btn btn-sm btn-primary"
                  disabled={assigning || pinning || enabledNodes.length === 0}
                  onClick={() => void runSmartAssign()}
                >
                  {assigning ? <Spinner /> : <Icon name="shield" size={12} />}
                  <span>{assigning ? "正在智能分配…" : "一键智能 1:1 独占分配"}</span>
                </button>
                <button
                  type="button"
                  className="btn btn-sm btn-soft"
                  disabled={pinning || assigning}
                  onClick={() => void autoPinMachines(assignPlatform === "all" ? null : assignPlatform)}
                  title="为尚未锁定机器码的账号一键生成 64 位独立固定机器码，防止多号关联"
                >
                  {pinning ? <Spinner /> : <Icon name="lock" size={12} />}
                  <span>一键锁定独立固定机器码</span>
                </button>
              </div>

              {smartOutcome ? (
                <div className="pxy-smart-outcome">
                  <div className="pxy-smart-outcome-row mono">
                    <span className="pxy-alloc-pill is-exclusive">
                      1:1 独占：{smartOutcome.exclusiveAssigned ?? 0}
                    </span>
                    <span className="pxy-alloc-pill is-shared">
                      低额共享：{smartOutcome.sharedOverflowAssigned ?? 0}
                    </span>
                    <span className="pxy-alloc-pill is-unbound">
                      未分配：{smartOutcome.unassignedDueToCap ?? 0}
                    </span>
                  </div>
                  {(smartOutcome.warnings?.length ?? 0) > 0 ? (
                    <div className="pxy-smart-warnings">
                      {smartOutcome.warnings!.map((w, idx) => (
                        <div key={idx} className="pxy-smart-warn-strip">
                          <Icon name="alert" size={12} />
                          <span>{w}</span>
                        </div>
                      ))}
                    </div>
                  ) : null}
                </div>
              ) : null}
            </div>

            {enabledNodes.length === 0 ? (
              <Banner tone="warn" title="没有启用中的代理节点，请先在「节点池」添加或从 Clash Verge 导入节点。" />
            ) : null}

            {/* ── 账号优先级与分配明细表 ── */}
            {loadingProfiles ? (
              <div className="pxy-loading">
                <Spinner />
                <span>正在计算账号价值优先级与绑定状态…</span>
              </div>
            ) : priorityProfiles.length === 0 ? (
              <Banner tone="info" title="当前范围暂无账号" />
            ) : (
              <div className="pxy-profile-table-wrap">
                <div className="pxy-profile-head">
                  <span>渠道 / 账号</span>
                  <span>分级</span>
                  <span>余量</span>
                  <span>优先级</span>
                  <span>模式</span>
                  <span>绑定节点</span>
                </div>
                <div className="pxy-profile-list">
                  {priorityProfiles.map((prof) => {
                    const b = bindingLookup.get(
                      `${prof.platform.toLowerCase()}:${prof.accountId}`,
                    );
                    const boundNode = b ? nodeById.get(b.nodeId) : undefined;
                    const tier = tierMeta(prof.valueTier);
                    const alloc = allocModeMeta(b?.allocationMode);
                    const platLabel =
                      platformLabelMap.get(prof.platform.toLowerCase()) ?? prof.platform;
                    return (
                      <div
                        key={`${prof.platform}:${prof.accountId}`}
                        className="pxy-profile-row"
                        title={prof.reason}
                      >
                        <div className="pxy-prof-acct">
                          <span className="pxy-plat-tag">{platLabel}</span>
                          <span
                            className="truncate pxy-prof-label"
                            title={shownEmail(prof.label, masked)}
                          >
                            {shownEmail(prof.label, masked)}
                          </span>
                        </div>
                        <span className={`pxy-tier-pill ${tier.cls}`}>{tier.label}</span>
                        <span className="pxy-prof-num mono">
                          {prof.remainingQuotaPct != null
                            ? `${Math.round(prof.remainingQuotaPct)}%`
                            : "-"}
                        </span>
                        <span className="pxy-prof-num mono">{prof.score}</span>
                        <span className={`pxy-alloc-pill ${alloc.cls}`}>{alloc.label}</span>
                        <div className="pxy-prof-node">
                          {boundNode?.quality ? (
                            <span
                              className={`pxy-grade-pill is-${boundNode.quality.grade.toLowerCase()} mono`}
                            >
                              {boundNode.quality.grade}
                            </span>
                          ) : null}
                          <Select<string>
                            value={b?.nodeId ?? ""}
                            onChange={(val) => void bindOne(prof.platform, prof.accountId, val)}
                            label={`${prof.label} 出口线路`}
                            size="sm"
                            className="pxy-prof-select"
                            options={nodeSelectOptions}
                          />
                        </div>
                      </div>
                    );
                  })}
                </div>
              </div>
            )}
          </>
        ) : (
          <div className="pxy-probe">
            <div className="pxy-probe-bar">
              <input
                type="text"
                className="input mono pxy-probe-input"
                placeholder="留空探测本机直连，或填代理地址如 http://127.0.0.1:7897"
                spellCheck={false}
                value={probeUrl}
                onChange={(e) => setProbeUrl(e.target.value)}
              />
              <button
                type="button"
                className="btn btn-primary"
                disabled={probing}
                onClick={() => void runProbe()}
              >
                {probing ? <Spinner /> : "探测出口 IP"}
              </button>
            </div>

            {enabledNodes.length > 0 ? (
              <div className="pxy-probe-quick">
                <span className="pxy-probe-label">速测节点：</span>
                <button
                  type="button"
                  className="ti-key is-sm"
                  disabled={probing}
                  onClick={() => {
                    setProbeUrl("");
                    void runProbe(null);
                  }}
                >
                  本机直连
                </button>
                {enabledNodes.map((n) => (
                  <button
                    key={n.id}
                    type="button"
                    className="ti-key is-sm"
                    disabled={probing}
                    onClick={() => {
                      setProbeUrl(n.url);
                      void runProbe(n.url);
                    }}
                  >
                    {n.quality ? `[${n.quality.grade}] ` : ""}
                    {n.name}
                    {n.region ? ` (${n.region})` : ""}
                  </button>
                ))}
              </div>
            ) : null}

            {probeRes ? (
              <div className="pxy-probe-res">
                <div className="pxy-probe-kv">
                  <span>
                    <strong>出口 IP：</strong>
                    <code className="mono">{probeRes.ip || "—"}</code>
                  </span>
                  <span>
                    <strong>地区：</strong>
                    <code className="mono">{probeRes.country || "—"}</code>
                  </span>
                  <span>
                    <strong>机房：</strong>
                    <code className="mono">{probeRes.colo || "—"}</code>
                  </span>
                  <span>
                    <strong>延迟：</strong>
                    <code className="mono">{probeRes.latencyMs}ms</code>
                  </span>
                </div>
                <div className="pxy-probe-risk">
                  <span className={`pxy-risk-tag is-${probeRes.riskLevel.toLowerCase()}`}>
                    {probeRes.riskLevel.toUpperCase()}
                  </span>
                  <span>{probeRes.riskHint}</span>
                </div>
              </div>
            ) : (
              <Banner
                tone="info"
                title="点击上方按钮探测出口 IP 与风控地区"
                hint="检测当前出口是否位于受限地区（如 CN/HK/RU），避免 Antigravity / ChatGPT / Claude 触发区域拦截或封号。"
              />
            )}
          </div>
        )}
      </div>
    </Modal>
  );
}
