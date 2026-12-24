/**
 * 新建 / 编辑一条通道。
 *
 * 新建在一个弹窗里走完：上面一排平台，点一个，下面展开名称、前缀和挑号；平台随时能改选，
 * 不用退回「上一步」。编辑时平台是定的：号是这个平台的号，换平台等于另建一条。
 *
 * 通道是用户建的：同一个平台可以建好几条（工作 / 个人），每条只用挑进来的那几个号。
 * 前缀建好之后不能改——客户端配置里写的就是它；名字和号随时能换。删掉的通道前缀留作墓碑，
 * 客户端里还写着它的请求会被明确拒绝，不会悄悄落到别的通道上去。
 */
import { useEffect, useMemo, useState } from "react";
import {
  accountState,
  channelNames,
  defaultPicks,
  MAX_SLUG_LEN,
  normalizeSlug,
  PLATFORM_ROUTE_PREFIXES,
  slugProblem,
  suggestChannel,
} from "../../gateway/channelForm";
import type { LocalChannel } from "../../gateway/channels";
import { errorText, gateway as gatewayApi } from "../../ipc/api";
import type { GatewayStatus, PlatformAccountView } from "../../ipc/types";
import { channelMeta } from "../../registry/channels";
import { ChannelLogo } from "../../relay/ChannelPicker";
import { ACCOUNT_PLATFORMS, go, type AccountPlatform, type Route } from "../../shell/nav";
import { confirm } from "../../ui/confirm";
import { Icon, Modal } from "../../ui/primitives";
import { shownEmail, useEmailMask } from "../../ui/privacy";

/** 能建通道的平台：账号页的页签去掉 Cursor（它的对话中转已经停用，号池另说）。 */
export const CHANNEL_PLATFORMS = ACCOUNT_PLATFORMS.filter((p) => p.id !== "cursor");

export function platformLabel(id: string): string {
  return ACCOUNT_PLATFORMS.find((p) => p.id === id)?.label ?? channelMeta(id)?.label ?? id;
}

export type EditorTarget = { mode: "create"; platform?: string | null } | { mode: "edit"; channel: LocalChannel };

/** 地址里带来的平台（`?sub=new&channel=claude`）只认能建通道的那几个，别的当没选。 */
function pickable(id: string | null | undefined): string | null {
  return id && CHANNEL_PLATFORMS.some((p) => p.id === id) ? id : null;
}

