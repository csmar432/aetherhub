/**
 * 批量粘贴的那一页：一个大输入框 + 解析预览。
 *
 * **先预览再确认。** 清单来自各种地方、格式极乱，用户得先看清「会收哪 12 个、剩下
 * 3 个为什么不收」再按导入 —— 一步到位的导入出了偏差只能事后收拾。
 *
 * 解析在 Rust 侧做（`aetherhub_accounts::import`），前端只拿到「邮箱 + 收不收 + 原因」，
 * 明文凭证从没出过 Rust。同一个框也吃本应用导出的 `accounts.json` 全文。
 *
 * 预览里颜色只给那三个计数前面的点（收下绿、跳过琥珀、看不懂红）；每一行带着的凭证种类是中性小标，
 * 邮箱照全局开关打码。
 */
import { useState } from "react";
import type { ImportPreview } from "../../ipc/types";
import { Banner, Spinner } from "../../ui/primitives";
import { shownEmail, useEmailMask } from "../../ui/privacy";
import "./acct-cursor.css";

const SAMPLE = `支持这些写法，混在一起也行：

a@example.com----邮箱密码----Cursor密码
b@example.com----Cursor密码----2026-08-07 01:01
c@example.com----eyJhbGciOi…   ← refresh token
d@example.com----crsr_…        ← User API Key，可查基础用量

第1个：d@example.com
登录密码：xxx  邮箱密码：yyy

也可以把导出的 accounts.json 整份粘进来。`;

export function ImportPanel({
  text,
  parsing,
  preview,
  onChange,
}: {
  text: string;
  parsing: boolean;
  preview: ImportPreview | null;
  onChange: (next: string) => void;
}) {
  return (
    <>
      <textarea
        className="textarea imp-text"
        value={text}
        autoFocus
        spellCheck={false}
        placeholder={SAMPLE}
        onChange={(e) => onChange(e.target.value)}
      />

      {parsing ? (
        <div className="row faint tiny">
          <Spinner /> 正在解析…
        </div>
      ) : null}

      {preview ? <PreviewPanel preview={preview} /> : null}
    </>
  );
}

function PreviewPanel({ preview }: { preview: ImportPreview }) {
  const [masked] = useEmailMask();
  const [onlyAccepted, setOnlyAccepted] = useState(false);
  const rows = onlyAccepted ? preview.rows.filter((r) => r.accepted) : preview.rows;

  if (preview.rows.length === 0 && preview.skipped.length === 0) {
    return <Banner tone="warn" title="没解析出账号" hint="每行至少要有一个邮箱地址。" />;
  }

  return (
    <div className="stack" style={{ gap: 8 }}>
      <div className="cur-imp-head">
        <div className="cur-imp-stats">
          <span className="cur-imp-stat">
            <i className="status-dot is-long_lived" />
            收下 <b>{preview.acceptedCount}</b>
          </span>
          {preview.rejectedCount > 0 ? (
            <span className="cur-imp-stat">
              <i className="status-dot is-logged_out" />
              跳过 <b>{preview.rejectedCount}</b>
            </span>
          ) : null}
          {preview.skipped.length > 0 ? (
            <span className="cur-imp-stat">
              <i className="status-dot is-dead" />
              看不懂 <b>{preview.skipped.length}</b> 行
            </span>
          ) : null}
        </div>
        {preview.rejectedCount > 0 ? (
          <button type="button" className="ti-key is-sm is-quiet" onClick={() => setOnlyAccepted(!onlyAccepted)}>
            {onlyAccepted ? "显示全部" : "只看会收下的"}
          </button>
        ) : null}
      </div>

      <div className="imp-rows">
        {rows.map((r) => (
          <div key={r.email} className={r.accepted ? "imp-row" : "imp-row is-out"}>
            <span className="imp-mark">{r.accepted ? "✓" : "—"}</span>
            <span className="grow truncate selectable mono">{shownEmail(r.email, masked)}</span>
            <span className="cur-imp-kinds">
              {r.hasRefresh ? <span className="cur-imp-kind">token</span> : null}
              {!r.hasRefresh && r.hasAccess ? <span className="cur-imp-kind">仅会话</span> : null}
              {r.hasApiKey ? <span className="cur-imp-kind">API Key</span> : null}
              {r.hasPassword ? <span className="cur-imp-kind">密码</span> : null}
              {r.hasEmailPassword ? <span className="cur-imp-kind">邮箱密码</span> : null}
            </span>
            {!r.accepted ? (
              <span className="imp-reason truncate" title={r.reason}>
                {r.reason}
              </span>
            ) : null}
          </div>
        ))}
      </div>

      {preview.skipped.length > 0 ? (
        <details className="imp-skipped">
          <summary>{preview.skipped.length} 行没认出来，原样列在这里</summary>
          <pre>{preview.skipped.join("\n")}</pre>
        </details>
      ) : null}
    </div>
  );
}
