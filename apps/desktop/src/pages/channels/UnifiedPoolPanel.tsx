/**
 * 网关选号 / 聚合号池面板（接入 Tab 3）：
 *
 * 专注于全平台账号参战勾选矩阵（`gateway.poolOverview()`）：按平台分组展示账号库全部已有账号，
 * 支持「全选可用 / 取消全选 / 清除冷却」，单号勾选即生效（免手动建通道）。
 * 网关启停归口左侧栏底座，路由策略开关归口「模型分配」面板，避免跨页重复控件。
 */
import { useCallback, useEffect, useMemo, useState } from "react";
import { errorText, gateway } from "../../ipc/api";
import type { ProxyNode, UnifiedPlatformPool, UnifiedPoolAccount } from "../../ipc/types";
import { FORMAT_POOL_IDS, routeForChannel } from "../../registry/channels";
import { ChannelLogo } from "../../relay/ChannelPicker";
import { gatewayChanged, onGatewayChanged } from "../../relay/gatewayBus";
import { go, type Route } from "../../shell/nav";
import { Empty, Icon, Spinner } from "../../ui/primitives";
import { shownEmail, useEmailMask } from "../../ui/privacy";
import { toast } from "../../ui/toast";

export function UnifiedPoolPanel({
  reloadSignal = 0,
  onGo,
}: {
  reloadSignal?: number;
  hideGatewayBar?: boolean;
  onGo: (r: Route) => void;
}) {
  const [masked] = useEmailMask();
  const [pools, setPools] = useState<UnifiedPlatformPool[]>([]);
  const [nodes, setNodes] = useState<ProxyNode[]>([]);
  const [loading, setLoading] = useState(true);
  const [busyKey, setBusyKey] = useState<string | null>(null);
  const [search, setSearch] = useState("");
  const [showEmpty, setShowEmpty] = useState(false);

  const load = useCallback(async (silent = false) => {
    if (!silent) setLoading(true);
    try {
      const [ov, n] = await Promise.all([
        gateway.poolOverview(),
        gateway.proxyNodesList().catch(() => [] as ProxyNode[]),
      ]);
      setPools(ov);
      setNodes(n);
    } catch (err) {
      if (!silent) toast.error("加载聚合号池失败", { detail: errorText(err) });
    } finally {
      if (!silent) setLoading(false);
    }
  }, []);

  useEffect(() => {
    void load(false);
  }, [load, reloadSignal]);

  useEffect(() => onGatewayChanged(() => void load(true)), [load]);

  const nodeNameMap = useMemo(() => {
    const map = new Map<string, string>();
    for (const n of nodes) map.set(n.id, n.region ? `${n.name} (${n.region})` : n.name);
    return map;
  }, [nodes]);

  async function toggleAccount(pool: UnifiedPlatformPool, acct: UnifiedPoolAccount) {
    const key = `${pool.platform}:${acct.id}`;
    setBusyKey(key);
    try {
      await gateway.poolToggleAccount(pool.platform, acct.id, !acct.enrolled);
      await load(true);
      gatewayChanged();
    } catch (err) {
      toast.error("更新账号参战状态失败", { detail: errorText(err) });
    } finally {
      setBusyKey(null);
    }
  }

  async function setMembers(pool: UnifiedPlatformPool, accountIds: string[], msg: string) {
    const key = `batch:${pool.platform}`;
    setBusyKey(key);
    try {
      await gateway.poolSetMembers(pool.platform, accountIds);
      await load(true);
      gatewayChanged();
      toast.ok(msg);
    } catch (err) {
      toast.error("批量更新号池失败", { detail: errorText(err) });
    } finally {
      setBusyKey(null);
    }
  }

  async function resetCooling(pool: UnifiedPlatformPool) {
    const key = `reset:${pool.platform}`;
    setBusyKey(key);
    try {
      try {
        await gateway.platformResetLane(pool.platform);
      } catch {
        await gateway.channelResetLane(pool.channelId);
      }
      await load(true);
      gatewayChanged();
      toast.ok(`已清除「${pool.label}」的冷却与耗尽记录`);
    } catch (err) {
      toast.error(`清除「${pool.label}」冷却失败`, { detail: errorText(err) });
    } finally {
      setBusyKey(null);
    }
  }

  const stats = useMemo(() => {
    let totalAccounts = 0;
    let enrolledAccounts = 0;
    let readyPools = 0;
    let nonEmptyPools = 0;
    for (const p of pools) {
      totalAccounts += p.totalCount;
      enrolledAccounts += p.enrolledCount;
      if (p.ready) readyPools += 1;
      if (p.totalCount > 0) nonEmptyPools += 1;
    }
    return { totalAccounts, enrolledAccounts, readyPools, nonEmptyPools };
  }, [pools]);

  const rawPoolMap = useMemo(() => new Map(pools.map((p) => [p.platform, p])), [pools]);

  const query = search.trim().toLowerCase();
  const visiblePools = useMemo(() => {
    return pools
      .map((pool) => {
        if (!query) return pool;
        const poolHit =
          pool.label.toLowerCase().includes(query) ||
          pool.platform.toLowerCase().includes(query) ||
          pool.channelId.toLowerCase().includes(query);
        if (poolHit) return pool;
        const matchedAccounts = pool.accounts.filter(
          (a) =>
            a.label.toLowerCase().includes(query) ||
            (a.tier ?? "").toLowerCase().includes(query),
        );
        return matchedAccounts.length > 0 ? { ...pool, accounts: matchedAccounts } : null;
      })
      .filter((p): p is UnifiedPlatformPool => {
        if (!p) return false;
        if (query) return true;
        if (showEmpty || stats.nonEmptyPools === 0) return true;
        return p.totalCount > 0;
      });
  }, [pools, query, showEmpty, stats.nonEmptyPools]);

  const hiddenEmptyCount = Math.max(0, pools.length - stats.nonEmptyPools);

  return (
    <div className="upool">
      {/* 工具条：搜索 + 参战汇总 + 显示空平台开关 */}
      <div className="upool-tools">
        <label className="ti-search upool-search">
          <Icon name="search" size={13} />
          <input
            value={search}
            placeholder="搜索平台或账号"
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
        <span className="upool-tip">
          {`${stats.enrolledAccounts}/${stats.totalAccounts} 号参战 · ${stats.readyPools} 平台就绪 · 勾选即生效，无需手动建通道。`}
        </span>
        {hiddenEmptyCount > 0 && !query ? (
          <button
            type="button"
            className="ti-key is-sm is-quiet"
            onClick={() => setShowEmpty((v) => !v)}
          >
            {showEmpty ? "隐藏空平台" : `显示全部平台 (+${hiddenEmptyCount})`}
          </button>
        ) : null}
      </div>

      {loading && pools.length === 0 ? (
        <div className="upool-loading">
          <Spinner />
          <span>正在加载全平台聚合号池…</span>
        </div>
      ) : visiblePools.length === 0 ? (
        <Empty
          icon="accounts"
          title={query ? "没有匹配的平台或账号" : "账号库还没有可用号源"}
          action={
            query ? (
              <button type="button" className="btn btn-sm" onClick={() => setSearch("")}>
                清空搜索
              </button>
            ) : (
              <button type="button" className="btn btn-primary" onClick={() => onGo(go("accounts"))}>
                <Icon name="plus" size={14} />
                前往账号页导入号源
              </button>
            )
          }
        >
          {query ? "换个关键词试试。" : "在「账号」页导入任意平台账号后，这里可直接勾选参战。"}
        </Empty>
      ) : (
        <div className="upool-grid">
          {visiblePools.map((pool) => {
            const isCursor = pool.platform === "cursor";
            const isFormatPool = FORMAT_POOL_IDS.has(pool.platform);
            const fullPool = rawPoolMap.get(pool.platform) ?? pool;
            const usableIds = fullPool.accounts
              .filter((a) => (isFormatPool ? a.usable : a.enabled && a.usable))
              .map((a) => a.id);
            const batchBusy = busyKey === `batch:${pool.platform}`;
            const resetBusy = busyKey === `reset:${pool.platform}`;
            const accountRoute = routeForChannel(pool.platform, pool.channelId);

            return (
              <article key={pool.platform} className={`upool-card${pool.ready ? " is-ready" : ""}`}>
                <header className="upool-card-head">
                  <div className="upool-card-id">
                    <span className="chn-logo is-xs" aria-hidden>
                      <ChannelLogo id={pool.platform} size={14} />
                    </span>
                    <div className="upool-card-names">
                      <div className="upool-card-title-row">
                        <span className="upool-card-title">{pool.label}</span>
                        <span className="upool-card-prefix mono">{pool.channelId}/</span>
                        {isCursor ? (
                          <span className="upool-tag is-accent" title="同一批 Cursor 账号勾选后自动同时服务聚合网关与 Grok Bot 原生反代">
                            Cursor + Grok Bot 同号一体
                          </span>
                        ) : null}
                      </div>
                      <span className="upool-card-sub">
                        <i className={`chn-dot ${pool.ready ? "is-ok" : pool.enrolledCount > 0 ? "is-warn" : ""}`} aria-hidden />
                        已参战 {pool.enrolledCount} / {pool.totalCount}
                        {pool.ready
                          ? " · 已就绪"
                          : pool.enrolledCount > 0
                            ? " · 无可用号"
                            : pool.totalCount > 0
                              ? " · 未勾选参战"
                              : " · 暂无账号"}
                      </span>
                    </div>
                  </div>

                  <div className="upool-card-acts">
                    {pool.totalCount > 0 ? (
                      <>
                        <button
                          type="button"
                          className="ti-key is-sm"
                          disabled={batchBusy || usableIds.length === 0}
                          onClick={() =>
                            void setMembers(
                              pool,
                              usableIds,
                              `已为「${pool.label}」全选 ${usableIds.length} 个可用账号参战`,
                            )
                          }
                        >
                          全选可用
                        </button>
                        <button
                          type="button"
                          className="ti-key is-sm is-quiet"
                          disabled={batchBusy || pool.enrolledCount === 0}
                          onClick={() =>
                            void setMembers(pool, [], `已取消「${pool.label}」的全部参战账号`)
                          }
                        >
                          取消全选
                        </button>
                        <button
                          type="button"
                          className="ti-key is-sm is-quiet"
                          disabled={resetBusy}
                          title="清掉该平台所有账号的冷却与耗尽状态，使其立即重新参与接力"
                          onClick={() => void resetCooling(pool)}
                        >
                          {resetBusy ? <Spinner /> : <Icon name="undo" size={11} />}
                          <span>清除冷却</span>
                        </button>
                        <button
                          type="button"
                          className="ti-key is-sm is-quiet"
                          title="前往账号页导入或管理该品牌账号"
                          onClick={() => onGo(accountRoute)}
                        >
                          管理账号
                        </button>
                      </>
                    ) : (
                      <button
                        type="button"
                        className="ti-key is-sm"
                        onClick={() => onGo(accountRoute)}
                      >
                        <Icon name="plus" size={12} />
                        去添加账号
                      </button>
                    )}
                  </div>
                </header>

                {pool.accounts.length > 0 ? (
                  <ul className="upool-list" aria-label={`${pool.label} 参战账号列表`}>
                    {pool.accounts.map((acct) => {
                      const rowBusy = busyKey === `${pool.platform}:${acct.id}` || batchBusy;
                      const display = shownEmail(acct.label, masked);
                      const proxyName = acct.boundProxyNodeId
                        ? nodeNameMap.get(acct.boundProxyNodeId) ?? "固定线路"
                        : null;
                      const dotTone = !acct.enabled
                        ? ""
                        : !acct.usable
                          ? "is-bad"
                          : acct.cooled
                            ? "is-warn"
                            : "is-ok";
                      const statusLabel = !acct.enabled
                        ? "已暂停"
                        : !acct.usable
                          ? "不可用"
                          : acct.cooled
                            ? acct.coolingSecs
                              ? `冷却 ${Math.ceil(acct.coolingSecs / 60)}m`
                              : "冷却中"
                            : null;

                      return (
                        <li key={acct.id} className={`upool-row${acct.enrolled ? " is-enrolled" : ""}`}>
                          <label className="upool-row-check">
                            <input
                              type="checkbox"
                              checked={acct.enrolled}
                              disabled={rowBusy}
                              onChange={() => void toggleAccount(pool, acct)}
                            />
                            <i className={`chn-dot ${dotTone}`} aria-hidden />
                            <span className="upool-row-label truncate" title={display}>
                              {display}
                            </span>
                          </label>

                          <div className="upool-row-tags">
                            {statusLabel ? (
                              <span className={`upool-tag ${!acct.usable ? "is-bad" : acct.cooled ? "is-warn" : ""}`}>
                                {statusLabel}
                              </span>
                            ) : null}
                            {acct.tier ? <span className="upool-tag">{acct.tier}</span> : null}
                            {acct.quotaPct != null && Number.isFinite(acct.quotaPct) ? (
                              <span className="upool-tag mono" title="当前周期已用额度百分比">
                                {Math.round(acct.quotaPct)}%
                              </span>
                            ) : null}
                            {isCursor && acct.grokbotEligible ? (
                              <span className="upool-tag is-ok" title="该账号具备 Grok Bot 反代资格">
                                Grok Bot
                              </span>
                            ) : null}
                            {proxyName ? (
                              <span className="upool-tag" title={`已绑定固定出口线路：${proxyName}`}>
                                线路: {proxyName}
                              </span>
                            ) : null}
                            {acct.pinnedMachineId ? (
                              <span
                                className="upool-tag mono"
                                title={`固定机器码：${acct.pinnedMachineId}`}
                              >
                                机码 {acct.pinnedMachineId.slice(0, 6)}…
                              </span>
                            ) : null}
                          </div>
                        </li>
                      );
                    })}
                  </ul>
                ) : null}
              </article>
            );
          })}
        </div>
      )}
    </div>
  );
}
