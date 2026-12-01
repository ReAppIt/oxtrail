import { mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { defineConfig, devices } from "@playwright/test";

// A fresh Oxtrail: the one at OXTRAIL_E2E_URL (CI starts compose.yaml there), else the local binary.
const port = Number(process.env.OXTRAIL_E2E_PORT ?? 8199);
const url = process.env.OXTRAIL_E2E_URL;
process.env.OXTRAIL_E2E_DATA ??= mkdtempSync(join(tmpdir(), "oxtrail-e2e-"));

export default defineConfig({
  testDir: ".",
  // One Oxtrail with one database: the specs build on each other, starting with the first user.
  workers: 1,
  forbidOnly: !!process.env.CI,
  reporter: process.env.CI ? "github" : "list",
  use: { baseURL: url ?? `http://127.0.0.1:${port}`, trace: "retain-on-failure" },
  projects: [{ name: "chromium", use: { ...devices["Desktop Chrome"] } }],
  webServer: [
    ...(url
      ? []
      : [
          {
            command: "../../target/debug/oxtrail",
            url: `http://127.0.0.1:${port}/_health`,
            env: {
              OXTRAIL_LISTEN: `127.0.0.1:${port}`,
              OXTRAIL_DATA_DIR: process.env.OXTRAIL_E2E_DATA,
              RUST_LOG: "warn",
            },
          },
        ]),
    // examples/react, which the tests point at Oxtrail through ?host= and ?token=.
    { command: "vp -C ../../examples/react dev", url: "http://127.0.0.1:5174" },
  ],
});
