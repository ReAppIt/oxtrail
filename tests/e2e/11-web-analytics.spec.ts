import { type Page, expect, test } from "@playwright/test";

import { createProject, signIn, waitForEvent } from "./admin.ts";

function tab(page: Page, name: string) {
  return page.getByRole("navigation", { name: "Project" }).getByRole("link", { name });
}

test("web analytics: posthog-js visits counted as visitors, sessions and pages", async ({
  page,
  context,
  baseURL,
}) => {
  await signIn(page);
  const token = await createProject(page, "Web analytics");

  // Two visitors in examples/react, each in their own browser; posthog-js drops automated browsers,
  // so these look like people's. They stay open: posthog-js sends in batches.
  const visitors = [];
  for (let visit = 0; visit < 2; visit += 1) {
    const visitor = await context.browser()!.newContext();
    visitors.push(visitor);
    const shop = await visitor.newPage();
    await shop.addInitScript(() => {
      Object.defineProperty(navigator, "webdriver", { get: () => false });
      Object.defineProperty(navigator, "userAgentData", { get: () => undefined });
    });
    await shop.goto(
      `http://127.0.0.1:5174/?host=${encodeURIComponent(baseURL ?? "")}&token=${token}`,
    );
    await shop.getByRole("button", { name: "Add to cart" }).click();
    await expect(shop.getByText("1 in your cart.")).toBeVisible();
  }

  await tab(page, "Events").click();
  await waitForEvent(page, "$autocapture");
  await tab(page, "Web analytics").click();

  const overview = page.getByRole("region", { name: "Overview" });
  await expect(async () => {
    await page.reload();
    await expect(overview.getByText("Visitors").locator("..")).toContainText("2", {
      timeout: 1_000,
    });
  }).toPass({ timeout: 20_000 });
  await expect(overview.getByText("Sessions", { exact: true }).locator("..")).toContainText("2");
  // A click in each session: no bounces.
  await expect(overview.getByText("Bounce rate").locator("..")).toContainText("0%");

  const pages = page.getByRole("region", { name: "Pages" });
  await expect(pages.getByRole("row", { name: /^\// })).toContainText("2");
  const browsers = page.getByRole("region", { name: "Browsers" });
  await expect(browsers.getByRole("row", { name: /^Chrome/ })).toContainText("2");

  for (const visitor of visitors) await visitor.close();
});
