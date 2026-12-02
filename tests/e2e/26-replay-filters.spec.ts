import { type Page, expect } from "@playwright/test";

import { createProject, signIn, test, waitForEvent } from "./admin.ts";

function tab(page: Page, name: string) {
  return page.getByRole("navigation", { name: "Project", exact: true }).getByRole("link", { name });
}

/** Fills the replay list's filters and applies them. */
async function filter(
  page: Page,
  { event = "", level = "Any level", text = "" }: { event?: string; level?: string; text?: string },
) {
  const filters = page.getByRole("form", { name: "Filters" });
  await filters.getByLabel("Performed event").fill(event);
  await filters.getByLabel("Console level").selectOption({ label: level });
  await filters.getByLabel("Console contains").fill(text);
  await filters.getByRole("button", { name: "Filter" }).click();
}

test("replay filters: recordings found by the events of their session and by their console", async ({
  page,
  context,
  baseURL,
}) => {
  await signIn(page);
  const token = await createProject(page, "Replay filters");
  await page.getByRole("checkbox", { name: "Record sessions" }).click();
  await expect(page.getByRole("status")).toHaveText("Saved.");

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
  await shop.waitForTimeout(1_000);
  await shop.getByRole("button", { name: "Add to cart" }).click();
  // Check out fails and logs "Payment failed" to the console.
  await shop.getByRole("button", { name: "Check out" }).click();
  await expect(shop.getByRole("alert")).toHaveText("The payment failed: it was reported.");

  await tab(page, "Events").click();
  await waitForEvent(page, "add_to_cart");
  await tab(page, "Replays").click();
  const recording = page.getByRole("row").filter({ hasText: "127.0.0.1:5174" });
  await expect(async () => {
    await page.reload();
    await expect(recording).toBeVisible({ timeout: 1_000 });
  }).toPass({ timeout: 30_000 });

  await filter(page, { event: "add_to_cart" });
  await expect(page).toHaveURL(/event=add_to_cart/);
  await expect(recording).toBeVisible();
  await filter(page, { event: "purchase" });
  await expect(page.getByText("No recordings match these filters.")).toBeVisible();

  // The console line arrives with a later part of the recording.
  await filter(page, { level: "Error", text: "payment failed" });
  await expect(async () => {
    await page.reload();
    await expect(recording).toBeVisible({ timeout: 1_000 });
  }).toPass({ timeout: 30_000 });
  await filter(page, { level: "Warning" });
  await expect(page.getByText("No recordings match these filters.")).toBeVisible();

  // Match any: the console line is enough when the event isn't there.
  await filter(page, { event: "purchase", text: "payment failed" });
  await expect(page.getByText("No recordings match these filters.")).toBeVisible();
  const filters = page.getByRole("form", { name: "Filters" });
  await filters.getByLabel("Match").selectOption({ label: "Any filter" });
  await filters.getByRole("button", { name: "Filter" }).click();
  await expect(recording).toBeVisible();
  await shop.close();
});
