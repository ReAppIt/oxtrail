import { execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { type Page, expect } from "@playwright/test";

import { createProject, signIn, waitForEvent, test } from "./admin.ts";

/** A project tab, such as Insights. */
function tab(page: Page, name: string) {
  return page.getByRole("navigation", { name: "Project" }).getByRole("link", { name });
}

test("a funnel and a retention grid, saved onto a dashboard", async ({ page, baseURL }) => {
  await signIn(page);
  const token = await createProject(page, "Sales");

  // Two people identify and then order, through posthog-node.
  for (const run of [`f${Date.now().toString(36)}`, `g${Date.now().toString(36)}`]) {
    execFileSync(process.execPath, ["send.ts"], {
      cwd: fileURLToPath(new URL("../../examples/node/", import.meta.url)),
      env: { ...process.env, OXTRAIL_HOST: baseURL, OXTRAIL_TOKEN: token, RUN_ID: run },
      stdio: "pipe",
    });
  }
  await tab(page, "Events").click();
  await waitForEvent(page, "order_placed");

  await tab(page, "Dashboards").click();
  await expect(page.getByRole("heading", { name: "New dashboard" })).toBeVisible();
  await page.getByLabel("Name", { exact: true }).fill("Weekly review");
  await page.getByRole("button", { name: "Create dashboard" }).click();
  await expect(page.getByRole("heading", { name: "Weekly review" })).toBeVisible();

  await tab(page, "Insights").click();
  await page
    .getByRole("navigation", { name: "Insights" })
    .getByRole("link", { name: "Funnels" })
    .click();
  // The page opens on one step and calculates nothing until there are two.
  const twoSteps = page.getByText("Funnels require at least two steps before calculating.");
  await expect(twoSteps).toBeVisible();
  await expect(page.getByLabel("Step 1")).toHaveValue("$pageview");
  await expect(page.getByLabel("Date range")).toHaveValue("-7d");
  await page.getByRole("button", { name: "Add step" }).click();
  await expect(page.getByRole("heading", { name: "$pageview → $pageview" })).toBeVisible();
  await expect(twoSteps).toBeHidden();
  await page.getByRole("button", { name: "Remove step 2" }).click();
  await expect(twoSteps).toBeVisible();
  await expect(page.getByRole("button", { name: /^Remove step/ })).toHaveCount(0);
  await page.getByLabel("Step 1").selectOption("$identify");
  await page.getByRole("button", { name: "Add step" }).click();
  await page.getByLabel("Step 2").selectOption("order_placed");
  const funnel = page.getByRole("region", { name: "Funnel" });
  await expect(funnel.getByRole("row", { name: /^2\. order_placed/ })).toContainText("100%");
  await page.getByLabel("Name", { exact: true }).fill("Identify to order");
  await page.getByLabel("Add to dashboard").selectOption("Weekly review");
  await page.getByRole("button", { name: "Save insight" }).click();
  await expect(page.getByRole("heading", { name: "Identify to order" })).toBeVisible();
  await expect(page.getByText("On Weekly review")).toBeVisible();

  await page
    .getByRole("navigation", { name: "Insights" })
    .getByRole("link", { name: "Retention" })
    .click();
  await page.getByLabel("Who did").selectOption("$identify");
  await page.getByLabel("Came back to do").selectOption("order_placed");
  const grid = page.getByRole("region", { name: "Retention as a table" });
  await expect(grid.getByRole("row").last()).toContainText("2");
  await page.getByLabel("Name", { exact: true }).fill("Order retention");
  await page.getByRole("button", { name: "Save insight" }).click();
  await expect(page.getByRole("heading", { name: "Order retention" })).toBeVisible();

  await page
    .getByRole("navigation", { name: "Insights" })
    .getByRole("link", { name: "Saved" })
    .click();
  await expect(page.getByRole("link", { name: "Identify to order" })).toBeVisible();
  await expect(page.getByRole("link", { name: "Order retention" })).toBeVisible();

  // The dashboard shows the funnel computed again; a tile can come off it.
  await tab(page, "Dashboards").click();
  await page.getByRole("link", { name: "Weekly review" }).click();
  const tile = page.getByRole("region", { name: "Identify to order" });
  await expect(tile.getByRole("row", { name: /^2\. order_placed/ })).toContainText("2");
  await page.getByLabel("Date range").selectOption("Last 24 hours");
  await expect(tile.getByRole("row", { name: /^2\. order_placed/ })).toContainText("2");
  await tile.getByRole("button", { name: "Remove" }).click();
  await expect(page.getByText("Nothing here yet")).toBeVisible();
});
