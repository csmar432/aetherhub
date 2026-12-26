/**
 * 添加 / 编辑一家 API Key 供应商。
 *
 * 一把 API Key、一个兼容地址、一张模型清单 —— 和别的平台加一个号是同一件事。模型清单是这家能跑的
 * 上游 id：先「获取模型列表」从它那里拉，勾要用的；拉不到就手填。客户端怎么叫它们在「接入」
 * 里按客户端配。Key 在点保存时才交给 Rust，列表里之后只有尾号；编辑时 Key 留空表示不换。
 * 新建时底部有「同时放入通道」：新加的供应商默认不进任何通道，勾着它加完就能用。
 * 出错一律 toast：弹窗留着，填的东西不丢，改了再点一次。
 */
import { useMemo, useState, type CSSProperties, type ReactNode } from "react";
import { gateway, keyProviders } from "../../ipc/api";
import type { ApiFormat, AuthField, GatewayStatus, KeyProvider } from "../../ipc/types";
import {
  API_PRESETS,
  BUILTIN_POOL_API_FORMAT,
  channelMeta,
  type BuiltinPoolCategory,
} from "../../registry/channels";
import type { ProviderCategory } from "../../shell/nav";
import { Icon, Modal, Spinner } from "../../ui/primitives";
import { Select } from "../../ui/Select";
import { toast } from "../../ui/toast";
import { ChannelPickRow, initialChannelPick, type ChannelPick } from "./ChannelChips";
import { loadAutoPlace, saveAutoPlace } from "./channelPlacement";
import {
  builtinPoolCategoryOf,
  FORMAT_ORDER,
  baseUrlHint,
  cleanModels,
  formatPath,
  splitModels,
  type Preset,
} from "./keyModel";
import {
  DEFAULT_RISK_PRESELECT,
  RiskPreselectRow,
  type RiskPreselectValue,
} from "./RiskPreselectRow";

const MODAL_PRESETS: Preset[] = [
  { id: "custom", label: "自定义", website: "", baseUrl: "", format: "openai_chat", auth: "auth_token" },
  ...API_PRESETS.map(({ id, label, website, baseUrl, format, auth }) => ({
    id,
    label,
    website,
    baseUrl,
    format,
    auth,
  })),
];
import "./acct-chatgpt-provider.css";

interface Draft {
  name: string;
  website: string;
  baseUrl: string;
  apiKey: string;
  format: ApiFormat;
  auth: AuthField;
  models: string[];
}

const BUILTIN_POOL_DEFAULTS: Record<
  BuiltinPoolCategory,
  { baseUrl: string; models: string[]; keyPlaceholder: string; hint?: string }
