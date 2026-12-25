/**
 * 本地备份：`~/.roviix/backups` 下的整库快照。
 *
 * 一份快照就是一个完整的 `nexus.db`：账号、凭证、切号本、登录态备份、设置全在里面，
 * 拷到另一台机器上还原就是搬家。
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
import { Banner, Empty, Icon, Tag } from "../../ui/primitives";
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

export function LocalBackups() {
  const [list, setList] = useState<LocalBackup[] | null>(null);
  /** 正在忙哪一件：`create`，或某个文件名。同一时刻只做一件，别让两个还原撞在一起。 */
  const [busy, setBusy] = useState<string | null>(null);
  /** 只记「清单一次都没读出来」：那时没有列表可看，就地说原因。 */
  const [error, setError] = useState<string | null>(null);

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
        action: { label: "显示文件", onClick: () => void reveal(made.path) },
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
        "当前状态会先自动另存一份，还原错了能回来。还原完成后应用会重启。",
      { title: "还原这份备份？", okLabel: "还原并重启", danger: true },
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

  return (
    <section className="set-sect">
      <header className="set-sect-head">
        <Icon name="database" size={14} className="set-sect-ico" />
        <h2>本地备份</h2>
        <span className="set-sect-acts">
          <button
            type="button"
            className="btn btn-sm btn-icon btn-soft tip-end"
            data-tip="打开备份目录"
            aria-label="打开备份目录"
            onClick={() => void reveal()}
          >
            <Icon name="folder" size={13} />
          </button>
          <button type="button" className="btn btn-sm btn-primary" disabled={busy !== null} onClick={() => void create()}>
            <Icon name="archive" size={13} />
            {busy === "create" ? "备份中…" : "立即备份"}
          </button>
        </span>
      </header>
      <p className="set-sect-sub">
        整库快照，含明文凭证，仅本机用户可读 · <code className="mono">~/.aetherhub/backups</code>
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
          {list.map((b) => (
            <div className="opt" key={b.fileName}>
              <span className="opt-ico">
                <Icon name="archive" size={15} />
              </span>
              <div className="opt-copy">
                <div className="opt-title">
                  <span className="selectable mono truncate">{when(b)}</span>
                  {b.reason === "pre-restore" ? <Tag>还原前自动备份</Tag> : null}
                </div>
                <div className="opt-desc truncate">
                  {ago(b.createdAt)} · <span className="mono">{bytes(b.sizeBytes)}</span> ·{" "}
                  <span className="mono selectable">{b.fileName}</span>
                </div>
              </div>
              <div className="opt-ctl">
                <span className="opt-acts">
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
          ))}
        </div>
      )}
    </section>
  );
}