export function ChannelEditor({
  target,
  channels,
  clientsOf,
  isDefault,
  isLent,
  onClose,
  onDone,
  onGo,
}: {
  target: EditorTarget;
  /** 本机的全部通道：算前缀有没有重名、这个平台已经有几条、号还在哪几条里。 */
  channels: LocalChannel[];
  /** 哪些客户端此刻接在这条通道上：删之前要说。 */
  clientsOf: (id: string) => string[];
  isDefault: (id: string) => boolean;
  isLent: (id: string) => boolean;
  onClose: () => void;
  onDone: (status: GatewayStatus, notice: string) => void;
  onGo: (r: Route) => void;
}) {
  const editing = target.mode === "edit" ? target.channel : null;
  const isEdit = Boolean(editing);
  const userChannels = useMemo(() => channels.filter((c) => c.kind !== "mesh" && c.id !== "cursor"), [channels]);
  const others = useMemo(() => userChannels.filter((c) => c.id !== editing?.id), [userChannels, editing]);
  const taken = useMemo(() => others.map((c) => c.id), [others]);

  // 打开时就定下来的样子：编辑照通道本身；新建时地址里带了平台就先替它起好名字和前缀。
  const [init] = useState(() => {
    const p = editing ? editing.platform : pickable(target.mode === "create" ? target.platform : null);
    const s = !editing && p ? suggestChannel(p, platformLabel(p), userChannels) : null;
    return { platform: p, label: editing?.label ?? s?.label ?? "", slug: editing?.id ?? s?.slug ?? "" };
  });
  const [platform, setPlatform] = useState<string | null>(init.platform);
  const [label, setLabel] = useState(init.label);
  const [slug, setSlug] = useState(init.slug);
  // 自己敲过的那一样之后归用户：改选平台时只换掉还是自动起的那几样。
  const [labelEdited, setLabelEdited] = useState(false);
  const [slugEdited, setSlugEdited] = useState(false);
  const [accounts, setAccounts] = useState<PlatformAccountView[] | null>(null);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [reloadKey, setReloadKey] = useState(0);
  const [picked, setPicked] = useState<Set<string>>(() => new Set(editing?.members.map((m) => m.id) ?? []));
  const [multiplier, setMultiplier] = useState<number>(() =>
    editing?.multiplierBps ? editing.multiplierBps / 10000 : 1.0,
  );
  const [advOpen, setAdvOpen] = useState<boolean>(() =>
    Boolean(editing?.multiplierBps && editing.multiplierBps !== 10000),
  );
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [masked] = useEmailMask();

  // 拉这个平台的号。新建时勾上默认的那几个（能用、还没进任何通道的）；编辑时照通道现有的成员。
  useEffect(() => {
    if (!platform) return;
    let alive = true;
    setAccounts(null);
    setLoadError(null);
    gatewayApi
      .channelAccounts(platform)
      .then((list) => {
        if (!alive) return;
        setAccounts(list);
        if (!isEdit) setPicked(new Set(defaultPicks(list)));
      })
      .catch((e: unknown) => {
        if (alive) setLoadError(errorText(e));
      });
    return () => {
      alive = false;
    };
  }, [platform, isEdit, reloadKey]);

  /** 改选平台：自动起的名字、前缀跟着新平台走，用户敲过的留着；号是各平台各自的，勾选清空重来。 */
  function choose(p: string) {
    if (p === platform) return;
    const s = suggestChannel(p, platformLabel(p), userChannels);
    if (!labelEdited) setLabel(s.label);
    if (!slugEdited) setSlug(s.slug);
    setPicked(new Set());
    setError(null);
    setPlatform(p);
  }

  // 自动起的前缀总是合规的，所以有错就是用户改出来的：敲一个字就说，不等失焦、更不等点「创建」。
  const slugError = editing || !platform ? null : slugProblem(slug, platform, taken, platformLabel);
  const samePlatform = useMemo(() => others.filter((c) => c.platform === platform), [others, platform]);
  /** 成员里有、但账号已经删掉了的：照样列出来，用户能看见、能取消勾选。 */
  const orphans = useMemo(
    () => (editing?.members ?? []).filter((m) => !(accounts ?? []).some((a) => a.id === m.id)),
    [editing, accounts],
  );
  const firstOfPlatform = editing ? userChannels.find((c) => c.platform === platform)?.id === editing.id : samePlatform.length === 0;
  /**
   * 新前缀正好是平台的别名、而这个别名此刻落在另一条通道上（只有一条 Claude 通道叫 `claude-work`，
   * `claude/…` 就落在它上面）：建好之后 `claude/…` 改落到新的这条。客户端里这么写的会换一池号，得说出来。
   */
  const takesAliasFrom = !editing
    ? (samePlatform.find((c) => c.prefixes.some((p) => p.toLowerCase() === `${normalizeSlug(slug)}/`)) ?? null)
    : null;
  /** 排在最前的那条还认平台自己的前缀：编辑时照快照报的列，新建时照平台的列（去掉和自己同名的）。 */
  const extraPrefixes = editing
    ? editing.prefixes.slice(1).map((p) => p.replace(/\/$/, ""))
    : firstOfPlatform
      ? (PLATFORM_ROUTE_PREFIXES[platform ?? ""] ?? []).filter((p) => p !== normalizeSlug(slug))
      : [];

  function toggle(id: string, on: boolean) {
    setPicked((prev) => {
      const next = new Set(prev);
      if (on) next.add(id);
      else next.delete(id);
      return next;
    });
  }

  async function save() {
    if (!platform) return;
    setBusy(true);
    setError(null);
    try {
      const multBps = Math.round((multiplier || 1.0) * 10000);
      if (editing) {
        const name = label.trim() || editing.id;
        const status = await gatewayApi.updateChannel(editing.id, {
          label: name,
          members: [...picked],
          multiplierBps: multBps,
        });
        onDone(status, `已保存「${name}」`);
      } else {
        const id = normalizeSlug(slug);
        const status = await gatewayApi.createChannel({
          platform,
          id,
          label: label.trim() || null,
          members: [...picked],
          multiplierBps: multBps,
        });
        onDone(status, `已新建通道「${label.trim() || id}」`);
      }
    } catch (e) {
      // 弹窗还开着：原因就写在按钮上方，改完能直接再点。
      setError(errorText(e));
    } finally {
      setBusy(false);
    }
  }

  async function remove() {
    if (!editing) return;
    const clients = clientsOf(editing.id);
    const lines = [
      `客户端里写着 ${editing.id}/… 的请求会被明确拒绝。`,
      clients.length ? `${clients.join("、")} 正接在这条通道上，删除后要到「接入」页给它们换一条。` : null,
      isDefault(editing.id) ? "它是默认通道：没写前缀的请求会被拒绝，直到你另设一条默认通道。" : null,
      isLent(editing.id) ? "它正借给 Mesh 设备，删除后一并停借。" : null,
      "账号本身不受影响，还在账号页里。",
    ].filter(Boolean);
    const ok = await confirm(
      <ul className="chn-confirm-list">
        {lines.map((l) => (
          <li key={l}>{l}</li>
        ))}
      </ul>,
      { title: `删除通道「${editing.label}」？`, okLabel: "删除", danger: true },
    );
    if (!ok) return;
    setBusy(true);
    setError(null);
    try {
      const status = await gatewayApi.deleteChannel(editing.id);
      onDone(status, `已删除通道「${editing.label}」`);
    } catch (e) {
      setError(errorText(e));
      setBusy(false);
    }
  }

  const accountsPage = () => {
    onClose();
    onGo(go("accounts", { platform: platform as AccountPlatform }));
  };

  const list = accounts ?? [];
  const pickedCount = picked.size;
  const unit = platform === "provider" ? "供应商" : "账号";
  const canSave = !busy && Boolean(platform) && accounts !== null && (editing ? true : !slugError && Boolean(normalizeSlug(slug)));
  // 表单是用户点了平台才长出来的：从无到有展开一下。打开时就带着平台（编辑、从别处直达）的不演。
  const unfold = !init.platform;

  return (
    <Modal
      className="chn-editor"
      // 这个弹窗会长高（选了平台才展开表单、号列表晚一步到）：贴着上方摆、往下长。
      placement="top"
      onClose={onClose}
      title={editing ? `编辑通道 · ${editing.label}` : "新建通道"}
      subtitle={editing ? undefined : "选一个平台，再挑几个号放进来，它就是一条通道。"}
      footer={
        <>
          {editing ? (
            <button type="button" className="ti-key is-quiet is-danger" disabled={busy} onClick={() => void remove()}>
              <Icon name="trash" size={13} />
              删除通道
            </button>
          ) : null}
          <span className="grow" />
          <button type="button" className="ti-key" onClick={onClose}>
            取消
          </button>
          <button type="button" className="ti-key is-ink" disabled={!canSave} onClick={() => void save()}>
            {busy ? "正在保存…" : editing ? "保存" : "创建通道"}
          </button>
        </>
      }
    >
      <div className="chn-dialog">
        {editing ? (
          <div className="chn-editor-platform">
            <span className="chn-logo is-xs" aria-hidden>
              <ChannelLogo id={editing.platform} size={14} />
            </span>
            <span className="chn-editor-platform-name">{platformLabel(editing.platform)}</span>
            <span className="chn-field-hint">建好后不能换平台</span>
          </div>
        ) : (
          // 一组单选：← / → 在平台之间走（全局方向键认 role=radiogroup），Tab 只停在选中的那一格。
          <div className="chn-platforms" role="radiogroup" aria-label="平台">
            {CHANNEL_PLATFORMS.map((p, i) => {
              const n = userChannels.filter((c) => c.platform === p.id).length;
              const on = p.id === platform;
              const first = !platform && i === 0;
              return (
                <button
                  key={p.id}
                  type="button"
                  role="radio"
                  aria-checked={on}
                  tabIndex={on || first ? 0 : -1}
                  data-autofocus={first ? "" : undefined}
                  className={`chn-platform${on ? " is-on" : ""}`}
                  onClick={() => choose(p.id)}
                >
                  <span className="chn-logo is-xs" aria-hidden>
                    <ChannelLogo id={p.id} size={14} />
                  </span>
                  <span className="chn-names">
                    <span className="chn-platform-name truncate">{p.label}</span>
                    <span className="chn-platform-meta truncate">{n > 0 ? `已有 ${n} 条` : "还没有通道"}</span>
                  </span>
                </button>
              );
            })}
          </div>
        )}

        {platform ? (
          <div className={`chn-unfold${unfold ? " is-unfolding" : ""}`}>
            <div className="chn-unfold-in">
              <div className="chn-editor-form">
                <label className="chn-field">
                  <span className="chn-field-head">
                    <span className="chn-field-k">名称</span>
                    <span className="chn-field-hint">只给自己看，随时能改</span>
                  </span>
                  <input
                    className="chn-input"
                    value={label}
                    maxLength={40}
                    placeholder={platformLabel(platform)}
                    onChange={(e) => {
                      setLabel(e.target.value);
                      setLabelEdited(true);
                    }}
                  />
                </label>

                {editing ? (
                  <div className="chn-field">
                    <span className="chn-field-head">
                      <span className="chn-field-k">前缀</span>
                      <span className="chn-field-hint">建好之后不能改：客户端配置里写的就是它</span>
                    </span>
                    <span className="chn-slug-fixed mono selectable">
                      {editing.id}
                      <span className="chn-slug-tail">/模型名</span>
                    </span>
                    <PrefixNote slug={editing.id} extra={extraPrefixes} />
                  </div>
                ) : (
                  <label className="chn-field">
                    <span className="chn-field-head">
                      <span className="chn-field-k">前缀</span>
                      <span className={`chn-field-hint${slugError ? " is-bad" : ""}`} aria-live="polite">
                        {slugError ?? "小写字母、数字、连字符，建好后不能改"}
                      </span>
                    </span>
                    <span className="chn-slug">
                      <input
                        className={`chn-input mono${slugError ? " is-bad" : ""}`}
                        value={slug}
                        maxLength={MAX_SLUG_LEN}
                        spellCheck={false}
                        autoComplete="off"
                        aria-invalid={Boolean(slugError)}
                        onChange={(e) => {
                          setSlug(e.target.value);
                          setSlugEdited(true);
                        }}
                      />
                      <span className="chn-slug-tail mono">/模型名</span>
                    </span>
                    <PrefixNote slug={normalizeSlug(slug)} extra={extraPrefixes} />
                    {takesAliasFrom ? (
                      <span className="chn-field-note is-warn">
                        现在写 <span className="mono">{normalizeSlug(slug)}/…</span> 的请求落在「{takesAliasFrom.label}」上，建好之后改落到这条，用的是这条通道里的号。
                      </span>
                    ) : null}
                  </label>
                )}

                <div className="chn-field">
                  <span className="chn-field-head">
                    <span className="chn-field-k">
                      {unit}
                      {list.length > 0 ? (
                        <span className="chn-field-count">
                          已选 {pickedCount} / {list.length + orphans.length}
                        </span>
                      ) : null}
                    </span>
                    {list.length > 1 ? (
                      <span className="chn-picks-all">
                        <button type="button" className="linkish" onClick={() => setPicked(new Set(list.filter((a) => a.usable).map((a) => a.id)))}>
                          选全部能用的
                        </button>
                        <button type="button" className="linkish" onClick={() => setPicked(new Set())}>
                          全不选
                        </button>
                      </span>
                    ) : null}
                  </span>
                  {loadError ? (
                    <p className="chn-dialog-err">
                      没读到 {platformLabel(platform)} 的{unit}：{loadError}
                      <button type="button" className="linkish" onClick={() => setReloadKey((k) => k + 1)}>
                        重试
                      </button>
                    </p>
                  ) : null}
                  {accounts === null && !loadError ? <div className="skeleton chn-picks-skel" /> : null}
                  {accounts !== null && list.length === 0 && orphans.length === 0 ? (
                    <div className="chn-picks-empty">
                      <span>
                        还没有 {platformLabel(platform)} {unit}。可以先建通道，之后再往里加号。
                      </span>
                      <button type="button" className="ti-key is-sm" onClick={accountsPage}>
                        <Icon name="plus" size={12} />
                        去添加{unit}
                      </button>
                    </div>
                  ) : null}
                  {list.length + orphans.length > 0 ? (
                    <ul className="chn-picks" aria-label="挑进这条通道的号">
                      {list.map((a) => {
                        const st = accountState(a);
                        const elsewhere = channelNames(
                          a.channels.filter((c) => c !== editing?.id),
                          userChannels,
                        );
                        return (
                          <li key={a.id}>
                            <label className="chn-pick">
                              <input type="checkbox" checked={picked.has(a.id)} onChange={(e) => toggle(a.id, e.target.checked)} />
                              <span className="chn-pick-name truncate" title={shownEmail(a.label, masked)}>
                                {shownEmail(a.label, masked)}
                              </span>
                              {elsewhere.length > 0 ? (
                                <span className="chn-pick-also truncate" title={`也在 ${elsewhere.join("、")}`}>
                                  也在 {elsewhere.join("、")}
                                </span>
                              ) : null}
                              <span className="chn-pick-state">
                                <i className={`chn-dot is-${st.tone}`} aria-hidden />
                                {st.text}
                              </span>
                            </label>
                          </li>
                        );
                      })}
                      {orphans.map((m) => (
                        <li key={m.id}>
                          <label className="chn-pick">
                            <input type="checkbox" checked={picked.has(m.id)} onChange={(e) => toggle(m.id, e.target.checked)} />
                            <span className="chn-pick-name truncate" title={shownEmail(m.label, masked)}>
                              {shownEmail(m.label, masked)}
                            </span>
                            <span className="chn-pick-state">
                              <i className="chn-dot is-bad" aria-hidden />
                              已删除
                            </span>
                          </label>
                        </li>
                      ))}
                    </ul>
                  ) : null}
                  {list.length > 0 ? (
                    <span className="chn-field-note">
                      暂停的号留着但不接请求，到账号页打开就回来；新加的号不会自动进通道。
                      <button type="button" className="linkish" onClick={accountsPage}>
                        管理 {platformLabel(platform)} {unit}
                      </button>
                    </span>
                  ) : null}
                  {pickedCount === 0 && list.length > 0 ? (
                    <span className="chn-field-note is-warn">一个号都不选，这条通道就接不了请求。</span>
                  ) : null}
                </div>

                {/* 低频计费配置默认收起：本机自用零打扰，跑付分发按需展开；改过倍率时自动露面。 */}
                <div className="chn-adv">
                  <button
                    type="button"
                    className="chn-adv-toggle"
                    aria-expanded={advOpen}
                    onClick={() => setAdvOpen((v) => !v)}
                  >
                    <Icon name="chevron" size={11} className={`chn-adv-chev${advOpen ? " is-open" : ""}`} />
                    <span>高级选项</span>
                    <span className="chn-adv-meta">
                      {Math.abs(multiplier - 1) > 0.001 ? (
                        <>
                          计费倍率 <span className="mono">{multiplier.toFixed(2)}×</span>
                        </>
                      ) : (
                        "子密钥跑付倍率"
                      )}
                    </span>
                  </button>
                  <div className={`fold${advOpen ? " is-open" : ""}`}>
                    <div className="fold-in">
                      <label className="chn-field chn-adv-body">
                        <span className="chn-field-head">
                          <span className="chn-field-k">通道计费倍率</span>
                          <span className="chn-field-hint">仅对分发子密钥跑付对账生效，本机自用不计费</span>
                        </span>
                        <div className="chn-mult-row">
                          <input
                            type="number"
                            step="0.05"
                            min="0.1"
                            max="100"
                            className="chn-input chn-mult-input mono"
                            value={multiplier}
                            onChange={(e) => setMultiplier(parseFloat(e.target.value) || 1.0)}
                          />
                          <span className="chn-mult-unit">×</span>
                        </div>
                      </label>
                    </div>
                  </div>
                </div>

                {error ? <p className="chn-dialog-err">{error}</p> : null}
              </div>
            </div>
          </div>
        ) : null}
      </div>
    </Modal>
  );
}

/** 前缀下面那一句：客户端怎么写会走到这条通道（排在最前的那条还认平台自己的前缀）。 */
function PrefixNote({ slug, extra }: { slug: string; extra: string[] }) {
  return (
    <span className="chn-field-note">
      客户端里写 <span className="mono">{slug || "…"}/模型名</span> 就走这条通道
      {extra.length > 0 ? (
        <>
          ；它是这个平台排在最前的一条，
          {extra.map((p, i) => (
            <span key={p}>
              {i > 0 ? "、" : null}
              <span className="mono">{p}/…</span>
            </span>
          ))}{" "}
          这样的写法也落到它
        </>
      ) : null}
      。
    </span>
  );
}
