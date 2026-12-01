import { execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { expect, test } from "@playwright/test";

import { createProject, signIn, waitForEvent } from "./admin.ts";

test("trends: a series, its measure and a breakdown", async ({ page, baseURL }) => {
  await signIn(page);
  const token = await createProject(page, "Trends");

  // Two orders from two people, sent by posthog-node.
  const runs = [`a${Date.now().toString(36)}`, `b${Date.now().toString(36)}`];
  for (const run of runs) {
    execFileSync(process.execPath, ["send.ts"], {
      cwd: fileURLToPath(new URL("../../examples/node/", import.meta.url)),
      env: { ...process.env, OXTRAIL_HOST: baseURL, OXTRAIL_TOKEN: token, RUN_ID: run },
      stdio: "pipe",
    });
  }
  await page.getByRole("link", { name: "Events" }).click();
  await waitForEvent(page, "order_placed");

  await page.getByRole("link", { name: "Insights" }).click();
  await page.getByRole("link", { name: "Trends" }).click();
  await page.getByLabel("Event 1").selectOption("order_placed");
  const table = page.getByRole("region", { name: "Trends as a table" });
  const row = table.getByRole("row", { name: /^order_placed/ });
  await expect(row.getByRole("cell").first()).toHaveText("2");
  await expect(page.locator(".recharts-line")).toHaveCount(1);

  await page.getByLabel("Measure 1").selectOption("Unique users");
  await expect(row.getByRole("cell").first()).toHaveText("2");

  await page.getByLabel("Break down by").selectOption("run_id");
  for (const run of runs) {
    await expect(
      table
        .getByRole("row", { name: new RegExp(`^${run}`) })
        .getByRole("cell")
        .first(),
    ).toHaveText("1");
  }
  await expect(page.locator(".recharts-line")).toHaveCount(2);

  // The choices live in the address, so the chart survives a reload.
  await page.reload();
  await expect(page.getByLabel("Break down by")).toHaveValue("run_id");
  await expect(table.getByRole("row")).toHaveCount(3);
});
