/**
 * 一张模型卡：叫什么、从哪来、多少钱、有什么限制、试一下。
 *
 * 名字在前、来源在后：以前一行写「同行好友（张工的ubuntu工作站)/gpt…」，最该认的模型名被前缀挤成了省略号。
 * 价格是每百万 tokens 的美元价（出图按张、视频按秒），四格不垫底色，单位跟在数字后面一个小小的 /M ——
 * 以前每格都写「/ 1M」，窄一点的卡里全被截成「$1.25 / …」。查不到官方单价时是估的，数字前标「≈」。
 * 只有一个档位时不摆档位：一屏卡片每张都写着 standard 是噪音。档位是一枚枚可复制的 id，
 * 不是能切换的页签——点一下复制它，不改变卡片上的任何东西。
 */
import { useEffect, useRef, useState } from "react";
import type { Modality } from "../ipc/models";
import { formatPrice, resolveModelPrice } from "../gateway/pricing";
import { ShellIcon } from "../shell/ShellIcon";
import { vendorLabel, type ModelCardGroup } from "../ui/models";
import { Icon } from "../ui/primitives";
import { toast } from "../ui/toast";
import { VendorLogo } from "./VendorLogo";

const MODALITY_LABEL: Record<Modality, string> = { chat: "对话", image: "图片", video: "视频" };

const ESTIMATED = "未收录官方单价，按默认费率估算";

export function ModelCard({
  g,
  onTry,
}: {
  g: ModelCardGroup;
  onTry: (id: string) => void;
}) {
  const [copied, setCopied] = useState("");
  const defaultPrimary =
    g.variants.find((v) => v.variant === "standard")?.id ??
    g.variants.find((v) => v.variant === "medium")?.id ??
    g.variants[0]?.id ??
    g.title;
  const [selectedId, setSelectedId] = useState(defaultPrimary);
  const timer = useRef<number | undefined>(undefined);
  useEffect(() => () => window.clearTimeout(timer.current), []);
  useEffect(() => {
    setSelectedId(defaultPrimary);
  }, [defaultPrimary]);

  async function copy(id: string) {
    try {
      await navigator.clipboard.writeText(id);
    } catch (e) {
      // 没复制上就别亮「已复制」——以前 catch 掉之后照样打勾，用户粘出来的是上一次的东西。
      toast.error("复制失败", { detail: e });
      return;
    }
    setCopied(id);
    window.clearTimeout(timer.current);
    timer.current = window.setTimeout(() => setCopied(""), 1500);
  }

  const chat = g.modality === "chat";
  const primary = g.variants.some((v) => v.id === selectedId) ? selectedId : defaultPrimary;
  const price = resolveModelPrice(primary, g.modality);
  const estimated = Boolean(price.estimated);

  // 「通道/模型」拆成两行：模型名是主角，通道前缀退到下面一行。
  // Mesh 设备的前缀是小写过的设备名，下面那行改写它本来的名字。
  const slash = g.title.indexOf("/");
  const rawSource = slash > 0 ? g.title.slice(0, slash) : "";
  const source =
    g.vendor === "aetherhub-mesh" && g.vendorLabel
      ? g.vendorLabel
      : rawSource
        ? rawSource.toLowerCase() === "grokbot"
          ? vendorLabel("grokbot")
          : rawSource
        : g.vendorLabel;
  const name = slash > 0 ? g.title.slice(slash + 1) : g.title;
  const primaryCopied = copied === primary;
  const unitTitle = g.modality === "image" ? "美元 / 张" : g.modality === "video" ? "美元 / 秒" : "美元 / 百万 Tokens";

  return (
    <article className="mdl-card">
      <header className="mdl-card-head">
        <span className="mdl-logo" aria-hidden>
          <VendorLogo vendor={g.vendor} size={16} />
        </span>
        <div className="mdl-names">
          <span className="mdl-name mono truncate" title={primary}>
            {name}
          </span>
          <span className="mdl-src truncate">
            {source}
            {chat ? null : <span className="mdl-kind">{MODALITY_LABEL[g.modality]}</span>}
            {/* 轻参数：目录里写了才有（出图的固定尺寸），没写的不猜。 */}
            {g.fixedSize === "auto" ? (
              <span className="mdl-kind">尺寸自动</span>
            ) : g.fixedSize ? (
              <span className="mdl-kind mono">{g.fixedSize.replace(/x/i, "×")}</span>
            ) : null}
          </span>
        </div>
        <button
          type="button"
          className={`mdl-copy tip-end${primaryCopied ? " is-on" : ""}`}
          onClick={() => void copy(primary)}
          aria-label={`复制 ${primary}`}
          data-tip={primaryCopied ? "已复制" : `复制 ${primary}`}
        >
          <Icon name={primaryCopied ? "check" : "copy"} size={13} />
        </button>
      </header>

      <dl className={`mdl-price${chat ? "" : " is-unit"}${estimated ? " is-estimated" : ""}`} title={estimated ? ESTIMATED : unitTitle}>
        {g.modality === "image" ? (
          <Price label="单价" usd={price.usdPerImage?.default} unit="/张" estimated={estimated} />
        ) : g.modality === "video" ? (
          <Price label="单价" usd={price.usdPerSecond?.default} unit="/秒" estimated={estimated} />
        ) : (
          <>
            <Price label="输入" usd={price.inputUsdPerMtok} estimated={estimated} />
            <Price label="输出" usd={price.outputUsdPerMtok} estimated={estimated} />
            <Price label="缓存读" usd={price.cacheReadUsdPerMtok} estimated={estimated} />
            <Price label="缓存写" usd={price.cacheWriteUsdPerMtok} estimated={estimated} />
          </>
        )}
      </dl>

      {/* 目录备注：底部一行淡琥珀色的提示，一行放不下截断，悬停看全文。 */}
      {g.note ? (
        <p className="mdl-note truncate" title={g.note}>
          {g.note}
        </p>
      ) : null}

      <footer className="mdl-card-foot">
        {chat && g.variants.length > 1 ? (
          <div className="mdl-variants" role="group" aria-label="思考档位">
            {g.variants.map((v) => {
              const on = copied === v.id;
              const active = primary === v.id;
              return (
                <button
                  key={v.id}
                  type="button"
                  className={`mdl-variant${active ? " is-active" : ""}${on ? " is-copied" : ""}`}
                  onClick={() => {
                    setSelectedId(v.id);
                    void copy(v.id);
                  }}
                  title={`切换并复制 ${v.id}`}
                  aria-label={`切换并复制 ${v.id}`}
                  aria-pressed={active}
                >
                  <span className="mono truncate">{v.variant}</span>
                  <Icon name={on ? "check" : "copy"} size={11} className="mdl-variant-ic" />
                </button>
              );
            })}
          </div>
        ) : null}
        <button type="button" className="ti-key is-sm is-quiet mdl-card-try" onClick={() => onTry(primary)}>
          <ShellIcon name="flask" size={12} />
          试一下
        </button>
      </footer>
    </article>
  );
}

function Price({ label, usd, unit = "/M", estimated }: { label: string; usd: number | undefined; unit?: string; estimated?: boolean }) {
  return (
    <div className="mdl-price-cell">
      <dt>{label}</dt>
      <dd>
        {usd !== undefined ? (
          <>
            {estimated ? <span className="mdl-approx">≈</span> : null}${formatPrice(usd)}
            <small>{unit}</small>
          </>
        ) : (
          "—"
        )}
      </dd>
    </div>
  );
}
