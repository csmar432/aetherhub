/**
 * AetherHub（灵枢网关）极简几何品牌标：
 * 与桌面端图标完全同源——两道锐利折面构成的建筑感「A」字切面，
 * 中央斜切负空间通道 + 底部一枚极克制的青色菱形枢纽（#2DD4BF）。
 */
import { useId } from "react";

export const MARK_PATH =
  "M12 3.2L14.5 8.0L8.5 19.8H4.6L12 3.2ZM15.5 9.9L19.4 19.8H15.5L13.4 14.2L15.5 9.9Z";

export const MARK_GRADIENT = [
  { offset: "0%", color: "#ffffff" },
  { offset: "100%", color: "#cbd5e1" },
];

export function Mark({
  size = 24,
  tight = false,
  className,
}: {
  size?: number;
  tight?: boolean;
  className?: string;
}) {
  const uid = useId();
  const mainId = `${uid}-m`;
  const sideId = `${uid}-s`;

  return (
    <svg
      viewBox={tight ? "3.5 2.4 17 18.2" : "0 0 24 24"}
      width={size}
      height={size}
      className={className}
      role="img"
      aria-label="AetherHub"
    >
      <defs>
        <linearGradient id={mainId} x1="5" y1="3" x2="14" y2="20" gradientUnits="userSpaceOnUse">
          <stop offset="0%" stopColor="currentColor" stopOpacity="1" />
          <stop offset="100%" stopColor="currentColor" stopOpacity="0.78" />
        </linearGradient>
        <linearGradient id={sideId} x1="13" y1="9" x2="19" y2="20" gradientUnits="userSpaceOnUse">
          <stop offset="0%" stopColor="currentColor" stopOpacity="0.92" />
          <stop offset="100%" stopColor="currentColor" stopOpacity="0.68" />
        </linearGradient>
      </defs>

      {/* 左主翼折面（直达顶点） */}
      <path d="M12 3.2L14.5 8.0L8.5 19.8H4.6L12 3.2Z" fill={`url(#${mainId})`} />
      {/* 右折翼（与主翼留出锐利斜切负空间） */}
      <path d="M15.5 9.9L19.4 19.8H15.5L13.4 14.2L15.5 9.9Z" fill={`url(#${sideId})`} />
      {/* 灵枢菱形核点（随亮/暗主题 --accent 自适应高对比度） */}
      <path d="M12 14.3L13.75 16.05L12 17.8L10.25 16.05Z" fill="var(--accent, #2dd4bf)" />
    </svg>
  );
}

/** 标 + 字标 + 极简副标。侧栏顶部与关于页使用。 */
export function Wordmark({ compact = false }: { compact?: boolean }) {
  return (
    <span className={`wordmark${compact ? " is-compact" : ""}`}>
      <Mark size={compact ? 19 : 21} />
      <span className="wordmark-stack">
        <span className="wordmark-text">AetherHub</span>
        {!compact ? <span className="wordmark-sub">灵枢</span> : null}
      </span>
    </span>
  );
}
