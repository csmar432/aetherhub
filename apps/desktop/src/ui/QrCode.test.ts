import { describe, expect, it } from "vitest";
import { computeFormatBits, computeVersionBits, generateQrMatrix } from "./QrCode";

const cell = (mat: boolean[][], r: number, c: number): boolean => mat[r]?.[c] ?? false;

describe("QrCode ISO/IEC 18004 compliance", () => {
  it("computes exact Annex C BCH format strings", () => {
    // EC Level M (00), Mask 0 (000) -> 0x5412
    expect(computeFormatBits(0b00, 0)).toBe(0x5412);
    // EC Level L (01), Mask 0 (000) -> 0x77c4
    expect(computeFormatBits(0b01, 0)).toBe(0x77c4);
  });

  it("places mandatory 5x5 alignment pattern on Version 2+ URLs", () => {
    const mat = generateQrMatrix("http://192.168.1.20:8695/v1");
    // 27 bytes -> Version 2-L (25x25), alignment center at (18, 18)
    expect(mat.length).toBe(25);
    const center = 18;
    expect(cell(mat, center, center)).toBe(true);
    // Inner 3x3 ring around center must be light (false)
    const ringOffsets: ReadonlyArray<readonly [number, number]> = [
      [-1, -1],
      [-1, 0],
      [-1, 1],
      [0, -1],
      [0, 1],
      [1, -1],
      [1, 0],
      [1, 1],
    ];
    for (const [dr, dc] of ringOffsets) {
      expect(cell(mat, center + dr, center + dc)).toBe(false);
    }
    // Outer 5x5 border must be dark (true)
    for (let d = -2; d <= 2; d++) {
      expect(cell(mat, center - 2, center + d)).toBe(true);
      expect(cell(mat, center + 2, center + d)).toBe(true);
      expect(cell(mat, center + d, center - 2)).toBe(true);
      expect(cell(mat, center + d, center + 2)).toBe(true);
    }
  });

  it("places horizontal and vertical format strips in identical MSB->LSB order across V1–V6", () => {
    for (const url of [
      "https://nexus.roviix.com/admin?tab=connect",
      "https://gateway.example.internal:8787/v1/connect?token=nx_live_demo_0123456789abcdef0123456789abcdef0123456789abcdef&m=1",
    ]) {
      const mat = generateQrMatrix(url);
      const size = mat.length;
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
      for (let i = 0; i < 15; i++) {
        expect(cell(mat, 8, hCols[i] ?? 0)).toBe(cell(mat, vRows[i] ?? 0, 8));
      }
      // Dark module at (size - 8, 8)
      expect(cell(mat, size - 8, 8)).toBe(true);
    }
  });

  it("computes exact ISO/IEC 18004 Annex D BCH(18, 6) version info bits for V7–V10", () => {
    expect(computeVersionBits(7)).toBe(0x07c94);
    expect(computeVersionBits(8)).toBe(0x085bc);
    expect(computeVersionBits(9)).toBe(0x09a99);
    expect(computeVersionBits(10)).toBe(0x0a4d3);
  });

  it("encodes a 145-byte URL as Version 7 (45x45) with full alignment & version info blocks", () => {
    const base = "https://open.weixin.qq.com/connect/qrconnect?appid=wx1234567890abcdef&redirect_uri=https%3A%2F%2Fxiaohuanxiong.com%2Fcallback&state=";
    const url145 = base + "a".repeat(145 - base.length);
    expect(new TextEncoder().encode(url145).length).toBe(145);

    const mat = generateQrMatrix(url145);
    expect(mat.length).toBe(45);

    // All 6 non-finder alignment centers for V7 align=[6, 22, 38]
    const v7AlignCenters: ReadonlyArray<readonly [number, number]> = [
      [6, 22],
      [22, 6],
      [22, 22],
      [22, 38],
      [38, 22],
      [38, 38],
    ];
    for (const [ar, ac] of v7AlignCenters) {
      expect(cell(mat, ar, ac)).toBe(true);
      expect(cell(mat, ar - 1, ac)).toBe(false);
      expect(cell(mat, ar - 2, ac)).toBe(true);
    }

    // Both 6x3 top-right and 3x6 bottom-left version info blocks match 0x07c94
    const expectedV7 = 0x07c94;
    for (let i = 0; i < 18; i++) {
      const expectedBit = ((expectedV7 >> i) & 1) === 1;
      const a = Math.floor(i / 3);
      const b = 45 - 11 + (i % 3);
      expect(cell(mat, a, b)).toBe(expectedBit);
      expect(cell(mat, b, a)).toBe(expectedBit);
    }
  });

  it("encodes a 260-byte URL as Version 10 (57x57) with 16-bit byte count, 4-block RS & version info", () => {
    const prefix = "https://open.weixin.qq.com/connect/qrconnect?appid=wx1234567890abcdef&scope=snsapi_login&payload=";
    const url260 = prefix + "x".repeat(260 - prefix.length);
    expect(new TextEncoder().encode(url260).length).toBe(260);

    const mat = generateQrMatrix(url260);
    expect(mat.length).toBe(57);

    // All 6 non-finder alignment centers for V10 align=[6, 28, 50]
    const v10AlignCenters: ReadonlyArray<readonly [number, number]> = [
      [6, 28],
      [28, 6],
      [28, 28],
      [28, 50],
      [50, 28],
      [50, 50],
    ];
    for (const [ar, ac] of v10AlignCenters) {
      expect(cell(mat, ar, ac)).toBe(true);
      expect(cell(mat, ar + 1, ac + 1)).toBe(false);
      expect(cell(mat, ar + 2, ac + 2)).toBe(true);
    }

    // Both version info blocks match 0x0a4d3
    const expectedV10 = 0x0a4d3;
    for (let i = 0; i < 18; i++) {
      const expectedBit = ((expectedV10 >> i) & 1) === 1;
      const a = Math.floor(i / 3);
      const b = 57 - 11 + (i % 3);
      expect(cell(mat, a, b)).toBe(expectedBit);
      expect(cell(mat, b, a)).toBe(expectedBit);
    }

    // Format strips remain identical across H & V
    const size = mat.length;
    const hCols = [0, 1, 2, 3, 4, 5, 7, size - 8, size - 7, size - 6, size - 5, size - 4, size - 3, size - 2, size - 1];
    const vRows = [size - 1, size - 2, size - 3, size - 4, size - 5, size - 6, size - 7, 8, 7, 5, 4, 3, 2, 1, 0];
    for (let i = 0; i < 15; i++) {
      expect(cell(mat, 8, hCols[i] ?? 0)).toBe(cell(mat, vRows[i] ?? 0, 8));
    }
    expect(cell(mat, size - 8, 8)).toBe(true);
  });

  it("rejects payloads exceeding 271 UTF-8 bytes instead of silently truncating", () => {
    const ok271 = "a".repeat(271);
    expect(generateQrMatrix(ok271).length).toBe(57);
    const over272 = "a".repeat(272);
    expect(() => generateQrMatrix(over272)).toThrow(/271/);
  });
});
