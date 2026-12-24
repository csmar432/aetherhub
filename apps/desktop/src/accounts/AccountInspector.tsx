import { useState, type ReactNode } from "react";
import { accounts, chatgpt } from "../ipc/api";
import type { Account } from "../ipc/types";
import { gatewayChanged } from "../relay/gatewayBus";
import { Banner, CopyButton, Drawer, Icon, Tag } from "../ui/primitives";
import { QuotaBlank, QuotaSummary } from "../ui/AccountLine";
import { shownEmail, useEmailMask } from "../ui/privacy";
import { toast } from "../ui/toast";
import { AccountDrawer } from "../pages/accounts/AccountDrawer";
import { AuthorizeModal } from "../pages/accounts/AuthorizeModal";
import { ChatGptDrawer } from "../pages/accounts/ChatGptDrawer";
import { DrawerSection } from "../pages/accounts/ChatGptProviderParts";
import { StatusRow } from "../pages/accounts/CursorDrawerParts";
import { accountsChanged } from "../pages/accounts/platformCounts";
import type { AccountView } from "./model";
import { ACCOUNT_PLATFORM_LABEL } from "./model";

/** 一次动作做完要说的话。 */
interface RunMessages {
  /** 成功后那一句；不给就不说，只让页面重读一遍。 */
  ok?: string;
  /** 失败那条 toast 的标题，原因放在副行。 */
  error?: string;
  /** 给了就在成功那一句上挂 5 秒「撤销」。 */
  undo?: () => void;
}

/**
 * 任意页面打开账号详情的统一控制器。
 *
 * 页面只保留“打开的是谁”和场景动作；刷新、授权、备注、归档、删除都走同一套实现。未来平台通过
 * `AccountView.platform` 增加 inspector adapter，不要求每个业务页面重新写抽屉。
 *
 * 动作的结果一律 toast：成功一句话，失败带原因（规范 §8.3）。以前错误收进 `actionError`、画成抽屉
 * 顶上的一条横幅，和「上次操作出了错」那条号自己的状态叠在一起，分不清哪条是刚才按出来的。
 */
