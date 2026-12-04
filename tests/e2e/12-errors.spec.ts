import { type Page, expect } from "@playwright/test";

import { createProject, signIn, test } from "./admin.ts";

function tab(page: Page, name: string) {
  return page.getByRole("navigation", { name: "Project" }).getByRole("link", { name });
}

test("errors: one failure reported by posthog-js and Sentry, grouped into one issue", async ({
  page,
  context,
  baseURL,
}) => {
  await signIn(page);
  const token = await createProject(page, "Errors");
  const dsn =
    (
      await page.getByRole("region", { name: "Sentry DSN" }).locator("code").textContent()
    )?.trim() ?? "";
  expect(dsn).toMatch(/^http:\/\/phc_\w+@127\.0\.0\.1:\d+\/\d+$/);

  // examples/react reports the same failed checkout with posthog-js and with Sentry's React SDK.
  const shop = await context.newPage();
  await shop.addInitScript(() => {
    Object.defineProperty(navigator, "webdriver", { get: () => false });
    Object.defineProperty(navigator, "userAgentData", { get: () => undefined });
  });
  await shop.goto(
    `http://127.0.0.1:5174/?host=${encodeURIComponent(baseURL ?? "")}&token=${token}&dsn=${encodeURIComponent(dsn)}`,
  );
  await shop.getByRole("button", { name: "Check out" }).click();
  await expect(shop.getByRole("alert")).toHaveText("The payment failed: it was reported.");

  await tab(page, "Errors").click();
  const issue = page.getByRole("row", { name: /Payment provider unreachable/ });
  await expect(async () => {
    await page.reload();
    await expect(issue.getByRole("cell").first()).toHaveText("2", { timeout: 1_000 });
  }).toPass({ timeout: 30_000 });
  // The example gives Sentry PostHog's distinct ID as the user: one user.
  await expect(issue.getByRole("cell").nth(1)).toHaveText("1");

  await issue.getByRole("link").click();
  await expect(page.getByRole("heading", { name: "Error", exact: true })).toBeVisible();
  await expect(page.getByRole("list", { name: "Error stack trace" })).toContainText("chargeCard");
  await page.getByRole("button", { name: "Resolve", exact: true }).click();
  await expect(page.getByText("Resolved: a new occurrence reopens it")).toBeVisible();

  await shop.close();
});