> = {
  "amazon-quick": {
    baseUrl: "https://cell001.dp.appintegrations.us-east-1.prod.plato.ai.aws.dev",
    models: [
      "quick-balanced",
      "quick-balanced-think",
      "quick-smart",
      "quick-smart-think",
      "quick-fast",
      "quick-advanced",
      "quick-opus55",
    ],
    keyPlaceholder: "OIDC accessToken 或 SSO 凭证 JSON（支持多行粘贴）…",
  },
  trae: {
    baseUrl: "https://trae-api-cn.mchost.guru",
    models: [
      "Doubao-Seed-Evolving",
      "Doubao-Seed-2.1-Pro",
      "Doubao-Seed-2.1-Turbo",
      "Doubao-Seed-Code",
      "DeepSeek-V4-Pro-Official",
      "DeepSeek-V4-Flash-Official",
      "deepseek-v4.1-flash",
      "glm-5.3",
      "glm-5.3-flash",
      "glm-5.2",
      "kimi-k3",
      "kimi-k2.8-preview",
      "qwen3.8-max",
      "qwen3.8-flash",
      "minimax-m3",
    ],
    keyPlaceholder: "Cloud-IDE-JWT Token 或 storage.json 凭证（支持多行粘贴）…",
  },
  loomy: {
    baseUrl: "https://loomyad.xunfei.cn/api/v1",
    models: [
      "deepseek-v4-flash-0731",
      "MiniMax-M3",
      "Kimi-k2.6",
      "qwen-3.8-max",
      "GLM-5.3-Flash",
      "qwen3.8-flash",
      "spark-x",
      "mimo-v2.5",
    ],
    keyPlaceholder: 'session 或 {"session":"...","userid":"..."}（支持多行粘贴）…',
  },
  quwork: {
    baseUrl: "https://llm.quwork.cn/v1",
    models: [
      "deepseek-flash",
      "deepseek-v4-pro",
      "deepseek-v4-flash",
      "glm-5.3-flash",
      "glm-5.2",
      "kimi-k2.7-code",
      "kimi-k3",
      "qwen3.8-max",
      "qwen3.8-flash",
      "qwen3.7-plus",
      "MiniMax-M2.5",
      "Doubao-Seed-2.0-Code",
    ],
    keyPlaceholder: "Bearer Token 或含 X-QurWork-* 的凭证 JSON（支持多行粘贴）…",
  },
  raccoon: {
    baseUrl: "https://xiaohuanxiong.com/api/web/llm/v2",
    models: [
      "sn-sensenova-6-9-flash",
      "sn-sensenova-6-8-flash-lite",
      "sn-minimax-m4",
      "sn-glm-5-4",
      "sn-kimi-k3-1-pro",
      "sn-glm-5-3-flash",
      "sn-deepseek-v4-1-flash-1214",
      "sn-deepseek-v4-1-flash-1017",
    ],
    keyPlaceholder: "小浣熊 Bearer Token 或凭证 JSON（支持多行粘贴）…",
  },
  codearts: {
    baseUrl: "https://snap-access.cn-north-4.myhuaweicloud.com",
    models: [
      "glm-5.3",
      "GLM-5.2",
      "glm-5.2-sft-harmony",
      "openpangu-2.0-pro",
      "openpangu-2.0-flash",
      "deepseek-v4.1-flash",
      "Qwen3-VL-235B",
      "kimi-k2.6-vl",
    ],
    keyPlaceholder: "ak:sk[:security_token[:auth_token]] 或凭证 JSON（支持多行粘贴）…",
  },
  kimicode: {
    baseUrl: "https://api.kimi.com/coding/v1",
    models: [
      "kimi-for-coding",
      "kimi-for-coding-highspeed",
      "kimi-k3.1-pro",
      "kimi-k3.1-pro-highspeed",
      "kimi-k3",
      "kimi-k2.8-code",
      "kimi-k2.7-code",
      "kimi-k2.6",
      "kimi-k2.5",
      "kimi-k2-thinking",
    ],
    keyPlaceholder: "Kimi Code OAuth Token 或 credentials JSON（支持多行粘贴）…",
  },
  catpaw: {
    baseUrl: "https://ai.catpaw.meituan.com",
    models: [
      "LongCat-2.0",
      "deepseek-v4-flash",
      "deepseek-v4-pro",
      "glm-5.3-flash",
      "glm-5.2",
      "MiniMax-M3",
      "kimi-k3",
    ],
    keyPlaceholder: "X-Passport-Token / token::uid / auth.json（支持多行粘贴）…",
  },
  workbuddy: {
    baseUrl: "https://copilot.tencent.com",
    models: [
      "hy4flash-free",
      "hy4std",
      "hy4flash",
      "deepseek-v4.1-flash",
      "deepseek-v4-pro",
      "glm-5.4",
      "glm-5.3",
      "glm-5.3-flash",
      "glm-5.2",
      "kimi-k3.1-pro",
      "kimi-k3-1",
      "minimax-m4",
      "step-5",
      "mimo-v2.6-pro",
    ],
    keyPlaceholder: "accessToken、token::userId 或凭证 JSON（支持多行粘贴）…",
  },
  doubao: {
    baseUrl: "https://www.doubao.com",
    models: [
      "auto",
      "doubao-2.1-pro",
      "doubao-2.1-lite",
      "doubao-2.1-turbo",
      "doubao-fast",
      "deepseek-v4.1-flash",
      "deepseek-v4-pro",
      "kimi-k3",
      "kimi-k3.1-pro",
      "kimi-k3.1-pro-highspeed",
      "glm-5.3",
      "glm-5.3-flash",
      "glm-5.4",
      "qwen3.8-flash",
      "qwen3.8-max",
      "qwen4-max",
    ],
    keyPlaceholder: "sessionid=...; ttwid=... 或完整 Cookie / JSON（支持多行粘贴）…",
    hint: "支持豆包工作多模型（DeepSeek / Kimi / GLM / Qwen / 豆包 2.1），支持从上游实时同步最新模型目录。",
  },
  "qwen-code": {
    baseUrl: "https://portal.qwen.ai/v1",
    models: [
      "qwen3-coder-plus",
      "qwen3.8-coder-plus",
      "qwen3.8-max",
      "qwen3.8-flash",
      "qwen-vl-max",
      "coder-model",
      "vision-model",
    ],
    keyPlaceholder: "Qwen Code OAuth Token 或 ~/.qwen/oauth_creds.json（支持多行粘贴）…",
    hint: "支持通义 Qwen Code RFC 8628 设备码授权与 ~/.qwen 一键同步，凭证兼容 OAuth JSON 或裸 Bearer Token。",
  },
  iflow: {
    baseUrl: "https://apis.iflow.cn/v1",
    models: [
      "Qwen3-Coder",
      "qwen3-coder-plus",
      "qwen3-235b-a22b-thinking-2507",
      "kimi-k2",
      "kimi-k2-0905",
      "glm-4.6",
      "glm-5.3",
      "deepseek-v3.2",
      "deepseek-r1",
    ],
    keyPlaceholder: "sk-... API Key、BXAuth=... Cookie 或 ~/.iflow/settings.json（支持多行粘贴）…",
    hint: "支持心流 iFlow 隔离窗口 BXAuth 自动捕获与 ~/.iflow 一键同步，凭证兼容 API Key、BXAuth Cookie 与 Netscape/JSON。",
  },
  "bailian-coding": {
    baseUrl: "https://coding.dashscope.aliyuncs.com/v1",
    models: [
      "qwen3-coder-plus",
      "qwen3.8-coder-plus",
      "qwen3.8-max",
      "qwen3.8-flash",
      "glm-5.3",
      "deepseek-v3.2",
      "deepseek-r1",
      "kimi-k2.5",
    ],
    keyPlaceholder: "sk-sp-... API Key 或凭证 JSON（支持国内版 / 国际版端点）…",
    hint: "支持阿里云百炼 Coding Plan 国内版（coding.dashscope.aliyuncs.com）与国际版（coding-intl.dashscope.aliyuncs.com），凭证填 sk-sp-* Key 并自动附加 Coding UA。",
  },
  "opencode-zen": {
    baseUrl: "https://opencode.ai/zen/v1",
    models: [
      "deepseek-v4-flash-free",
      "minimax-m2.5-free",
      "glm-5.3-flash-free",
      "qwen3.8-coder-free",
      "claude-sonnet-4-6",
      "gpt-5.4",
      "gemini-2.5-pro",
    ],
    keyPlaceholder: "oc_sk_... API Key、auth.json 或 public（免费公共池）…",
    hint: '支持 OpenCode Zen 免费公共池（凭证填 "public" 免注册直用）以及 oc_sk_* Key / 本机 OpenCode auth.json。',
  },
};

