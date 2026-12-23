import { defineConfig } from "vitest/config";

export default defineConfig({
  build: {
    outDir: "../crates/jhdesk-host/assets",
    emptyOutDir: true,
    target: "es2022",
  },
  test: {
    environment: "node",
    include: ["src/__tests__/**/*.test.ts"],
  },
});
