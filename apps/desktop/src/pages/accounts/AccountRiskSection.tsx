/**
 * 单号风控隔离小节：固定代理出口线路 + 64 位固定机器码绑定。
 *
 * 统一内嵌于 Cursor / ChatGPT / 设备类（Antigravity / Claude / Kiro / Grok / ZCode / Qoder）与供应商详情抽屉，
 * 避免用户在多处散落菜单之间来回切换。全量复用系统标准 `.input`、`Select` 与 `var(--color-line)`。
 */
import { useCallback, useEffect, useMemo, useState } from "react";
import { DEFAULT_ROUTING_POLICY } from "../../gateway/routingPolicy";
import { errorText, gateway } from "../../ipc/api";
import type { AccountProxyBinding, ProxyNode, RoutingPolicy } from "../../ipc/types";
import { channelMeta } from "../../registry/channels";
import { gatewayChanged } from "../../relay/gatewayBus";
import { Icon, Spinner } from "../../ui/primitives";
import { Select, type SelectOption } from "../../ui/Select";
import { toast } from "../../ui/toast";
import { DrawerSection } from "./ChatGptProviderParts";

function randomHex64(): string {
  const arr = new Uint8Array(32);
  crypto.getRandomValues(arr);
  return Array.from(arr, (b) => b.toString(16).padStart(2, "0")).join("");
}

