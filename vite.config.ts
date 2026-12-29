import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";

// 端口避开拾光相册的 1420，两个项目可以同时开发
export default defineConfig({
  plugins: [react()],
  clearScreen: false,
  server: {
    port: 1520,
    strictPort: true,
    watch: { ignored: ["**/src-tauri/**"] },
  },
});
