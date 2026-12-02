import { execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { type Page, expect } from "@playwright/test";

import { createProject, signIn, test, waitForEvent } from "./admin.ts";

function tab(page: Page, name: string) {
  return page.getByRole("navigation", { name: "Project", exact: true }).getByRole("link", { name });
}

test("groups: posthog-node's company, its page, and unique companies in trends", async ({
  page,
  baseURL,
}) => {
  await signIn(page);
  const token = await createProject(page, "Groups");

  // examples/node identifies the company "acme" and places the order for it.
  const run = Date.now().toString(36);
  execFileSync(process.execPath, ["send.ts"], {
    cwd: fileURLToPath(new URL("../../examples/node/", import.meta.url)),
    env: { ...process.env, OXTRAIL_HOST: baseURL, OXTRAIL_TOKEN: token, RUN_ID: run },
    stdio: "pipe",
  });
  await tab(page, "Events").click();
  await waitForEvent(page, "order_placed");

  await tab(page, "Groups").click();
  await expect(
    page
      .getByRole("navigation", { name: "Group types" })
      .getByRole("link", { name: /company\(s\)/i }),
  ).toHaveAttribute("aria-current", "page");
  const row = page.getByRole("row", { name: /acme/ });
  await expect(row).toContainText("Acme");
  await row.getByRole("link", { name: "acme" }).click();
  await expect(page.getByRole("heading", { name: "acme" })).toBeVisible();
  await expect(page.locator('dt:text-is("name") + dd')).toHaveText("Acme");
  await expect(page.getByRole("row", { name: /order_placed/ })).toBeVisible();

  await tab(page, "Insights").click();
  await page
    .getByRole("navigation", { name: "Insights" })
    .getByRole("link", { name: "Trends" })
    .click();
  await page.getByLabel("Event 1").selectOption("order_placed");
  await page.getByLabel("Measure 1").selectOption({ label: "Unique company(s)" });
  const table = page.getByRole("region", { name: "Trends as a table" });
  await expect(
    table
      .getByRole("row", { name: /^order_placed/ })
      .getByRole("cell")
      .first(),
  ).toHaveText("1");
});
