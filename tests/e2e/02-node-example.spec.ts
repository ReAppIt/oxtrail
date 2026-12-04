import { execFile, execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { expect } from "@playwright/test";

import { createProject, signIn, waitForEvent, test } from "./admin.ts";
import { expectFlagsReachApp } from "./flags.ts";

const example = fileURLToPath(new URL("../../examples/node/", import.meta.url));

test("posthog-node's events and person show in the dashboard", async ({ page, baseURL }) => {
  await signIn(page);
  const token = await createProject(page, "Node example");

  // examples/node sends with the official SDK, as an app would.
  const run = Date.now().toString(36);
  execFileSync(process.execPath, ["send.ts"], {
    cwd: example,
    env: { ...process.env, OXTRAIL_HOST: baseURL, OXTRAIL_TOKEN: token, RUN_ID: run },
    stdio: "pipe",
  });
  const user = `node-${run}`;
  const email = `${user}@example.com`;

  await page.getByRole("link", { name: "Events" }).click();
  await waitForEvent(page, "order_placed");
  await expect(page.getByRole("row", { name: /order_placed/ })).toContainText(email);

  await page.getByRole("button", { name: "order_placed" }).click();
  await expect(page.getByText("run_id")).toBeVisible();
  await expect(page.getByText(run, { exact: true })).toBeVisible();

  await page.getByRole("link", { name: email }).first().click();
  await expect(page.getByRole("heading", { name: email })).toBeVisible();
  await expect(page.getByText(user, { exact: true })).toBeVisible();
});

test("posthog-node: flags made in the portal come from /flags, and one turned off there goes off", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(180_000); // the writer stores events in batches
  await signIn(page);
  await expectFlagsReachApp(page, baseURL ?? "", {
    name: "Node",
    property: "plan",
    value: "pro",
    run: async (env) => {
      await promisify(execFile)(process.execPath, ["flags.ts"], {
        cwd: example,
        env: { ...process.env, ...env },
      });
    },
  });
});
