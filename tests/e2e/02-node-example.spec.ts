import { execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { expect, test } from "@playwright/test";

import { signIn } from "./admin.ts";

test("posthog-node's events and person show in the dashboard", async ({ page, baseURL }) => {
  await signIn(page);
  await expect(page).toHaveURL(/\/projects\/new$/);
  await page.getByLabel("Name").fill("Node example");
  await page.getByRole("button", { name: "Create project" }).click();
  await expect(page).toHaveURL(/\/settings$/);
  const token = (await page.locator("code").first().textContent())?.trim() ?? "";
  expect(token).toMatch(/^phc_/);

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
  const order = page.getByRole("button", { name: "order_placed" });
  // Events are written in batches, so the page may need a reload to show them.
  await expect(async () => {
    await page.reload();
    await expect(order).toBeVisible({ timeout: 1_000 });
  }).toPass({ timeout: 15_000 });
  await expect(page.getByRole("row", { name: /order_placed/ })).toContainText(email);

  await order.click();
  await expect(page.getByText("run_id")).toBeVisible();
  await expect(page.getByText(run, { exact: true })).toBeVisible();

  await page.getByRole("link", { name: email }).first().click();
  await expect(page.getByRole("heading", { name: email })).toBeVisible();
  await expect(page.getByText(user, { exact: true })).toBeVisible();
});
