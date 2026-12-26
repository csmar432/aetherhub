/**
 * 本地备份：`~/.aetherhub/backups` 下的整库快照与加密保险箱（`.aetherhub-vault`）。
 *
 * 一份快照就是一个完整的 `aetherhub.db`：账号、凭证、切号本、登录态备份、设置全在里面，
 * 拷到另一台机器上还原就是搬家；跨机迁移推荐使用 AES-256-GCM 加密保险箱导出。
 *
 * 两句话得让人看见：快照里有明文凭证（所以目录和文件只有本人可读）—— 这句钉在标题下；
 * 还原会重启应用（库是在同一个连接里整体换掉的，网关名单这类模块启动时读过一次就攥在内存里）
 * —— 这句在按下「还原」的那一刻说，不提前唠叨。
 *
 * 结果一律走 toast：成功一句话（备份完带「显示文件」），失败带原因。不再在列表上方挂常驻横幅 ——
 * 横幅得手动点「知道了」才走，做完一件事留一块牌子，下一件事的反馈就被它挤着。
 */
import { relaunch } from "@tauri-apps/plugin-process";
import { useCallback, useEffect, useState } from "react";
import { backup, errorText } from "../../ipc/api";
import type { LocalBackup } from "../../ipc/types";
import { confirm } from "../../ui/confirm";
import { bytes, timeAgo } from "../../ui/format";
import { IS_WEB_ADMIN } from "../../ui/platform";
import { Banner, Empty, Icon, Modal, Spinner, Tag } from "../../ui/primitives";
import { toast } from "../../ui/toast";

function when(b: LocalBackup): string {
  const t = Date.parse(b.createdAt);
  return Number.isFinite(t) ? new Date(t).toLocaleString("zh-CN", { hour12: false }) : b.fileName;
}

/** 相对时间；刚做完的那份写「刚刚」，不写「0 秒前」。 */
function ago(iso: string): string {
  const t = Date.parse(iso);
  return Number.isFinite(t) && Date.now() - t < 60_000 ? "刚刚" : timeAgo(iso);
}

async function reveal(path?: string) {
  try {
    await backup.reveal(path);
  } catch (err) {
    toast.error(path ? "打不开这份备份所在的位置" : "打不开备份目录", { detail: err });
  }
}

function isVaultBackup(b: LocalBackup): boolean {
  return b.reason === "encrypted-vault" || b.fileName.toLowerCase().endsWith(".aetherhub-vault");
}

type VaultModalState =
  | { mode: "export"; initialPath: string | null }
  | { mode: "import"; sourcePath: string; displayName: string };

