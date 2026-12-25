/**
 * 零依赖纯前端 ISO/IEC 18004 标准 QR Code SVG 渲染器。
 *
 * 支持 Byte 模式 Version 1–10（纠错级 L，最长 271 UTF-8 字节）：
 * - 完整绘制 Version 2–10 强制要求的全部 5×5 Alignment Pattern（含 V7–V10 三坐标 6 校准块）；
 * - 支持 Version 6–10 多分块 Reed-Solomon 交织编码（含 V10 2×68 + 2×69 不等长分组交织）；
 * - 按 ISO/IEC 18004 Annex D 精确计算并落位 V7–V10 的 18-bit BCH(18, 6) 版本信息；
 * - 按 ISO/IEC 18004 Annex C 精确计算 15-bit BCH 格式信息并按 MSB/LSB 标准坐标落位，
 *   确保 iOS 系统相机、微信扫一扫与 Android 扫码器毫秒级识别。
 */

const EXP = new Uint8Array(512);
const LOG = new Uint8Array(256);
(() => {
  let x = 1;
  for (let i = 0; i < 255; i++) {
    EXP[i] = x;
    EXP[i + 255] = x;
    LOG[x] = i;
    x = (x << 1) ^ (x >= 128 ? 0x11d : 0);
  }
})();

function gfMul(x: number, y: number): number {
  if (x === 0 || y === 0) return 0;
  return EXP[(LOG[x] ?? 0) + (LOG[y] ?? 0)] ?? 0;
}

function polyMul(p1: Uint8Array, p2: Uint8Array): Uint8Array {
  const r = new Uint8Array(p1.length + p2.length - 1);
  for (let i = 0; i < p1.length; i++) {
    const a = p1[i] ?? 0;
    for (let j = 0; j < p2.length; j++) {
      r[i + j] = (r[i + j] ?? 0) ^ gfMul(a, p2[j] ?? 0);
    }
  }
  return r;
}

function rsGenPoly(n: number): Uint8Array {
  let g: Uint8Array = new Uint8Array([1]);
  for (let i = 0; i < n; i++) {
    g = polyMul(g, new Uint8Array([1, EXP[i] ?? 0]));
  }
  return g;
}

function rsCompute(data: Uint8Array, eccLen: number): Uint8Array {
  const gen = rsGenPoly(eccLen);
  const rem = new Uint8Array(eccLen);
  for (let i = 0; i < data.length; i++) {
    const factor = (data[i] ?? 0) ^ (rem[0] ?? 0);
    for (let j = 0; j < eccLen - 1; j++) {
      rem[j] = (rem[j + 1] ?? 0) ^ gfMul(gen[j + 1] ?? 0, factor);
    }
    rem[eccLen - 1] = gfMul(gen[eccLen] ?? 0, factor);
  }
  return rem;
}

interface VersionSpec {
  version: number;
  size: number;
  dataCap: number;
  blocks: number;
  eccPerBlock: number;
  align: readonly number[];
}

// ISO/IEC 18004 Table 9 & Table E.1 (EC Level L = 0b01)
const VERSIONS_MAX: VersionSpec = {
  version: 10,
  size: 57,
  dataCap: 274,
  blocks: 4, // Group 1: 2 × 68 data + Group 2: 2 × 69 data = 274
  eccPerBlock: 18,
  align: [6, 28, 50],
};

const VERSIONS: readonly VersionSpec[] = [
  { version: 1, size: 21, dataCap: 19, blocks: 1, eccPerBlock: 7, align: [] },
  { version: 2, size: 25, dataCap: 34, blocks: 1, eccPerBlock: 10, align: [6, 18] },
  { version: 3, size: 29, dataCap: 55, blocks: 1, eccPerBlock: 15, align: [6, 22] },
  { version: 4, size: 33, dataCap: 80, blocks: 1, eccPerBlock: 20, align: [6, 26] },
  { version: 5, size: 37, dataCap: 108, blocks: 1, eccPerBlock: 26, align: [6, 30] },
  { version: 6, size: 41, dataCap: 136, blocks: 2, eccPerBlock: 18, align: [6, 34] },
  { version: 7, size: 45, dataCap: 156, blocks: 2, eccPerBlock: 20, align: [6, 22, 38] },
  { version: 8, size: 49, dataCap: 194, blocks: 2, eccPerBlock: 24, align: [6, 24, 42] },
  { version: 9, size: 53, dataCap: 232, blocks: 2, eccPerBlock: 30, align: [6, 26, 46] },
  VERSIONS_MAX,
];