export function AccountInspector({
  view,
  inCursor,
  onClose,
  onChanged,
  onSwitch,
  onReauth,
  placementActions,
  onOpenLibrary,
}: {
  view: AccountView | null;
  /** Cursor 正在登着这个号。ChatGPT 页不传。 */
  inCursor?: boolean;
  onClose: () => void;
  onChanged: () => void | Promise<void>;
  /** 把这个未托管账号切入 Cursor；由页面决定是直接切还是先确认。托管账号抽屉自己切（热切按两下）。 */
  onSwitch?: () => void;
  /** ChatGPT 重新授权：页面打开自己的添加弹窗（oauth 会按 account_ref 覆盖）。 */
  onReauth?: () => void;
  placementActions?: ReactNode;
  /** 未托管账号没有凭证可管，给它一扇去总账号库的门。 */
  onOpenLibrary?: () => void;
}) {
  const [refreshing, setRefreshing] = useState(false);
  const [authorizing, setAuthorizing] = useState(false);
  const [masked] = useEmailMask();

  if (!view) return null;

  switch (view.platform) {
    case "cursor": {
      if (!view.managed) {
        return (
          <UnmanagedAccountDrawer
            view={view}
            inCursor={inCursor ?? false}
            onSwitch={onSwitch ?? (() => undefined)}
            placementActions={placementActions}
            onClose={onClose}
            onOpenLibrary={onOpenLibrary}
          />
        );
      }
      // 把已收窄的对象捕获下来，异步回调里不靠非空断言维持类型安全。
      const managed = view.managed;
      const who = shownEmail(managed.email, masked);
      const setArchived = (next: boolean) =>
        run(
          async () => {
            await accounts.setArchived([managed.id], next);
            archiveChanged();
          },
          {
            ok: next ? `已归档 ${who}` : `已取回 ${who}`,
            error: next ? "没能归档" : "没能取回",
            // 撤销就是反着再做一次，它自己的结果照样说一句。
            undo: () =>
              void run(
                async () => {
                  await accounts.setArchived([managed.id], !next);
                  archiveChanged();
                },
                { ok: next ? `已取回 ${who}` : `已重新归档 ${who}`, error: "撤销没成功" },
              ),
          },
        );

      return (
        <>
          <AccountDrawer
            // 换了一个号就从头来：页签、热切的上膛、读到的切号判据都不该带过去。
            key={managed.id}
            account={managed}
            refreshing={refreshing}
            inCursor={inCursor ?? false}
            placement={view.placement}
            placementActions={placementActions}
            onClose={onClose}
            onRefresh={() => void refreshUsage(() => accounts.refreshUsage(managed.id))}
            onAuthorize={() => setAuthorizing(true)}
            onSaveNote={(note) =>
              run(() => accounts.patch(managed.id, { note }), {
                ok: note ? "备注已保存" : "已清空备注",
                error: "备注没保存上",
              })
            }
            onArchive={setArchived}
            onReload={reload}
            onRemove={() => remove(managed)}
          />
          {authorizing ? (
            <AuthorizeModal
              account={managed}
              onClose={() => {
                setAuthorizing(false);
                void reload();
              }}
            />
          ) : null}
        </>
      );
    }
    case "chatgpt": {
      const managed = view.managed;
      return (
        <ChatGptDrawer
          view={view}
          refreshing={refreshing}
          onClose={onClose}
          onRefresh={() => {
            void run(async () => {
              setRefreshing(true);
              try {
                await chatgpt.refreshUsage(managed.id);
              } finally {
                setRefreshing(false);
              }
            });
          }}
          onAuthorize={() => onReauth?.()}
          onSaveNote={(note) => run(() => chatgpt.setNote(managed.id, note || null))}
          onEnable={(on) =>
            run(async () => {
              await chatgpt.setEnabled(managed.id, on);
              gatewayChanged();
            })
          }
          onUse={() =>
            run(async () => {
              await chatgpt.setCurrent(view.label);
              gatewayChanged();
            })
          }
          onReload={() => run(async () => undefined)}
          onRemove={() =>
            run(async () => {
              await chatgpt.remove(managed.id);
              accountsChanged();
              gatewayChanged();
              onClose();
            })
          }
        />
      );
    }
  }

  /** 让页面重读一遍。页面读列表失败会自己摆出 ErrorNote；这里只兜住它抛出来的那种。 */
  async function reload(): Promise<void> {
    try {
      await onChanged();
    } catch (err) {
      toast.error("没能重新读取账号", { detail: err });
    }
  }

  /**
   * 抽屉里的一次动作：做完让页面重读，成功一句 toast，失败 toast 带原因。
   * 不往外抛：调它的（刷新、备注、归档）失败了只需要那句 toast；要停在原地重试的删除走 `remove`。
   */
  async function run(action: () => Promise<unknown>, msg: RunMessages = {}): Promise<void> {
    try {
      await action();
    } catch (err) {
      toast.error(msg.error ?? "操作没成功", { detail: err });
      return;
    }
    await reload();
    if (msg.ok) {
      toast.ok(msg.ok, msg.undo ? { duration: 5000, action: { label: "撤销", onClick: msg.undo } } : undefined);
    }
  }

  /** 刷新用量：转圈一直转到页面重读完，卡片和抽屉里换上新的数才停。 */
  async function refreshUsage(work: () => Promise<unknown>): Promise<void> {
    setRefreshing(true);
    try {
      await run(work, { ok: "已刷新用量", error: "用量没刷成" });
    } finally {
      setRefreshing(false);
    }
  }

  /** 归档 / 取回之后：页签上的号数重算；归档的号不进网关候选，看着网关的地方也重读。 */
  function archiveChanged() {
    accountsChanged();
    gatewayChanged();
  }

  /**
   * 删号。失败照样抛出去，`DeleteAccount` 停在「删除失败，再试一次？」；删成了才关抽屉。
   * 不再叠一个确认框：两步删除本身就是确认。
   */
  async function remove(account: Account): Promise<void> {
    try {
      await accounts.remove(account.id);
    } catch (err) {
      toast.error("没能删除", { detail: err });
      throw err;
    }
    toast.ok(`已删除 ${shownEmail(account.email, masked)}`);
    accountsChanged();
    // 网关名单里要是有它，那一行从此拿不到凭证了：看着网关的地方重读一遍。
    gatewayChanged();
    onClose();
    await reload();
  }
}

