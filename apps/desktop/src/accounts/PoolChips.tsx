/**
 * 账号卡末行左边的「所在池」小标：进了切号池、进了网关号池，各一枚。
 *
 * 只标**进了**的：一列几十张卡，每张都挂两枚「未加入」等于没标。小标本身一律中性，颜色只给一颗点 ——
 * 网关此刻正用它接力，「网关号池」前面一颗绿点；名单里有、此刻拿不到凭证（接力时跳过），是一颗琥珀点。
 *
 * 给了 `onEnroll` 时，没进网关名单、又出得了流量的号在末尾多一枚虚线「+ 放进网关号池」：
 * 加了号还差这一步，直接在卡上补，不用跑去网关页。成败的那句话由调用方说（toast），这里只管转圈。
 */
import { useState } from "react";
import { Icon, Spinner } from "../ui/primitives";
import { inGatewayRoster, type PoolMembership } from "./pools";
import "../pages/accounts/acct-cursor.css";

export function PoolChips({
  membership,
  addable,
  onEnroll,
}: {
  membership: PoolMembership;
  /**
   * 这个号此刻能不能出流量（不是掉登录、已失效，也没归档）。不给就照网关自己的判断：
   * 它看得到这个号的凭证来源（`available`）才算能。
   */
  addable?: boolean;
  /** 放进网关号池。给了才出现那枚虚线小标；按下后转圈，等它结束（成功失败都一样）才复位。 */
  onEnroll?: () => void | Promise<void>;
}) {
  const [busy, setBusy] = useState(false);
  const gw = membership.gateway;
  const inGateway = inGatewayRoster(gw);
  // 网关自己说用不了（`none`：没有凭证来源）的号，放进名单也只会被跳过，别给这枚键。
  const canAdd = Boolean(onEnroll) && !inGateway && gw !== "none" && (addable ?? gw === "available");
  if (!membership.switcher && !inGateway && !canAdd) return null;

  async function enroll() {
    if (!onEnroll || busy) return;
    setBusy(true);
    try {
      await onEnroll();
    } finally {
      setBusy(false);
    }
  }

  return (
    <>
      {membership.switcher ? (
        <span className="use-chip" title={membership.switcher.isCurrent ? "在切号池里，Cursor 当前登录的就是它" : "在切号池里"}>
          <Icon name="switcher" size={10} />
          切号池
        </span>
      ) : null}
      {inGateway ? (
        <span
          className="use-chip"
          title={
            gw === "current"
              ? "在聚合网关 / Grok Bot 反代号池里（同号一体），网关此刻正用它接力"
              : gw === "skipped"
                ? "在聚合网关 / Grok Bot 号池里，但此刻拿不到凭证，接力时跳过"
                : "在聚合网关 / Grok Bot 反代号池里（同号一体），额度到线时接力用它"
          }
        >
          {gw === "current" ? (
            <i className="use-chip-dot" aria-label="正在接力" />
          ) : gw === "skipped" ? (
            <i className="use-chip-dot is-warn" aria-label="接力时跳过" />
          ) : (
            <Icon name="gateway" size={10} />
          )}
          聚合网关 · Bot
        </span>
      ) : null}
      {canAdd ? (
        <button
          type="button"
          className="use-chip is-add"
          disabled={busy}
          title="放进本地聚合网关与 Grok Bot 反代号池（同号一体），额度到线时接力用它"
          onClick={() => void enroll()}
        >
          {busy ? <Spinner /> : <Icon name="plus" size={10} />}
          放进聚合网关
        </button>
      ) : null}
    </>
  );
}