export function LocalBackups({ isServer = IS_WEB_ADMIN }: { isServer?: boolean } = {}) {
  const [list, setList] = useState<LocalBackup[] | null>(null);
  /** 正在忙哪一件：`create` / `vault-export` / `vault-import`，或某个文件名。同一时刻只做一件，别让两个还原撞在一起。 */
  const [busy, setBusy] = useState<string | null>(null);
  /** 只记「清单一次都没读出来」：那时没有列表可看，就地说原因。 */
  const [error, setError] = useState<string | null>(null);
  const [vaultModal, setVaultModal] = useState<VaultModalState | null>(null);

  const reload = useCallback(async () => {
    try {
      setList(await backup.list());
      setError(null);
    } catch (err) {
      setError(errorText(err));
    }
  }, []);

  useEffect(() => {
    void reload();
  }, [reload]);

  async function create() {
    setBusy("create");
    try {
      const made = await backup.create();
      await reload();
      toast.ok(`已备份 ${made.fileName}`, {
        detail: bytes(made.sizeBytes),
        ...(isServer ? {} : { action: { label: "显示文件", onClick: () => void reveal(made.path) } }),
        // 带着动作键：给够时间去点。
        duration: 5000,
      });
    } catch (err) {
      toast.error("备份失败", { detail: err });
    } finally {
      setBusy(null);
    }
  }

  async function restore(b: LocalBackup) {
    const ok = await confirm(
      `用 ${when(b)} 的备份覆盖当前的账号、凭证、切号本和设置。\n\n` +
        (isServer
          ? "当前状态会先自动另存一份，还原错了能回来。还原完成后将刷新页面。"
          : "当前状态会先自动另存一份，还原错了能回来。还原完成后应用会重启。"),
      { title: "还原这份备份？", okLabel: isServer ? "还原并刷新" : "还原并重启", danger: true },
    );
    if (!ok) return;
    setBusy(b.fileName);
    try {
      await backup.restore(b.fileName);
    } catch (err) {
      toast.error("还原失败", { detail: err });
      setBusy(null);
      return;
    }
    if (isServer) {
      toast.ok("已还原，正在刷新页面…");
      await reload();
      setBusy(null);
      window.setTimeout(() => window.location.reload(), 600);
      return;
    }
    const id = toast.busy("已还原，正在重启…");
    try {
      await relaunch();
    } catch (err) {
      // 库已经换好了，只是没能自己重启：说清楚已经还原了，下一步是手动重开。
      toast.update(id, { tone: "bad", title: "已还原，但没能自动重启，请手动退出并重新打开 AetherHub", detail: errorText(err) });
      setBusy(null);
    }
  }

  async function remove(b: LocalBackup) {
    if (!(await confirm(`删除 ${when(b)} 的备份？`, { okLabel: "删除", danger: true }))) return;
    setBusy(b.fileName);
    try {
      await backup.remove(b.fileName);
      await reload();
      toast.ok("已删除备份");
    } catch (err) {
      toast.error("删除备份失败", { detail: err });
    } finally {
      setBusy(null);
    }
  }

  async function openImportVaultPicker() {
    if (isServer) {
      setVaultModal({ mode: "import", sourcePath: "", displayName: "服务器备份目录" });
      return;
    }
    try {
      const picked = await backup.pickVaultOpen();
      if (!picked) return;
      const parts = picked.split(/[\\/]/);
      const displayName = parts[parts.length - 1] || picked;
      setVaultModal({ mode: "import", sourcePath: picked, displayName });
    } catch (err) {
      toast.error("打开文件选择器失败", { detail: err });
    }
  }

  async function runExportVault(password: string, destPath: string | null) {
    const normalizedDest = destPath?.trim() || null;
    setBusy("vault-export");
    try {
      const made = await backup.exportVault(password, normalizedDest);
      setVaultModal(null);
      await reload();
      const canReveal = !isServer && !normalizedDest;
      toast.ok(`已导出加密包 ${made.fileName}`, {
        detail: normalizedDest ? `${bytes(made.sizeBytes)} · ${made.path}` : bytes(made.sizeBytes),
        ...(canReveal ? { action: { label: "显示文件", onClick: () => void reveal(made.path) } } : {}),
        duration: 5000,
      });
    } finally {
      setBusy(null);
    }
  }

  async function runImportVault(sourcePath: string, password: string) {
    setBusy("vault-import");
    try {
      await backup.importVault(sourcePath, password);
    } catch (err) {
      setBusy(null);
      throw err;
    }
    setVaultModal(null);
    if (isServer) {
      toast.ok("已解密还原，正在刷新页面…");
      await reload();
      setBusy(null);
      window.setTimeout(() => window.location.reload(), 600);
      return;
    }
    const id = toast.busy("已解密还原，正在重启…");
    try {
      await relaunch();
    } catch (err) {
      toast.update(id, { tone: "bad", title: "已解密还原，但没能自动重启，请手动退出并重新打开 AetherHub", detail: errorText(err) });
      setBusy(null);
    }
  }

  return (
    <section className="set-sect">
      <header className="set-sect-head is-wrap">
        <Icon name="database" size={14} className="set-sect-ico" />
        <h2>本地备份</h2>
        <span className="set-sect-acts">
          {!isServer ? (
            <button
              type="button"
              className="ti-key is-sm is-icon is-quiet tip-end"
              data-tip="打开备份目录"
              aria-label="打开备份目录"
              onClick={() => void reveal()}
            >
              <Icon name="folder" size={13} />
            </button>
          ) : null}
          <button
            type="button"
            className="ti-key is-sm"
            disabled={busy !== null}
            onClick={() => void openImportVaultPicker()}
          >
            <Icon name="download" size={13} />
            导入加密包
          </button>
          <button
            type="button"
            className="ti-key is-sm"
            disabled={busy !== null}
            title="导出 AES-256-GCM 加密迁移包 (.aetherhub-vault)"
            onClick={() => setVaultModal({ mode: "export", initialPath: null })}
          >
            <Icon name="lock" size={13} />
            {busy === "vault-export" ? "导出中…" : "加密导出"}
          </button>
          <button type="button" className="ti-key is-sm is-ink" disabled={busy !== null} onClick={() => void create()}>
            <Icon name="archive" size={13} />
            {busy === "create" ? "备份中…" : "立即备份"}
          </button>
        </span>
      </header>
      <p className="set-sect-sub">
        普通快照含明文凭证，仅本机用户可读；跨机迁移请使用加密导出 ·{" "}
        <code className="mono">{isServer ? "服务器备份目录" : "~/.aetherhub/backups"}</code>
      </p>

      {list === null ? (
        error ? (
          <Banner tone="bad" title="读不出备份清单" hint={error} />
        ) : (
          <div className="skeleton" style={{ height: 112, borderRadius: 12 }} />
        )
      ) : list.length === 0 ? (
        <Empty>还没有备份</Empty>
      ) : (
        <div className="opts">
          {list.map((b) => {
            const vault = isVaultBackup(b);
            return (
              <div className="opt" key={b.fileName}>
                <span className="opt-ico">
                  <Icon name={vault ? "lock" : "archive"} size={15} />
                </span>
                <div className="opt-copy">
                  <div className="opt-title">
                    <span className="selectable mono truncate">{when(b)}</span>
                    {b.reason === "pre-restore" ? <Tag>还原前自动备份</Tag> : null}
                    {vault ? <Tag>加密保险箱</Tag> : null}
                  </div>
                  <div className="opt-desc truncate">
                    {ago(b.createdAt)} · <span className="mono">{bytes(b.sizeBytes)}</span> ·{" "}
                    <span className="mono selectable">{b.fileName}</span>
                  </div>
                </div>
                <div className="opt-ctl">
                  <span className="opt-acts">
                    {vault ? (
                      <button
                        type="button"
                        className="btn btn-sm btn-quiet"
                        disabled={busy !== null}
                        onClick={() =>
                          setVaultModal({
                            mode: "import",
                            sourcePath: isServer ? b.fileName : b.path,
                            displayName: b.fileName,
                          })
                        }
                      >
                        <Icon name="lock" size={12} />
                        解密还原
                      </button>
                    ) : (
                      <button
                        type="button"
                        className="btn btn-sm btn-icon btn-quiet tip-end"
                        data-tip="还原"
                        aria-label="还原这份备份"
                        disabled={busy !== null}
                        onClick={() => void restore(b)}
                      >
                        <Icon name="undo" size={13} />
                      </button>
                    )}
                    <button
                      type="button"
                      className="btn btn-sm btn-icon btn-quiet btn-danger tip-end"
                      data-tip="删除"
                      aria-label="删除"
                      disabled={busy !== null}
                      onClick={() => void remove(b)}
                    >
                      <Icon name="trash" size={13} />
                    </button>
                  </span>
                </div>
              </div>
            );
          })}
        </div>
      )}

      {vaultModal ? (
        <VaultPasswordModal
          state={vaultModal}
          isServer={isServer}
          onClose={() => {
            if (busy === "vault-export" || busy === "vault-import") return;
            setVaultModal(null);
          }}
          onExport={runExportVault}
          onImport={runImportVault}
        />
      ) : null}
    </section>
  );
}