const MULTILINE_CREDENTIAL_POOLS = new Set<BuiltinPoolCategory>([
  "codearts",
  "amazon-quick",
  "trae",
  "loomy",
  "quwork",
  "workbuddy",
  "catpaw",
  "kimicode",
  "raccoon",
  "doubao",
  "qwen-code",
  "iflow",
  "bailian-coding",
  "opencode-zen",
]);

function fromProvider(p: KeyProvider | null, defaultCategory?: ProviderCategory): Draft {
  if (p) {
    return {
      name: p.name,
      website: p.website ?? "",
      baseUrl: p.baseUrl,
      apiKey: "",
      format: p.apiFormat,
      auth: p.authField,
      models: [...p.models],
    };
  }
  if (defaultCategory && defaultCategory !== "presets" && defaultCategory in BUILTIN_POOL_API_FORMAT) {
    const cat = defaultCategory as BuiltinPoolCategory;
    const format = BUILTIN_POOL_API_FORMAT[cat];
    const defaults = BUILTIN_POOL_DEFAULTS[cat];
    const meta = channelMeta(cat);
    return {
      name: "",
      website: "",
      baseUrl: meta?.regionOptions?.[0]?.baseUrl ?? defaults.baseUrl,
      apiKey: "",
      format,
      auth: "auth_token",
      models: [...defaults.models],
    };
  }
  return { name: "", website: "", baseUrl: "", apiKey: "", format: "openai_chat", auth: "auth_token", models: [] };
}