/** 未托管的号只在一个场景里出现：那个场景在「所在池」里叫什么。 */
const SCENE_ROW_LABEL: Partial<Record<AccountView["placement"]["kind"], string>> = {
  switcher: "切号池",
  gateway: "网关号池",
};

/**
 * 只知道一个邮箱的号（切号快照、Cursor 当前登录、网关名单）：没有凭证可管，只摆身份、它在哪儿、
 * 已知的那点用量，和一扇去账号库的门。
 */
function UnmanagedAccountDrawer({
  view,
  inCursor,
  onSwitch,
  placementActions,
  onClose,
  onOpenLibrary,
}: {
  view: Extract<AccountView, { platform: "cursor" }>;
  inCursor: boolean;
  onSwitch: () => void;
  placementActions?: ReactNode;
  onClose: () => void;
  onOpenLibrary?: () => void;
}) {
  const [masked] = useEmailMask();
  const shown = shownEmail(view.label, masked);
  const scene = view.placement;

  const head = (
    <div className="dr-id">
      <div className="dr-title">
        <span className="dr-email selectable truncate" title={shown}>
          {shown}
        </span>
        {/* 打码只管眼睛：复制的永远是原文。 */}
        <CopyButton value={view.label} icon label="复制账号" />
      </div>
      <div className="dr-badges">
        <Tag>{ACCOUNT_PLATFORM_LABEL[view.platform]}</Tag>
        <span className="dr-meta">{scene.label}</span>
      </div>
      <div className="dr-actions">
        <button
          type="button"
          className={inCursor ? "btn btn-sm dr-cta" : "btn btn-sm btn-primary dr-cta"}
          disabled={inCursor}
          title={inCursor ? "Cursor 现在登着的就是它" : undefined}
          onClick={onSwitch}
        >
          <Icon name="switcher" size={13} />
          {inCursor ? "Cursor 正在用" : "切号"}
        </button>
      </div>
    </div>
  );

  const foot = onOpenLibrary ? (
    <span className="cdr-foot-acts">
      <button type="button" className="btn btn-sm" onClick={onOpenLibrary}>
        去账号
      </button>
    </span>
  ) : undefined;

  return (
    <Drawer label={`账号详情 ${shown}`} onClose={onClose} head={head} footer={foot}>
      <div className="dr-body">
        <Banner
          tone="warn"
          title="这个账号未在账号库托管"
          hint="这里只保留了场景所需的身份。完整用量、备注、授权和凭证都不可用；加入账号库后才能管理。"
        />
        <div className="cgp-pane">
          <DrawerSection title="所在池">
            <div className="cdr-rows">
              <StatusRow
                label={SCENE_ROW_LABEL[scene.kind] ?? scene.label}
                value={scene.detail ?? "—"}
                state={inCursor && scene.kind === "switcher" ? "live" : "in"}
                action={placementActions}
              />
            </div>
          </DrawerSection>
          <DrawerSection title="已知用量">
            {view.usage.kind === "summary" ? (
              <QuotaSummary label={view.usage.label} percentUsed={view.usage.percentUsed} />
            ) : (
              <QuotaBlank>{view.usage.kind === "unavailable" ? view.usage.reason : "没有可展示的用量"}</QuotaBlank>
            )}
          </DrawerSection>
        </div>
      </div>
    </Drawer>
  );
}
