import { type Browser, type Page, expect } from "@playwright/test";

import { createProject, signIn, test } from "./admin.ts";

// The numbers are checked as en-US formats them.
test.use({ locale: "en-US" });

function tab(page: Page, name: string) {
  return page.getByRole("navigation", { name: "Project", exact: true }).getByRole("link", { name });
}

function insightsView(page: Page, name: string) {
  return page.getByRole("navigation", { name: "Insights" }).getByRole("link", { name });
}

/** A visitor in examples/react who signs in as `email` and adds the mug `times` times. */
async function visit(browser: Browser, shopUrl: string, email: string, times: number) {
  const visitor = await browser.newContext();
  await visitor.addInitScript(() => {
    Object.defineProperty(navigator, "webdriver", { get: () => false });
    Object.defineProperty(navigator, "userAgentData", { get: () => undefined });
  });
  const shop = await visitor.newPage();
  await shop.goto(shopUrl);
  await shop.getByLabel("Email").fill(email);
  await shop.getByRole("button", { name: "Sign in" }).click();
  await expect(shop.getByText(`Signed in as ${email}.`)).toBeVisible();
  for (let added = 0; added < times; added++) {
    await shop.getByRole("button", { name: "Add to cart" }).click();
  }
  await expect(shop.getByText(`${times} in your cart.`)).toBeVisible();
  return visitor;
}

