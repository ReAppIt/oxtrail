import react from "@vitejs/plugin-react";
import { defineConfig } from "vite-plus";

export default defineConfig({
  server: { host: "127.0.0.1", port: 5174, strictPort: true },
  // Maps for PostHog's CLI to upload, without the comment that would point browsers at them.
  build: { sourcemap: "hidden" },
  plugins: [react()],
});
