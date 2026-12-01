import { type Page, expect, test } from "@playwright/test";

import { createProject, signIn } from "./admin.ts";

function tab(page: Page, name: string) {
  return page.getByRole("navigation", { name: "Project" }).getByRole("link", { name });
}

test("replay: posthog-js records the shop, and the recording plays in the portal", async ({
  page,
  context,
  baseURL,
}) => {
  await signIn(page);
  const token = await createProject(page, "Replay");
  await page.getByRole("checkbox", { name: "Record sessions" }).click();
  await expect(page.getByRole("status")).toHaveText("Saved.");

  // examples/react records with posthog-js once the project's remote config turns replay on.
  const shop = await context.newPage();
  await shop.addInitScript(() => {
    Object.defineProperty(navigator, "webdriver", { get: () => false });
    Object.defineProperty(navigator, "userAgentData", { get: () => undefined });
  });
  const configured = shop.waitForResponse((response) => response.url().endsWith("/config"));
  await shop.goto(
    `http://127.0.0.1:5174/?host=${encodeURIComponent(baseURL ?? "")}&token=${token}`,
  );
  await configured;
  // The recorder starts with the config; it sends its first snapshot once the page is used.
  await shop.waitForTimeout(1_000);
  await shop.getByRole("button", { name: "Add to cart" }).click();
  await shop.getByRole("button", { name: "Add to cart" }).click();
  await shop.getByLabel("Email").fill("replay@example.com");
  await shop.getByRole("button", { name: "Check out" }).click();
  await expect(shop.getByRole("alert")).toHaveText("The payment failed: it was reported.");

  await tab(page, "Replays").click();
  const row = page.getByRole("row").filter({ hasText: "127.0.0.1:5174" });
  await expect(async () => {
    await page.reload();
    await expect(row.getByRole("cell").nth(2)).toHaveText("3", { timeout: 1_000 });
  }).toPass({ timeout: 30_000 });

  await row.getByRole("link").click();
  await expect(
    page.frameLocator(".replay-screen iframe").getByRole("heading", { name: "Example shop" }),
  ).toBeVisible();
  await expect(page.getByRole("list", { name: "Console logs" })).toContainText("Payment failed");
  await page.getByRole("button", { name: "Play" }).click();
  await expect(page.getByRole("button", { name: "Pause" })).toBeVisible();

  await page.getByRole("link", { name: "All recordings" }).click();
  await expect(row).toContainText("watched");
  await shop.close();
});