test("lifecycle and stickiness: a new and a returning visitor, counted as PostHog defines them, saved onto a dashboard", async ({
  page,
  baseURL,
  browser,
}) => {
  test.setTimeout(120_000); // the events can take up to 30 s to be stored
  await signIn(page);
  const token = await createProject(page, "Lifecycle");

  await tab(page, "Dashboards").click();
  await page.getByLabel("Name", { exact: true }).fill("Visitors");
  await page.getByRole("button", { name: "Create dashboard" }).click();
  await expect(page.getByRole("heading", { name: "Visitors" })).toBeVisible();

  // Yesterday the returning visitor added the mug once: a browser can't send yesterday, the capture API can.
  const yesterday = new Date(Date.now() - 24 * 3_600_000).toISOString();
  const history = await page.request.post("/batch/", {
    data: {
      api_key: token,
      batch: [{ event: "add_to_cart", distinct_id: "returning@example.com", timestamp: yesterday }],
    },
  });
  expect(history.status()).toBe(200);

  // Today both sign in through posthog-js; the returning visitor adds the mug twice, the new one once.
  const shopUrl = `http://127.0.0.1:5174/?host=${encodeURIComponent(baseURL ?? "")}&token=${token}`;
  const returning = await visit(browser, shopUrl, "returning@example.com", 2);
  const fresh = await visit(browser, shopUrl, "new@example.com", 1);

  // Lifecycle of add_to_cart by day over 8 days: the returning visitor is new yesterday and returning today.
  await tab(page, "Insights").click();
  await insightsView(page, "Lifecycle").click();
  const event = page.getByLabel("Event", { exact: true });
  await expect(async () => {
    await page.reload();
    await expect(event.locator("option", { hasText: "add_to_cart" })).toHaveCount(1, {
      timeout: 1_000,
    });
  }).toPass({ timeout: 30_000 });
  await event.selectOption("add_to_cart");
  await page.getByLabel("Date range").selectOption({ label: "Last 7 days" });
  await expect(page).toHaveURL(/event=add_to_cart.*range=-7d|range=-7d.*event=add_to_cart/);
  await expect(page.getByRole("heading", { name: "Lifecycle of add_to_cart" })).toBeVisible();
  const lifecycle = page.getByRole("region", { name: "Lifecycle as a table" });
  const cells = (name: RegExp) => lifecycle.getByRole("row", { name }).getByRole("cell");
  // The first cell is the total, the last two yesterday and today.
  await expect(async () => {
    await page.reload();
    await expect(cells(/^New/)).toHaveText(["2", "0", "0", "0", "0", "0", "0", "1", "1"], {
      timeout: 1_000,
    });
    await expect(cells(/^Returning/)).toHaveText(["1", "0", "0", "0", "0", "0", "0", "0", "1"], {
      timeout: 1_000,
    });
  }).toPass({ timeout: 30_000 });
  await expect(cells(/^Resurrecting/)).toHaveText(["0", "0", "0", "0", "0", "0", "0", "0", "0"]);
  await expect(cells(/^Dormant/)).toHaveText(["0", "0", "0", "0", "0", "0", "0", "0", "0"]);
  await expect(page.locator(".recharts-bar")).toHaveCount(4);

  // A status can be left out, by keyboard: its row and its bars go.
  const dormant = page.getByRole("checkbox", { name: "Dormant" });
  await dormant.focus();
  await page.keyboard.press("Space");
  await expect(dormant).not.toBeChecked();
  await expect(lifecycle.getByRole("row", { name: /^Dormant/ })).toHaveCount(0);
  await expect(page.locator(".recharts-bar")).toHaveCount(3);

  await page.getByLabel("Name", { exact: true }).fill("Cart lifecycle");
  await page.getByLabel("Add to dashboard").selectOption("Visitors");
  await page.getByRole("button", { name: "Save insight" }).click();
  await expect(page.getByRole("heading", { name: "Cart lifecycle" })).toBeVisible();
  await expect(page.getByText("On Visitors")).toBeVisible();
  const savedLifecycle = page.getByRole("region", { name: "Cart lifecycle as a table" });
  await expect(savedLifecycle.getByRole("row", { name: /^New/ }).getByRole("cell")).toHaveText([
    "2",
    "0",
    "0",
    "0",
    "0",
    "0",
    "0",
    "1",
    "1",
  ]);
  await expect(savedLifecycle.getByRole("row", { name: /^Dormant/ })).toHaveCount(0);

  // Stickiness of add_to_cart by day: one visitor on one day, one on two.
  await insightsView(page, "Stickiness").click();
  await page.getByLabel("Event", { exact: true }).selectOption("add_to_cart");
  await page.getByLabel("Date range").selectOption({ label: "Last 7 days" });
  const stickiness = page.getByRole("region", { name: "Stickiness as a table" });
  const counts = stickiness.getByRole("row", { name: /^add_to_cart/ }).getByRole("cell");
  // Last 7 days by day is 8 days: the last column is "8 days".
  await expect(stickiness.getByRole("columnheader").last()).toHaveText("8 days");
  await expect(counts).toHaveText(["2", "1", "1", "0", "0", "0", "0", "0", "0"]);

  // The server's refusal shows at the field it names, and the last answer stays.
  await page.getByLabel("Events in it").selectOption({ label: "At least" });
  const value = page.getByLabel("Number of events");
  await expect(value).toHaveValue("1");
  await value.fill("0");
  const refused = page.waitForResponse(
    (response) => response.url().endsWith("/query/") && response.status() === 400,
  );
  await value.press("Enter");
  await refused;
  await expect(value).toHaveAttribute("aria-invalid", "true");
  await expect(value).toHaveAccessibleDescription(
    "The stickiness criteria's value is 0; it can be 1 to 1000000.",
  );
  await expect(page.getByText("The last answer, until the query above is fixed.")).toBeVisible();
  await expect(counts).toHaveText(["2", "1", "1", "0", "0", "0", "0", "0", "0"]);

  // At least two adds in a day: only the returning visitor's today counts.
  await value.fill("2");
  await value.press("Enter");
  await expect(value).not.toHaveAttribute("aria-invalid");
  await expect(counts).toHaveText(["1", "1", "0", "0", "0", "0", "0", "0", "0"]);

  await page.getByLabel("Events in it").selectOption({ label: "At least one event" });
  await expect(counts).toHaveText(["2", "1", "1", "0", "0", "0", "0", "0", "0"]);
  await page.getByLabel("Name", { exact: true }).fill("Cart stickiness");
  await page.getByLabel("Add to dashboard").selectOption("Visitors");
  await page.getByRole("button", { name: "Save insight" }).click();
  await expect(page.getByRole("heading", { name: "Cart stickiness" })).toBeVisible();

  // The dashboard computes both again.
  await tab(page, "Dashboards").click();
  await page.getByRole("link", { name: "Visitors" }).click();
  const lifecycleTile = page.getByRole("region", { name: "Cart lifecycle as a table" });
  await expect(lifecycleTile.getByRole("row", { name: /^Returning/ }).getByRole("cell")).toHaveText(
    ["1", "0", "0", "0", "0", "0", "0", "0", "1"],
  );
  await expect(lifecycleTile.getByRole("row", { name: /^Dormant/ })).toHaveCount(0);
  const stickinessTile = page.getByRole("region", { name: "Cart stickiness as a table" });
  await expect(
    stickinessTile.getByRole("row", { name: /^add_to_cart/ }).getByRole("cell"),
  ).toHaveText(["2", "1", "1", "0", "0", "0", "0", "0", "0"]);

  await returning.close();
  await fresh.close();
});