/** 下拉里写全名；卡片和筛子上用 `formatLabel` 的短名。 */
const FORMAT_NAME: Record<ApiFormat, string> = {
  anthropic: "Anthropic Messages",
  openai_chat: "OpenAI Chat",
  openai_responses: "OpenAI Responses",
  copilot: "GitHub Copilot 原生",
  amazon_quick: "Amazon Quick (WS EventStream)",
  trae: "Trae IDE (Cloud-IDE-JWT)",
  loomy: "Loomy 原生",
  quwork: "QuWork 原生",
  raccoon: "商汤小浣熊 (桌面 1.3.2 桌面头)",
  codearts: "华为云 CodeArts",
  kimicode: "Kimi Code (OAuth)",
  catpaw: "美团 CatPaw (Direct SSE)",
  workbuddy: "WorkBuddy 原生",
  doubao: "豆包桌面端原生",
  qwen_code: "通义 Qwen Code (OAuth)",
  iflow: "心流 iFlow (CLI / BXAuth)",
  bailian_coding: "百炼 Coding Plan (sk-sp-*)",
  opencode_zen: "OpenCode Zen (Free / oc_sk_*)",
};

const FORMAT_OPTIONS = FORMAT_ORDER.map((f) => ({
  value: f,
  label: FORMAT_NAME[f],
  meta: <span className="cgp-opt-meta">{formatPath(f)}</span>,
}));

const AUTH_OPTIONS: Array<{ value: AuthField; label: string; meta: ReactNode }> = [
  { value: "auth_token", label: "Authorization: Bearer", meta: "中转常用" },
  { value: "api_key", label: "x-api-key", meta: "Anthropic 官方" },
];

