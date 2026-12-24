/**
 * 账号 · Antigravity。
 *
 * 和 Grok Build / Kiro 那几页是同一套（`DeviceListParts`）：工具栏（状态三档、搜索、刷新眼前这批号的
 * 用量、「更多」里的重置接力状态、添加账号）、通道提示、卡片网格（末行左边是它在哪几条通道里）、
 * 添加弹窗（底部「同时放入通道」）。另起一页只因为它多一件事：本机 Antigravity 客户端此刻登着哪个号 ——
 * 卡头一枚「客户端在用」，切号在抽屉里。
 *
 * 「登着哪个号」要读 macOS 钥匙串，所以只在打开页面、加完号、切完号时读，不跟着 5 秒的轮询走。
 */
import { useCallback, useEffect, useState, type ReactNode } from "react";
import { antigravity } from "../../ipc/api";
import type { AntigravityActiveInfo, DeviceAccount } from "../../ipc/types";
import type { Route } from "../../shell/nav";
import { AntigravityAccountCard } from "./AntigravityAccountCard";
import { AntigravityDrawer } from "./AntigravityDrawer";
import { AddModal, ANTIGRAVITY } from "./DeviceAccounts";
import { DeviceList, useDevicePage } from "./DeviceListParts";

/** 一张卡大概多高（两组配额 + 末行通道小标）。骨架照它画，加载完不跳。 */
const CARD_HEIGHT = 262;

/** 号的显示名，同时是网关接力队里的键。 */
const nameOf = (a: DeviceAccount) => a.label || a.email || a.accountRef;

export function AntigravityAccounts(_props: { tabs: ReactNode; onGo: (r: Route) => void }) {
  const page = useDevicePage({
    platform: ANTIGRAVITY.id,
    title: ANTIGRAVITY.title,
    list: antigravity.list,
    nameOf,
    api: antigravity,
  });
  const [activeClient, setActiveClient] = useState<AntigravityActiveInfo | null>(null);
  const [selectedId, setSelectedId] = useState<string | null>(null);
  /** 添加弹窗。`reauth`：从卡上 / 抽屉里的「授权」打开的；`reauthAccount` 用于预填已绑定代理节点。 */
  const [adding, setAdding] = useState<{ reauth: boolean; reauthAccount?: DeviceAccount | null } | null>(null);

  const reloadClient = useCallback(async () => {
    try {
      setActiveClient(await antigravity.activeClient());
    } catch {
      /* 读不到钥匙串就当客户端没登着这里的号，卡上不标。 */
    }
  }, []);

  useEffect(() => {
    void reloadClient();
  }, [reloadClient]);

  const isClientActive = useCallback(
    (a: DeviceAccount) => {
      if (!activeClient) return false;
      if (activeClient.accountId && activeClient.accountId === a.id) return true;
      const email = activeClient.email?.toLowerCase();
      if (!email) return false;
      return email === a.email?.toLowerCase() || email === a.label?.toLowerCase();
    },
    [activeClient],
  );

  const selected = page.all.find((a) => a.id === selectedId) ?? null;
  const openAdd = (reauth: boolean, reauthAccount?: DeviceAccount | null) =>
    setAdding({ reauth, reauthAccount: reauthAccount ?? null });

  return (
    <>
      <DeviceList page={page} emptyBody={ANTIGRAVITY.emptyBody} cardHeight={CARD_HEIGHT} onAdd={() => openAdd(false)}>
        {(a) => (
          <AntigravityAccountCard
            key={a.id}
            account={a}
            prefix={ANTIGRAVITY.labelPrefix}
            lane={page.laneFor(a)}
            isClientActive={isClientActive(a)}
            chips={page.chips(a)}
            highlighted={a.id === selectedId}
            refreshing={page.refreshing.has(a.id)}
            onOpen={() => {
              setSelectedId(a.id);
              // 抽屉里的「切到本机客户端」要知道 IDE 此刻登着谁：打开页面之后人可能在 IDE 里换过号。
              void reloadClient();
            }}
            onRefresh={() => void page.refreshOne(a)}
            onRelogin={() => openAdd(true, a)}
          />
        )}
      </DeviceList>

      {/* 右侧抽屉：动作都交给 `page`（成败各一句 toast）；删除只确认一次，删成了才关。 */}
      {selected ? (
        <AntigravityDrawer
          {...page.drawerProps(selected, {
            prefix: ANTIGRAVITY.labelPrefix,
            onClose: () => setSelectedId(null),
            onRelogin: () => {
              const target = selected;
              setSelectedId(null);
              openAdd(true, target);
            },
          })}
          clientActive={isClientActive(selected)}
          onSwitchedClient={async () => {
            await Promise.all([page.reload(), reloadClient()]);
          }}
        />
      ) : null}

      {adding ? (
        <AddModal
          key={adding.reauthAccount?.id ?? (adding.reauth ? "reauth" : "add")}
          spec={ANTIGRAVITY}
          status={page.status}
          known={page.all.map((a) => a.id)}
          reauth={adding.reauth}
          reauthAccount={adding.reauthAccount ?? null}
          onClose={() => setAdding(null)}
          onAdded={async (result) => {
            setAdding(null);
            await page.afterAdd(result);
            // 「从本机 Antigravity 导入」进来的往往就是客户端正登着的那个号。
            void reloadClient();
          }}
        />
      ) : null}
    </>
  );
}
