import { defineConfig } from "vite-plus";

const ignored = [
  "**/node_modules/**",
  "apps/*/dist/**",
  "examples/*/dist/**",
  "**/.tanstack/**",
  "apps/*/src/routeTree.gen.ts",
  "**/test-results/**",
  "**/playwright-report/**",
  // The Rust side: cargo fmt, Toasty and hand-written docs own these.
  "target/**",
  "toasty/**",
  "*.toml",
  "*.md",
  "docs/**",
];

export default defineConfig({
  lint: {
    ignorePatterns: ignored,
    options: { typeAware: true, typeCheck: true },
  },
  fmt: {
    ignorePatterns: ignored,
    singleQuote: false,
    semi: true,
    sortPackageJson: true,
  },
});