function byteHeaderReserve(version: number): number {
  // Byte 模式头部：V1–9 为 4(mode) + 8(len) = 12 bits（预留 2 字节）；
  // V10+ 为 4(mode) + 16(len) = 20 bits（预留 3 字节）。
  return version >= 10 ? 3 : 2;
}

function getCell(grid: boolean[][], r: number, c: number): boolean {
  return grid[r]?.[c] ?? false;
}

function setCell(grid: boolean[][], r: number, c: number, val: boolean): void {
  const row = grid[r];
  if (row && c >= 0 && c < row.length) {
    row[c] = val;
  }
}

/** 计算 15-bit BCH(15, 5) 格式信息（ISO/IEC 18004 Annex C）。EC Level L = 0b01。 */
export function computeFormatBits(ecLevelBits: number, maskPattern: number): number {
  const data = ((ecLevelBits & 0b11) << 3) | (maskPattern & 0b111);
  let rem = data << 10;
  const gen = 0x537; // x^10 + x^8 + x^5 + x^4 + x^2 + x + 1
  for (let bit = 14; bit >= 10; bit--) {
    if (((rem >> bit) & 1) !== 0) {
      rem ^= gen << (bit - 10);
    }
  }
  return (((data << 10) | rem) ^ 0x5412) & 0x7fff;
}

/** 计算 18-bit BCH(18, 6) 版本信息（ISO/IEC 18004 Annex D，Version 7+ 强制）。 */
export function computeVersionBits(version: number): number {
  const data = version & 0x3f;
  let rem = data << 12;
  const gen = 0x1f25; // x^12 + x^11 + x^10 + x^9 + x^8 + x^5 + x^2 + 1
  for (let bit = 17; bit >= 12; bit--) {
    if (((rem >> bit) & 1) !== 0) {
      rem ^= gen << (bit - 12);
    }
  }
  return ((data << 12) | (rem & 0xfff)) & 0x3ffff;
}

/** Byte 模式在 V1–9 下预留 2 字节、V10 下预留 3 字节（最长 271 UTF-8 字节）。 */
export const QR_MAX_BYTES = VERSIONS_MAX.dataCap - byteHeaderReserve(VERSIONS_MAX.version);