export function KeyProviderModal({
  initial,
  defaultCategory,
  status = null,
  onClose,
  onSaved,
}: {
  initial: KeyProvider | null;
  /** 从具体内置号池打开时传入，自动预填接口格式、默认地址与推荐模型。 */
  defaultCategory?: ProviderCategory;
  /** 页面拉着的网关状态：「同时放入通道」列这个平台已有的通道。 */
  status?: GatewayStatus | null;
  onClose: () => void;
  /** `pick` 是「同时放入通道」的取值；编辑时没有这一行，给 null。 */
  onSaved: (provider: KeyProvider, pick: ChannelPick | null) => void;
}) {
  const editing = initial != null;
  const builtinCat: BuiltinPoolCategory | null =
    !editing && defaultCategory && defaultCategory !== "presets" && defaultCategory in BUILTIN_POOL_API_FORMAT
      ? (defaultCategory as BuiltinPoolCategory)
      : null;
  const builtinMeta = builtinCat ? channelMeta(builtinCat) : undefined;
  const [draft, setDraft] = useState<Draft>(() => fromProvider(initial, defaultCategory));
  const [preset, setPreset] = useState("custom");
  const [catalog, setCatalog] = useState<string[] | null>(null);
  const [filter, setFilter] = useState("");
  const [typed, setTyped] = useState("");
  const [fetching, setFetching] = useState(false);
  const [saving, setSaving] = useState(false);
  const [showKey, setShowKey] = useState(() => Boolean(builtinCat));
  const [pick, setPick] = useState<ChannelPick>(() => initialChannelPick(status, "provider", loadAutoPlace()));
  const [risk, setRisk] = useState<RiskPreselectValue>(DEFAULT_RISK_PRESELECT);
  const formatCat = builtinPoolCategoryOf(draft.format);
  const activeBuiltinCat: BuiltinPoolCategory | null =
    builtinCat ?? (formatCat !== "presets" ? (formatCat as BuiltinPoolCategory) : null);
  const activeMeta = activeBuiltinCat ? channelMeta(activeBuiltinCat) : undefined;
  const useMultilineCred = Boolean(activeBuiltinCat && MULTILINE_CREDENTIAL_POOLS.has(activeBuiltinCat));

  function patch(partial: Partial<Draft>) {
    setDraft((d) => ({ ...d, ...partial }));
  }

  function applyPreset(p: Preset) {
    setPreset(p.id);
    setCatalog(null);
    if (p.id === "custom") return;
    setDraft((d) => {
      const namedByPreset = MODAL_PRESETS.some((x) => x.id !== "custom" && x.label === d.name.trim());
      return {
        ...d,
        name: !d.name.trim() || namedByPreset ? p.label : d.name,
        website: p.website,
        baseUrl: p.baseUrl,
        format: p.format,
        auth: p.auth,
      };
    });
  }

  const has = (id: string) => draft.models.some((m) => m.toLowerCase() === id.toLowerCase());
  const toggle = (id: string) => patch({ models: has(id) ? draft.models.filter((m) => m.toLowerCase() !== id.toLowerCase()) : [...draft.models, id] });
  const addTyped = () => {
    const more = splitModels(typed);
    if (!more.length) return;
    patch({ models: cleanModels([...draft.models, ...more]) });
    setTyped("");
  };

  const shown = useMemo(() => {
    const kw = filter.trim().toLowerCase();
    return (catalog ?? []).filter((id) => !kw || id.toLowerCase().includes(kw));
  }, [catalog, filter]);

  const keyMissing = !editing && !draft.apiKey.trim();
  const blocked = !draft.name.trim() || !draft.baseUrl.trim() || keyMissing || draft.models.length === 0;

  async function fetchModels() {
    setFetching(true);
    try {
      const ids = await keyProviders.models({
        baseUrl: draft.baseUrl,
        apiFormat: draft.format,
        authField: draft.auth,
        apiKey: draft.apiKey.trim() || null,
        providerId: initial?.id ?? null,
      });
      setCatalog(ids);
      setFilter("");
      if (ids.length === 0) toast.info("它没报出任何模型", { detail: "手动加几个模型 id 也行。" });
    } catch (err) {
      toast.error("没拉到模型列表", { detail: err });
    } finally {
      setFetching(false);
    }
  }

  async function save() {
    setSaving(true);
    try {
      const saved = await keyProviders.save({
        id: initial?.id ?? null,
        name: draft.name,
        website: draft.website.trim() || null,
        baseUrl: draft.baseUrl,
        apiFormat: draft.format,
        authField: draft.auth,
        models: draft.models,
        apiKey: draft.apiKey.trim() || null,
      });
      if (!editing && (risk.proxyNodeId || risk.autoPinMachineId)) {
        const poolCat = builtinPoolCategoryOf(saved.apiFormat);
        const plat = poolCat === "presets" ? "provider" : poolCat;
        await gateway
          .applyAccountIsolation({
            platform: plat,
            accountId: saved.id,
            accountLabel: saved.name,
            proxyNodeId: risk.proxyNodeId.trim() || null,
            autoPinMachineId: risk.autoPinMachineId,
          })
          .catch(() => {});
      }
      onSaved(saved, editing || activeBuiltinCat ? null : pick);
    } catch (err) {
      toast.error(editing ? "没能保存" : "没能添加", { detail: err });
      setSaving(false);
    }
  }

  return (
    <Modal
      wide
      className="prov-modal"
      title={editing ? `编辑 ${initial.name}` : builtinMeta ? `添加 ${builtinMeta.label} 账号` : "添加供应商"}
      subtitle={
        builtinMeta && builtinCat
          ? BUILTIN_POOL_DEFAULTS[builtinCat].hint ?? `已预填 ${builtinMeta.label} 协议格式与默认端点；凭证仅存在本机。`
          : "一把 API Key、一个地址、一张模型清单。Key 只存在本机。"
      }
      onClose={onClose}
      footer={
        <>
          <span className="faint tiny grow">{blocked ? (draft.models.length === 0 ? "至少要有一个模型" : keyMissing ? "还差 API Key" : "还差名称或地址") : `${draft.models.length} 个模型`}</span>
          <button type="button" className="btn" onClick={onClose} disabled={saving}>
            取消
          </button>
          <button type="button" className="btn btn-primary" disabled={saving || blocked} onClick={() => void save()}>
            {saving ? <Spinner /> : null}
            {editing ? "保存" : "添加"}
          </button>
        </>
      }
    >
      <div className="stack" style={{ gap: 14 }}>
        {!editing && !builtinCat ? (
          <div className="prov-preset-box" role="group" aria-label="常用供应商预设">
            <div className="prov-preset-cap">
              <span>快速套用预设</span>
              <span className="prov-preset-count num">{MODAL_PRESETS.length - 1} 家内置端点</span>
            </div>
            <div className="prov-preset-grid">
              {MODAL_PRESETS.map((p) => (
                <button
                  key={p.id}
                  type="button"
                  className={`chan-chip prov-preset-chip${preset === p.id ? " is-active" : ""}`}
                  aria-pressed={preset === p.id}
                  title={p.baseUrl || "手动填写任意兼容端点"}
                  onClick={() => applyPreset(p)}
                >
                  <span className="truncate">{p.label}</span>
                </button>
              ))}
            </div>
          </div>
        ) : null}

        <div className="fsect">
          <div className="pform-grid">
            <Field label="名称" id="prov-name">
              <input
                id="prov-name"
                className="input"
                value={draft.name}
                onChange={(e) => patch({ name: e.target.value })}
                placeholder={builtinMeta ? `例如 ${builtinMeta.label}-1` : "例如 DeepSeek"}
                autoFocus={!editing}
              />
            </Field>
            <Field label="接口格式">
              <Select<ApiFormat>
                value={draft.format}
                options={FORMAT_OPTIONS}
                onChange={(format) => patch({ format })}
                label="接口格式"
              />
            </Field>
          </div>
          <Field label="请求地址" id="prov-url">
            {activeMeta?.regionOptions?.length ? (
              <div className="connect-chans-bar" role="group" aria-label="站点区域" style={{ marginBottom: 6 }}>
                {activeMeta.regionOptions.map((r) => {
                  const active = draft.baseUrl.trim().replace(/\/+$/, "") === r.baseUrl.replace(/\/+$/, "");
                  return (
                    <button
                      key={r.value}
                      type="button"
                      className={`chan-chip${active ? " is-active" : ""}`}
                      aria-pressed={active}
                      onClick={() => patch({ baseUrl: r.baseUrl })}
                    >
                      {r.label}
                    </button>
                  );
                })}
              </div>
            ) : null}
            <input id="prov-url" className="input mono" value={draft.baseUrl} onChange={(e) => patch({ baseUrl: e.target.value })} placeholder={draft.format === "anthropic" ? "https://api.example.com/anthropic" : "https://api.example.com/v1"} spellCheck={false} />
            <p className="subtitle" style={{ margin: 0, maxWidth: "none" }}>
              {(activeBuiltinCat && BUILTIN_POOL_DEFAULTS[activeBuiltinCat].hint) || baseUrlHint(draft.format)}
            </p>
          </Field>
          {useMultilineCred ? (
            <>
              <Field
                label="凭证 / JSON / Cookie"
                id="prov-key"
                aside={
                  <button
                    type="button"
                    className="linkish tiny"
                    onClick={() => setShowKey((v) => !v)}
                    tabIndex={-1}
                  >
                    {showKey ? "隐藏内容" : "显示明文"}
                  </button>
                }
              >
                <textarea
                  id="prov-key"
                  className="textarea mono"
                  rows={3}
                  style={!showKey ? ({ WebkitTextSecurity: "disc" } as CSSProperties) : undefined}
                  value={draft.apiKey}
                  autoComplete="off"
                  spellCheck={false}
                  onChange={(e) => patch({ apiKey: e.target.value })}
                  placeholder={
                    editing
                      ? initial.keyTail
                        ? `留空不换，现在是 ••••${initial.keyTail}`
                        : "留空不换"
                      : activeBuiltinCat
                        ? BUILTIN_POOL_DEFAULTS[activeBuiltinCat].keyPlaceholder
                        : "粘贴凭证 JSON / Cookie / Token…"
                  }
                />
              </Field>
              <Field label="网站" id="prov-site">
                <input
                  id="prov-site"
                  className="input"
                  value={draft.website}
                  onChange={(e) => patch({ website: e.target.value })}
                  placeholder="可不填，给自己看"
                  spellCheck={false}
                />
              </Field>
            </>
          ) : (
            <div className="pform-grid">
              <Field label="API Key" id="prov-key">
                <div className="input-wrap">
                  <input
                    id="prov-key"
                    className="input mono"
                    type={showKey ? "text" : "password"}
                    value={draft.apiKey}
                    autoComplete="off"
                    spellCheck={false}
                    onChange={(e) => patch({ apiKey: e.target.value })}
                    placeholder={
                      editing
                        ? initial.keyTail
                          ? `留空不换，现在是 ••••${initial.keyTail}`
                          : "留空不换"
                        : "sk-…"
                    }
                  />
                  <button type="button" className="input-eye" onClick={() => setShowKey((v) => !v)} aria-label={showKey ? "隐藏 Key" : "显示 Key"} tabIndex={-1}>
                    <Icon name={showKey ? "eyeOff" : "eye"} size={14} />
                  </button>
                </div>
              </Field>
              {draft.format === "anthropic" ? (
                <Field label="Key 放在">
                  <Select<AuthField> value={draft.auth} options={AUTH_OPTIONS} onChange={(auth) => patch({ auth })} label="Key 放在哪个请求头" />
                </Field>
              ) : (
                <Field label="网站" id="prov-site">
                  <input id="prov-site" className="input" value={draft.website} onChange={(e) => patch({ website: e.target.value })} placeholder="可不填，给自己看" spellCheck={false} />
                </Field>
              )}
            </div>
          )}
        </div>

        <div className="fsect">
          <div className="fsect-cap">
            <span>模型</span>
            <button type="button" className="btn btn-sm btn-quiet" disabled={fetching || !draft.baseUrl.trim() || (!draft.apiKey.trim() && !initial)} onClick={() => void fetchModels()}>
              {fetching ? <Spinner /> : <Icon name="refresh" size={12} />}
              获取模型列表
            </button>
          </div>
          <p className="subtitle" style={{ margin: 0 }}>
            网关里写成 <code className="mono">{activeBuiltinCat ?? "provider"}/模型</code>。同一个模型有几家都声明时，按通道里的顺序接力。
          </p>

          {draft.models.length ? (
            <div className="pchips">
              {draft.models.map((m) => (
                <span key={m} className="pchip mono">
                  {m}
                  <button type="button" aria-label={`去掉 ${m}`} onClick={() => toggle(m)}>
                    <Icon name="close" size={10} />
                  </button>
                </span>
              ))}
            </div>
          ) : null}

          <div className="row" style={{ gap: 6 }}>
            <input
              className="input mono"
              value={typed}
              onChange={(e) => setTyped(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter") {
                  e.preventDefault();
                  addTyped();
                }
              }}
              placeholder="手动加模型 id，回车添加，一次可贴几个"
              spellCheck={false}
            />
            <button type="button" className="btn btn-sm" disabled={!typed.trim()} onClick={addTyped}>
              添加
            </button>
          </div>

          {catalog ? (
            <div className="pcat">
              <div className="row-between" style={{ gap: 8 }}>
                <input className="input" value={filter} onChange={(e) => setFilter(e.target.value)} placeholder={`在 ${catalog.length} 个里筛选`} />
                <span className="row" style={{ gap: 4, flex: "none" }}>
                  <button type="button" className="btn btn-sm btn-quiet" onClick={() => patch({ models: cleanModels([...draft.models, ...shown]) })}>
                    全选{filter ? "筛出的" : ""}
                  </button>
                  <button type="button" className="btn btn-sm btn-quiet" onClick={() => patch({ models: draft.models.filter((m) => !shown.some((s) => s.toLowerCase() === m.toLowerCase())) })}>
                    全不选
                  </button>
                </span>
              </div>
              <div className="pcat-list">
                {shown.slice(0, 300).map((id) => (
                  <label key={id} className={`pcat-row${has(id) ? " is-on" : ""}`}>
                    <input type="checkbox" className="tick" checked={has(id)} onChange={() => toggle(id)} />
                    <span className="mono truncate">{id}</span>
                  </label>
                ))}
                {!shown.length ? <span className="faint tiny">没有对得上的。</span> : null}
              </div>
            </div>
          ) : null}
        </div>

        {editing ? null : (
          <RiskPreselectRow value={risk} onChange={setRisk} disabled={saving} compact />
        )}

        {editing || activeBuiltinCat ? null : (
          <ChannelPickRow
            status={status}
            platform="provider"
            platformLabel="供应商"
            unit="家"
            value={pick}
            disabled={saving}
            onChange={(next) => {
              setPick(next);
              saveAutoPlace(next.on);
            }}
          />
        )}
      </div>
    </Modal>
  );
}

/** 一个表单字段。下拉（`Select`）是一枚按钮、自己带 aria-label，不给 `id` 就不挂 `htmlFor`。 */
function Field({
  id,
  label,
  aside,
  children,
}: {
  id?: string;
  label: string;
  aside?: ReactNode;
  children: ReactNode;
}) {
  return (
    <div className="field">
      {aside ? (
        <div className="row-between" style={{ gap: 8 }}>
          <label htmlFor={id}>{label}</label>
          {aside}
        </div>
      ) : (
        <label htmlFor={id}>{label}</label>
      )}
      {children}
    </div>
  );
}
