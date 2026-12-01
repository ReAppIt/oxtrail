import { execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { expect, test } from "@playwright/test";

import { createProject, signIn, waitForEvent } from "./admin.ts";

test("posthog-node's events and person show in the dashboard", async ({ page, baseURL }) => {
  await signIn(page);
  const token = await createProject(page, "Node example");

  // examples/node sends with the official SDK, as an app would.
  const run = Date.now().toString(36);
  execFileSync(process.execPath, ["send.ts"], {
    cwd: fileURLToPath(new URL("../../examples/node/", import.meta.url)),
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