export function AccountRiskSection({
  platform,
  accountId,
  accountLabel,
}: {
  platform: string;
  accountId: string;
  /** 机器码映射键（后端按小写 label/email 匹配）。 */
  accountLabel: string;
}) {
  const plat = platform.trim().toLowerCase();
  const isBuiltinPool = channelMeta(plat)?.group === "pools";
  const pinKey = accountLabel.trim().toLowerCase();
  const idKey = accountId.trim().toLowerCase();
  const pinCandidateKeys = useMemo(() => {
    const keys: string[] = [];
    const push = (k: string) => {
      if (k && !keys.includes(k)) keys.push(k);
    };
    push(pinKey);
    if (pinKey) push(`${plat}:${pinKey}`);
    push(idKey);
    if (idKey) push(`${plat}:${idKey}`);
    if (accountId && accountId !== idKey) push(accountId);
    return keys;
  }, [pinKey, idKey, plat, accountId]);

  const resolvePin = useCallback(
    (pins?: Record<string, string>): string => {
      if (!pins) return "";
      for (const k of pinCandidateKeys) {
        const v = pins[k];
        if (v && v.trim()) return v.trim();
      }
      return "";
    },
    [pinCandidateKeys],
  );

  const [nodes, setNodes] = useState<ProxyNode[]>([]);
  const [bindings, setBindings] = useState<AccountProxyBinding[]>([]);
  const [policy, setPolicy] = useState<RoutingPolicy>(DEFAULT_ROUTING_POLICY);
  const [machineDraft, setMachineDraft] = useState("");
  const [loading, setLoading] = useState(true);
  const [savingProxy, setSavingProxy] = useState(false);
  const [savingPin, setSavingPin] = useState(false);

  const load = useCallback(async () => {
    setLoading(true);
    try {
      const [n, b, p] = await Promise.all([
        gateway.proxyNodesList().catch(() => [] as ProxyNode[]),
        gateway.accountProxyBindingsList().catch(() => [] as AccountProxyBinding[]),
        gateway.getRoutingPolicy().catch(() => DEFAULT_ROUTING_POLICY),
      ]);
      setNodes(n);
      setBindings(b);
      const merged = { ...DEFAULT_ROUTING_POLICY, ...p };
      setPolicy(merged);
      setMachineDraft(resolvePin(merged.accountMachinePins));
    } finally {
      setLoading(false);
    }
  }, [resolvePin]);

  useEffect(() => {
    void load();
  }, [load]);

  const boundBinding = useMemo(() => {
    const exact = bindings.find(
      (b) => b.accountId === accountId && b.platform.toLowerCase() === plat,
    );
    if (exact) return exact;
    if (isBuiltinPool) {
      return bindings.find(
        (b) => b.accountId === accountId && b.platform.toLowerCase() === "provider",
      );
    }
    return undefined;
  }, [bindings, plat, isBuiltinPool, accountId]);

  const boundNodeId = boundBinding?.nodeId ?? "";

  const currentPin = useMemo(
    () => resolvePin(policy.accountMachinePins),
    [policy.accountMachinePins, resolvePin],
  );

  const proxyOptions = useMemo<SelectOption<string>[]>(() => {
    const opts: SelectOption<string>[] = [
      { value: "", label: "跟随全局代理 / 直连", meta: "默认" },
    ];
    for (const n of nodes) {
      if (!n.enabled && n.id !== boundNodeId) continue;
      opts.push({
        value: n.id,
        label: n.name,
        text: `${n.name} ${n.region ?? ""} ${n.url}`,
        meta: [n.region, !n.enabled ? "已停用" : null].filter(Boolean).join(" · ") || undefined,
        hint: n.url,
        disabled: !n.enabled && n.id !== boundNodeId,
      });
    }
    return opts;
  }, [nodes, boundNodeId]);

  async function onSelectProxy(nextNodeId: string) {
    setSavingProxy(true);
    try {
      let updated = await gateway.accountProxyBind(platform, accountId, nextNodeId || null);
      if (isBuiltinPool && boundBinding && boundBinding.platform.toLowerCase() === "provider") {
        updated = await gateway.accountProxyBind("provider", accountId, null);
      }
      setBindings(updated);
      gatewayChanged();
      const chosen = nodes.find((n) => n.id === nextNodeId);
      toast.ok(chosen ? `已绑定固定线路「${chosen.name}」` : "已恢复跟随全局代理 / 直连");
    } catch (err) {
      toast.error("更新固定线路失败", { detail: errorText(err) });
    } finally {
      setSavingProxy(false);
    }
  }

  async function saveMachinePin(nextRaw: string) {
    const cleaned = nextRaw.trim().toLowerCase();
    if (cleaned && !/^[0-9a-f]{16,128}$/.test(cleaned)) {
      toast.error("固定机器码需为 16–128 位十六进制字符（建议点「生成」创建 64 位）");
      return;
    }
    setSavingPin(true);
    try {
      const nextPins = { ...(policy.accountMachinePins ?? {}) };
      if (cleaned) {
        nextPins[pinKey || idKey] = cleaned;
      } else {
        for (const k of pinCandidateKeys) delete nextPins[k];
      }
      const saved = await gateway.setRoutingPolicy({ ...policy, accountMachinePins: nextPins });
      const merged = { ...DEFAULT_ROUTING_POLICY, ...saved };
      setPolicy(merged);
      setMachineDraft(resolvePin(merged.accountMachinePins));
      gatewayChanged();
      toast.ok(cleaned ? "已锁定该账号的固定机器码" : "已解除该账号的固定机器码");
    } catch (err) {
      toast.error("保存固定机器码失败", { detail: errorText(err) });
    } finally {
      setSavingPin(false);
    }
  }

  return (
    <DrawerSection
      title="固定线路与风控隔离"
      aside={loading ? "读取中…" : currentPin || boundNodeId ? "已启用单号隔离" : "默认跟随全局"}
    >
      <div className="acct-risk-box">
        <div className="acct-risk-row">
          <span className="acct-risk-k">固定出口线路</span>
          <div className="acct-risk-v">
            <Select<string>
              value={boundNodeId}
              options={proxyOptions}
              onChange={(v) => void onSelectProxy(v)}
              label="固定出口线路"
              size="sm"
              disabled={loading || savingProxy}
              className="acct-risk-select"
            />
          </div>
        </div>

        <div className="acct-risk-row is-stack">
          <div className="acct-risk-head">
            <span className="acct-risk-k">64 位固定机器码</span>
            {currentPin ? <span className="acct-risk-badge">已锁定</span> : null}
          </div>
          <div className="acct-risk-pin">
            <input
              type="text"
              className="input mono acct-risk-input"
              placeholder="留空不锁，点「生成」创建 64 位指纹"
              spellCheck={false}
              value={machineDraft}
              disabled={loading || savingPin}
              onChange={(e) => setMachineDraft(e.target.value)}
            />
            <button
              type="button"
              className="btn btn-sm btn-soft"
              disabled={loading || savingPin}
              onClick={() => setMachineDraft(randomHex64())}
              title="随机生成 64 位十六进制机器码"
            >
              生成
            </button>
            <button
              type="button"
              className="btn btn-sm btn-primary"
              disabled={loading || savingPin || machineDraft.trim().toLowerCase() === currentPin}
              onClick={() => void saveMachinePin(machineDraft)}
            >
              {savingPin ? <Spinner /> : "锁定"}
            </button>
            {currentPin ? (
              <button
                type="button"
                className="btn btn-sm btn-quiet"
                disabled={loading || savingPin}
                onClick={() => void saveMachinePin("")}
                title="解除该账号的固定机器码"
              >
                <Icon name="close" size={12} />
                解除
              </button>
            ) : null}
          </div>
        </div>
        <p className="cgp-none">
          为该账号锁定独立出口线路与稳定机器码，OAuth 续期与推理流量全程走同一出口，降低风控风险。
        </p>
      </div>
    </DrawerSection>
  );
}