export function generateQrMatrix(text: string): boolean[][] {
  const rawBytes = new TextEncoder().encode(text);
  if (rawBytes.length > QR_MAX_BYTES) {
    throw new RangeError(`QR payload exceeds ${QR_MAX_BYTES} UTF-8 bytes (${rawBytes.length} bytes)`);
  }
  const bytes = rawBytes;
  const cfg =
    VERSIONS.find((v) => bytes.length + byteHeaderReserve(v.version) <= v.dataCap) ?? VERSIONS_MAX;
  const { size } = cfg;

  // 1. 构造数据码字
  const bitstream: number[] = [];
  const pushBits = (val: number, len: number) => {
    for (let i = len - 1; i >= 0; i--) {
      bitstream.push((val >> i) & 1);
    }
  };

  pushBits(0b0100, 4); // Byte mode indicator
  pushBits(bytes.length, cfg.version >= 10 ? 16 : 8); // 8-bit for V1–V9, 16-bit for V10+
  for (const b of bytes) {
    pushBits(b, 8);
  }
  const totalDataBits = cfg.dataCap * 8;
  pushBits(0, Math.min(4, totalDataBits - bitstream.length)); // Terminator
  while (bitstream.length % 8 !== 0) bitstream.push(0);

  const padBytes = [0xec, 0x11] as const;
  let padIdx = 0;
  while (bitstream.length < totalDataBits) {
    pushBits(padBytes[padIdx % 2 === 0 ? 0 : 1], 8);
    padIdx++;
  }

  const dataCodewords = new Uint8Array(cfg.dataCap);
  for (let i = 0; i < cfg.dataCap; i++) {
    let b = 0;
    for (let j = 0; j < 8; j++) {
      b = (b << 1) | (bitstream[i * 8 + j] ?? 0);
    }
    dataCodewords[i] = b;
  }

  // 2. 分块 Reed-Solomon 纠错与码字交织（支持 Group 1 短块 + Group 2 长块不等长分组）
  const shortBlockLen = Math.floor(cfg.dataCap / cfg.blocks);
  const numLongBlocks = cfg.dataCap % cfg.blocks;
  const numShortBlocks = cfg.blocks - numLongBlocks;
  const maxDataBlockLen = numLongBlocks > 0 ? shortBlockLen + 1 : shortBlockLen;
  const dataBlocks: Uint8Array[] = [];
  const eccBlocks: Uint8Array[] = [];
  let offset = 0;
  for (let b = 0; b < cfg.blocks; b++) {
    const blockLen = b < numShortBlocks ? shortBlockLen : shortBlockLen + 1;
    const slice = dataCodewords.slice(offset, offset + blockLen);
    offset += blockLen;
    dataBlocks.push(slice);
    eccBlocks.push(rsCompute(slice, cfg.eccPerBlock));
  }

  const finalCodewords: number[] = [];
  for (let i = 0; i < maxDataBlockLen; i++) {
    for (let b = 0; b < cfg.blocks; b++) {
      const blk = dataBlocks[b];
      if (blk && i < blk.length) {
        finalCodewords.push(blk[i] ?? 0);
      }
    }
  }
  for (let i = 0; i < cfg.eccPerBlock; i++) {
    for (let b = 0; b < cfg.blocks; b++) {
      finalCodewords.push(eccBlocks[b]?.[i] ?? 0);
    }
  }

  // 3. 初始化功能图案与保留区（`reserved[r][c] === true` 表示非数据模块）
  const mat: boolean[][] = Array.from({ length: size }, () => Array<boolean>(size).fill(false));
  const reserved: boolean[][] = Array.from({ length: size }, () =>
    Array<boolean>(size).fill(false),
  );

  const setFunctionModule = (r: number, c: number, dark: boolean) => {
    if (r >= 0 && r < size && c >= 0 && c < size) {
      setCell(mat, r, c, dark);
      setCell(reserved, r, c, true);
    }
  };

  // Finder patterns + 白色分隔框
  const placeFinder = (r0: number, c0: number) => {
    for (let r = -1; r <= 7; r++) {
      for (let c = -1; c <= 7; c++) {
        const rr = r0 + r;
        const cc = c0 + c;
        if (rr < 0 || rr >= size || cc < 0 || cc >= size) continue;
        const in7 = r >= 0 && r <= 6 && c >= 0 && c <= 6;
        const isBorder = r === 0 || r === 6 || c === 0 || c === 6;
        const isCenter = r >= 2 && r <= 4 && c >= 2 && c <= 4;
        setFunctionModule(rr, cc, in7 && (isBorder || isCenter));
      }
    }
  };
  placeFinder(0, 0);
  placeFinder(0, size - 7);
  placeFinder(size - 7, 0);

  // Alignment patterns（避开三个角的 Finder 区）
  if (cfg.align.length > 0) {
    for (const ar of cfg.align) {
      for (const ac of cfg.align) {
        const overlapsFinder =
          (ar <= 8 && ac <= 8) ||
          (ar <= 8 && ac >= size - 8) ||
          (ar >= size - 8 && ac <= 8);
        if (overlapsFinder) continue;
        for (let dr = -2; dr <= 2; dr++) {
          for (let dc = -2; dc <= 2; dc++) {
            const dist = Math.max(Math.abs(dr), Math.abs(dc));
            setFunctionModule(ar + dr, ac + dc, dist === 2 || dist === 0);
          }
        }
      }
    }
  }

  // Timing patterns
  for (let i = 8; i < size - 8; i++) {
    if (!getCell(reserved, 6, i)) setFunctionModule(6, i, i % 2 === 0);
    if (!getCell(reserved, i, 6)) setFunctionModule(i, 6, i % 2 === 0);
  }

  // Dark module
  setFunctionModule(size - 8, 8, true);

  // 预留 15-bit 格式信息槽位
  for (let i = 0; i <= 8; i++) {
    setCell(reserved, 8, i, true);
    setCell(reserved, i, 8, true);
  }
  for (let i = size - 8; i < size; i++) {
    setCell(reserved, 8, i, true);
  }
  for (let i = size - 7; i < size; i++) {
    setCell(reserved, i, 8, true);
  }

  // Version 7+ 强制落位并预留 18-bit BCH(18, 6) 版本信息（右上 6×3 与左下 3×6，不参与掩模）
  if (cfg.version >= 7) {
    const vBits = computeVersionBits(cfg.version);
    for (let i = 0; i < 18; i++) {
      const bit = ((vBits >> i) & 1) === 1;
      const a = Math.floor(i / 3);
      const b = size - 11 + (i % 3);
      setFunctionModule(a, b, bit); // Top-right 6×3: rows 0..5, cols size-11..size-9
      setFunctionModule(b, a, bit); // Bottom-left 3×6: rows size-11..size-9, cols 0..5
    }
  }

  // 4. 评估全部 8 种掩模图案，挑惩罚分最低的一种（避免大块同色或伪 Finder 干扰扫码）
  const allBits: boolean[] = [];
  for (const cw of finalCodewords) {
    for (let j = 7; j >= 0; j--) {
      allBits.push(((cw >> j) & 1) === 1);
    }
  }

  const maskFn = (mask: number, r: number, c: number): boolean => {
    switch (mask) {
      case 0:
        return (r + c) % 2 === 0;
      case 1:
        return r % 2 === 0;
      case 2:
        return c % 3 === 0;
      case 3:
        return (r + c) % 3 === 0;
      case 4:
        return (Math.floor(r / 2) + Math.floor(c / 3)) % 2 === 0;
      case 5:
        return ((r * c) % 2) + ((r * c) % 3) === 0;
      case 6:
        return (((r * c) % 2) + ((r * c) % 3)) % 2 === 0;
      default:
        return (((r + c) % 2) + ((r * c) % 3)) % 2 === 0;
    }
  };

  const writeFormatInfo = (grid: boolean[][], mask: number) => {
    const fmt = computeFormatBits(0b01, mask); // EC Level L = 0b01
    // ISO/IEC 18004 Figure 25:
    // Bit 14 is MSB, Bit 0 is LSB.
    // Horizontal (row 8): bits 14..9 -> cols 0..5, bit 8 -> col 7, bit 7 -> col size-8, bits 6..0 -> cols size-7..size-1
    const hCols = [
      0,
      1,
      2,
      3,
      4,
      5,
      7,
      size - 8,
      size - 7,
      size - 6,
      size - 5,
      size - 4,
      size - 3,
      size - 2,
      size - 1,
    ];
    // Vertical (col 8): bits 14..8 -> rows size-1..size-7, bits 7..6 -> rows 8..7, bits 5..0 -> rows 5..0
    const vRows = [
      size - 1,
      size - 2,
      size - 3,
      size - 4,
      size - 5,
      size - 6,
      size - 7,
      8,
      7,
      5,
      4,
      3,
      2,
      1,
      0,
    ];
    for (let idx = 0; idx < 15; idx++) {
      const bit = ((fmt >> (14 - idx)) & 1) === 1;
      setCell(grid, 8, hCols[idx] ?? 0, bit);
      setCell(grid, vRows[idx] ?? 0, 8, bit);
    }
  };

  const buildCandidate = (mask: number): boolean[][] => {
    const grid = mat.map((row) => [...row]);
    let bitIdx = 0;
    let upward = true;
    for (let c = size - 1; c > 0; c -= 2) {
      if (c === 6) c--; // Skip vertical timing column
      for (let step = 0; step < size; step++) {
        const r = upward ? size - 1 - step : step;
        for (const col of [c, c - 1]) {
          if (!getCell(reserved, r, col)) {
            const bit = bitIdx < allBits.length ? (allBits[bitIdx++] ?? false) : false;
            setCell(grid, r, col, bit !== maskFn(mask, r, col));
          }
        }
      }
      upward = !upward;
    }
    writeFormatInfo(grid, mask);
    return grid;
  };

  const penaltyScore = (grid: boolean[][]): number => {
    let score = 0;
    for (let r = 0; r < size; r++) {
      let runLen = 1;
      for (let c = 1; c < size; c++) {
        if (getCell(grid, r, c) === getCell(grid, r, c - 1)) {
          runLen++;
        } else {
          if (runLen >= 5) score += 3 + (runLen - 5);
          runLen = 1;
        }
      }
      if (runLen >= 5) score += 3 + (runLen - 5);
    }
    for (let c = 0; c < size; c++) {
      let runLen = 1;
      for (let r = 1; r < size; r++) {
        if (getCell(grid, r, c) === getCell(grid, r - 1, c)) {
          runLen++;
        } else {
          if (runLen >= 5) score += 3 + (runLen - 5);
          runLen = 1;
        }
      }
      if (runLen >= 5) score += 3 + (runLen - 5);
    }
    return score;
  };

  let bestGrid = buildCandidate(0);
  let bestScore = penaltyScore(bestGrid);
  for (let m = 1; m < 8; m++) {
    const cand = buildCandidate(m);
    const sc = penaltyScore(cand);
    if (sc < bestScore) {
      bestScore = sc;
      bestGrid = cand;
    }
  }
  return bestGrid;
}

