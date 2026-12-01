import { defineConfig } from "vite-plus";

// Set OXTRAIL_BIN or OXTRAIL_URL, POSTHOG_MCP_SERVER and REDIS_URL: see harness.ts.
export default defineConfig({
  lint: { options: { typeAware: true, typeCheck: true } },
  test: { include: ["mcp.test.ts"], testTimeout: 30_000, hookTimeout: 180_000 },
});
