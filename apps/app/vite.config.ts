import tailwindcss from "@tailwindcss/vite";
import { tanstackRouter } from "@tanstack/router-plugin/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite-plus";

// The build in dist/ is embedded in the Oxtrail binary, which serves it at /.
export default defineConfig({
  server: {
    port: 3001,
    // `vp run dev` serves the UI alone; the API comes from `cargo run` on its default port.
    proxy: { "/api": "http://127.0.0.1:8000" },
  },
  build: {
    // The bundled packages' notices, served at /licenses.md.
    license: { fileName: "licenses.md" },
  },
  resolve: {
    tsconfigPaths: true,
  },
  plugins: [tailwindcss(), tanstackRouter({ target: "react", autoCodeSplitting: true }), react()],
});