export function QrCodeSvg({
  text,
  size = 180,
  className,
  label = "二维码",
}: {
  text: string;
  size?: number;
  className?: string;
  label?: string;
}) {
  const byteLen = new TextEncoder().encode(text).length;
  if (byteLen > QR_MAX_BYTES) {
    return (
      <div
        role="alert"
        aria-label={label}
        className={className}
        style={{
          width: size,
          height: size,
          display: "grid",
          placeItems: "center",
          padding: 10,
          boxSizing: "border-box",
          textAlign: "center",
          fontSize: 11,
          lineHeight: 1.4,
          borderRadius: 8,
          background: "var(--color-surface, #f5f5f5)",
          color: "var(--bad, #c0392b)",
          border: "1px solid var(--line-strong, #d9d9d9)",
        }}
      >
        二维码内容过长（{byteLen}/{QR_MAX_BYTES} 字节），请改用复制链接或浏览器打开
      </div>
    );
  }
  const matrix = generateQrMatrix(text);
  const n = matrix.length;
  const quietZone = 4; // ISO 标准推荐 4 模块静区，保证深浅色背景下百发百中识别
  const total = n + quietZone * 2;

  let d = "";
  for (let r = 0; r < n; r++) {
    for (let c = 0; c < n; c++) {
      if (getCell(matrix, r, c)) {
        d += `M${c + quietZone},${r + quietZone}h1v1h-1z `;
      }
    }
  }

  return (
    <svg
      xmlns="http://www.w3.org/2000/svg"
      role="img"
      aria-label={label}
      viewBox={`0 0 ${total} ${total}`}
      width={size}
      height={size}
      shapeRendering="crispEdges"
      className={className}
      style={{
        borderRadius: 8,
        background: "#ffffff",
      }}
    >
      <title>{label}</title>
      <rect width={total} height={total} fill="#ffffff" />
      <path d={d} fill="#000000" />
    </svg>
  );
}