function VaultPasswordModal({
  state,
  isServer,
  onClose,
  onExport,
  onImport,
}: {
  state: VaultModalState;
  isServer: boolean;
  onClose: () => void;
  onExport: (password: string, destPath: string | null) => Promise<void>;
  onImport: (sourcePath: string, password: string) => Promise<void>;
}) {
  const isExport = state.mode === "export";
  const [password, setPassword] = useState("");
  const [confirmPassword, setConfirmPassword] = useState("");
  const [destPath, setDestPath] = useState<string | null>(isExport ? state.initialPath : null);
  const [sourcePath, setSourcePath] = useState<string>(isExport ? "" : state.sourcePath);
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState<string | null>(null);

  async function pickSavePath() {
    try {
      const picked = await backup.pickVaultSave();
      if (picked) setDestPath(picked);
    } catch (err) {
      setError(errorText(err));
    }
  }

  async function submit() {
    const trimmedSrc = sourcePath.trim();
    const trimmedDest = destPath?.trim() ?? "";
    if (!isExport && !trimmedSrc) {
      setError(isServer ? "请输入加密包文件名" : "请选择加密包文件");
      return;
    }
    const serverVaultRe = /^aetherhub-[A-Za-z0-9]+\.aetherhub-vault$/;
    if (!isExport && isServer && !serverVaultRe.test(trimmedSrc)) {
      setError("加密包文件名格式须为 aetherhub-<字母或数字>.aetherhub-vault");
      return;
    }
    if (isExport && isServer && trimmedDest && !serverVaultRe.test(trimmedDest)) {
      setError("导出文件名格式须为 aetherhub-<字母或数字>.aetherhub-vault（或留空自动生成）");
      return;
    }
    if (password.trim().length < 6) {
      setError("密码长度至少 6 位（首尾空格不计入）");
      return;
    }
    if (isExport && password !== confirmPassword) {
      setError("两次输入的密码不一致");
      return;
    }
    setSubmitting(true);
    setError(null);
    const pw = password;
    try {
      if (isExport) {
        await onExport(pw, trimmedDest || null);
      } else {
        await onImport(trimmedSrc, pw);
      }
      setPassword("");
      setConfirmPassword("");
    } catch (err) {
      setError(errorText(err));
      setSubmitting(false);
    }
  }

  const importMissingSrc = !isExport && !sourcePath.trim();
  const actionLabel = isExport
    ? "加密导出"
    : isServer
      ? "解密还原并刷新"
      : "解密还原并重启";

  return (
    <Modal
      compact
      title={isExport ? "加密导出保险箱" : "解密还原保险箱"}
      subtitle={
        isExport
          ? "使用 AES-256-GCM 打包整库（含凭证与设置），适合跨设备安全迁移。"
          : state.sourcePath
            ? `从 ${state.displayName} 解密并覆盖当前库；还原前会自动保留 pre-restore 安全备份并${isServer ? "刷新页面" : "重启应用"}。`
            : "从服务器备份目录中的 .aetherhub-vault 文件解密并覆盖当前库；还原前会自动保留 pre-restore 安全备份并刷新页面。"
      }
      onClose={onClose}
      footer={
        <>
          <button type="button" className="btn btn-sm" onClick={onClose} disabled={submitting}>
            取消
          </button>
          <button
            type="button"
            className={`btn btn-sm ${isExport ? "btn-primary" : "btn-danger"}`}
            disabled={submitting || importMissingSrc || password.trim().length < 6 || (isExport && confirmPassword !== password)}
            onClick={() => void submit()}
          >
            {submitting ? <Spinner /> : <Icon name="lock" size={13} />}
            {submitting ? (isExport ? "加密导出中…" : "解密还原中…") : actionLabel}
          </button>
        </>
      }
    >
      <form
        className="stack"
        style={{ gap: 12 }}
        onSubmit={(e) => {
          e.preventDefault();
          void submit();
        }}
      >
        {isExport ? (
          <div className="field">
            <div className="row-between" style={{ gap: 8 }}>
              <label htmlFor="vault-dest">{isServer ? "导出文件名（可选）" : "导出位置（可选）"}</label>
              {!isServer ? (
                <button type="button" className="linkish tiny" onClick={() => void pickSavePath()} disabled={submitting}>
                  选择保存路径…
                </button>
              ) : null}
            </div>
            <input
              id="vault-dest"
              className="input mono"
              readOnly={!isServer}
              value={destPath ?? ""}
              onChange={isServer ? (e) => setDestPath(e.target.value) : undefined}
              placeholder={
                isServer
                  ? "留空自动命名，或输入 aetherhub-20261225.aetherhub-vault"
                  : "留空默认保存到 ~/.aetherhub/backups/"
              }
            />
          </div>
        ) : (
          <div className="field">
            <label htmlFor="vault-src">{isServer ? "服务器备份目录内的加密包文件名" : "加密包路径"}</label>
            <input
              id="vault-src"
              className="input mono"
              readOnly={!isServer}
              autoFocus={isServer && !state.sourcePath}
              value={sourcePath}
              onChange={isServer ? (e) => setSourcePath(e.target.value) : undefined}
              placeholder={isServer ? "例如：aetherhub-20261225.aetherhub-vault" : undefined}
            />
          </div>
        )}

        <div className="field">
          <label htmlFor="vault-pw">保险箱密码（至少 6 位）</label>
          <input
            id="vault-pw"
            className="input"
            type="password"
            autoFocus={!isServer || isExport || Boolean(state.sourcePath)}
            autoComplete={isExport ? "new-password" : "current-password"}
            placeholder="请输入至少 6 位密码"
            value={password}
            onChange={(e) => setPassword(e.target.value)}
          />
        </div>

        {isExport ? (
          <div className="field">
            <label htmlFor="vault-pw2">确认密码</label>
            <input
              id="vault-pw2"
              className="input"
              type="password"
              autoComplete="new-password"
              placeholder="再次输入同一密码"
              value={confirmPassword}
              onChange={(e) => setConfirmPassword(e.target.value)}
            />
          </div>
        ) : null}

        {error ? <p className="chn-dialog-err" style={{ margin: 0 }}>{error}</p> : null}
      </form>
    </Modal>
  );
}
