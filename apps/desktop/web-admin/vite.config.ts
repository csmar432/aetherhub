/**
 * 服务端 Web 管理控制台构建配置：
 * 把 `@tauri-apps/*` 别名替换为 HTTP RPC + SSE 适配层，复用完整的 `src/` 界面，
 * 产物输出到 `dist-web/` 供 `aetherhubd` 编译期内嵌为单二进制静态资源。
 */
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

const here = (p: string) =>
  decodeURIComponent(new URL(p, import.meta.url).pathname).replace(
    /^\/([A-Za-z]:\/)/,
    "$1",
  );

export default defineConfig({
  root: here("."),
  base: "./",
  publicDir: here("../public"),
  plugins: [react()],
  resolve: {
    alias: {
      "@tauri-apps/api/core": here("./web-core.ts"),
      "@tauri-apps/api/event": here("./web-event.ts"),
      "@tauri-apps/api/window": here("./web-window.ts"),
      "@tauri-apps/plugin-opener": here("./web-opener.ts"),
      "@tauri-apps/plugin-process": here("./web-process.ts"),
      "@tauri-apps/plugin-updater": here("./web-updater.ts"),
    },
  },
  build: {
    outDir: here("../dist-web"),
    emptyOutDir: true,
    target: "es2022",
    sourcemap: false,
  },
});
