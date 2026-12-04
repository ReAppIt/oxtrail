import { type Page, expect } from "@playwright/test";

import { createProject, signIn, test, waitForEvent } from "./admin.ts";

type SentQuery = {
  series: { event: string | null }[];
  trendsFilter?: { formulaNodes: { formula: string; custom_name?: string }[] };
};

// The numbers are checked as en-US formats them.
test.use({ locale: "en-US" });

function tab(page: Page, name: string) {
  return page.getByRole("navigation", { name: "Project", exact: true }).getByRole("link", { name });
}

/** The next trends query the page sends that `matches`, past the ones still in flight. */
async function querySent(page: Page, matches: (query: SentQuery) => boolean) {
  const request = await page.waitForRequest(
    (request) =>
      request.method() === "POST" &&
      request.url().endsWith("/query/") &&
      matches(request.postDataJSON().query),
  );
  return request.postDataJSON().query as SentQuery;
}

function escaped(text: string) {
  return text.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

test("trends formulas: typed over the series' letters, refused with the server's message, saved onto a dashboard", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(90_000); // the events can take up to 30 s to be stored
  await signIn(page);
  const token = await createProject(page, "Formulas");

  await tab(page, "Dashboards").click();
  await page.getByLabel("Name", { exact: true }).fill("Ratios");
  await page.getByRole("button", { name: "Create dashboard" }).click();
  await expect(page.getByRole("heading", { name: "Ratios" })).toBeVisible();

  // A visitor opens the shop in three tabs (3 $pageview) and adds the mug twice (2 add_to_cart).
  const visitor = await page.context().browser()!.newContext();
  await visitor.addInitScript(() => {
    Object.defineProperty(navigator, "webdriver", { get: () => false });
    Object.defineProperty(navigator, "userAgentData", { get: () => undefined });
  });
  const shopUrl = `http://127.0.0.1:5174/?host=${encodeURIComponent(baseURL ?? "")}&token=${token}`;
  for (let opened = 0; opened < 3; opened++) {
    const shop = await visitor.newPage();
    await shop.goto(shopUrl);
    await expect(shop.getByRole("heading", { name: "Example shop" })).toBeVisible();
  }
  const shop = visitor.pages().at(-1)!;
  await shop.getByRole("button", { name: "Add to cart" }).click();
  await shop.getByRole("button", { name: "Add to cart" }).click();
  await expect(shop.getByText("2 in your cart.")).toBeVisible();

  await tab(page, "Events").click();
  await waitForEvent(page, "add_to_cart");
  await waitForEvent(page, "$pageview");

  await tab(page, "Insights").click();
  await page
    .getByRole("navigation", { name: "Insights" })
    .getByRole("link", { name: "Trends" })
    .click();
  await page.getByLabel("Event 1").selectOption("add_to_cart");
  await page.getByRole("button", { name: "Add series" }).click();
  await page.getByLabel("Event 2").selectOption("$pageview");
  await expect(page.getByRole("group", { name: "Series A" })).toContainText("A");
  await expect(page.getByRole("group", { name: "Series B" })).toContainText("B");
  const table = page.getByRole("region", { name: "Trends as a table" });
  await expect(table.getByRole("row", { name: /^\$pageview/ })).toBeVisible();

  // By keyboard: the new formula field takes the focus, Enter applies it.
  await page.getByRole("button", { name: "Add formula" }).press("Enter");
  const formula = page.getByLabel("Formula 1", { exact: true });
  await expect(formula).toBeFocused();
  await page.keyboard.type("A / B * 100");
  const sent = querySent(page, (query) => query.trendsFilter !== undefined);
  await page.keyboard.press("Enter");
  const query = await sent;
  expect(query.trendsFilter).toEqual({ formulaNodes: [{ formula: "A / B * 100" }] });
  expect(query.series.map((series) => series.event)).toEqual(["add_to_cart", "$pageview"]);

  // The formula's row replaces the series' rows: 2 / 3 * 100 once every event is stored.
  const ratio = table.getByRole("row", { name: /^Formula \(A \/ B \* 100\)/ });
  await expect(async () => {
    await page.reload();
    await expect(ratio.getByRole("cell").first()).toHaveText("66.667", { timeout: 1_000 });
  }).toPass({ timeout: 30_000 });
  await expect(table.getByRole("row")).toHaveCount(2);
  await expect(page.locator(".recharts-line")).toHaveCount(1);
  await expect(
    page.getByRole("heading", { name: "A / B * 100 on add_to_cart, $pageview" }),
  ).toBeVisible();
  // The reload kept it: the formula lives in the address.
  await expect(formula).toHaveValue("A / B * 100");

  // Refused formulas show the server's message by the field, keep the text and the last chart.
  for (const [typed, message] of [
    ["A / C", "Formula references series C, but only 2 series are defined (A, B)"],
    ["A // B", "Formulas only support arithmetic ( + - * / % ** ) between series, not FloorDiv"],
    ["A+".repeat(512) + "B", "The formula is 1025 bytes; a formula can have at most 1024."],
  ] as const) {
    await formula.fill(typed);
    await formula.press("Enter");
    await expect(formula).toHaveAccessibleDescription(new RegExp(`^${escaped(message)}`));
    await expect(formula).toHaveAttribute("aria-invalid", "true");
    await expect(formula).toHaveValue(typed);
    await expect(page.getByText("The last answer, until the query above is fixed.")).toBeVisible();
    await expect(ratio.getByRole("cell").first()).toHaveText("66.667");
    await expect(page.getByRole("button", { name: "Save insight" })).toHaveCount(0);
  }

  await formula.fill("A / B * 100");
  await formula.press("Enter");
  await expect(formula).not.toHaveAttribute("aria-invalid");
  await expect(page.getByText("The last answer, until the query above is fixed.")).toBeHidden();

  // A second formula, named: a row of its own, below zero.
  await page.getByRole("button", { name: "Add formula" }).click();
  await page.getByLabel("Formula 2", { exact: true }).fill("A - B");
  await page.getByLabel("Name of formula 2").fill("Carts minus views");
  const sentNamed = querySent(page, (query) =>
    Boolean(query.trendsFilter?.formulaNodes[1]?.custom_name),
  );
  await page.getByLabel("Name of formula 2").press("Enter");
  const named = await sentNamed;
  expect(named.trendsFilter).toEqual({
    formulaNodes: [
      { formula: "A / B * 100" },
      { formula: "A - B", custom_name: "Carts minus views" },
    ],
  });
  const gap = table.getByRole("row", { name: /^Carts minus views/ });
  await expect(gap.getByRole("cell").first()).toHaveText("-1");
  await expect(table.getByRole("row")).toHaveCount(3);

  // By a breakdown: each formula has a row per value, named by both.
  await page.getByLabel("Break down by").selectOption("$browser");
  await expect(table.getByRole("row", { name: /^Formula \(A \/ B \* 100\) – / })).toContainText(
    "66.667",
  );
  await expect(table.getByRole("row", { name: /^Carts minus views – / })).toContainText("-1");
  await page.getByLabel("Break down by").selectOption("Nothing");

  // Against the previous period, which had no events: 0 for both formulas.
  await page.getByRole("checkbox", { name: "Compare to the previous period" }).click();
  const previous = table.getByRole("row", {
    name: /^Formula \(A \/ B \* 100\) \(previous period\)/,
  });
  await expect(previous.getByRole("cell").first()).toHaveText("0");
  await expect(table.getByRole("row")).toHaveCount(5);
  await page.getByRole("checkbox", { name: "Compare to the previous period" }).click();
  await expect(table.getByRole("row")).toHaveCount(3);

  // Saved onto the dashboard: the insight and its tile compute the formulas again.
  await page.getByLabel("Name", { exact: true }).fill("Carts per 100 views");
  await page.getByLabel("Add to dashboard").selectOption("Ratios");
  await page.getByRole("button", { name: "Save insight" }).click();
  await expect(page.getByRole("heading", { name: "Carts per 100 views" })).toBeVisible();
  await expect(page.getByText("On Ratios")).toBeVisible();

  await page
    .getByRole("navigation", { name: "Insights" })
    .getByRole("link", { name: "Saved" })
    .click();
  await page.getByRole("link", { name: "Carts per 100 views" }).click();
  const saved = page.getByRole("region", { name: "Carts per 100 views as a table" });
  await expect(saved.getByRole("row", { name: /^Formula \(A \/ B \* 100\)/ })).toContainText(
    "66.667",
  );
  await expect(saved.getByRole("row", { name: /^Carts minus views/ })).toContainText("-1");

  await tab(page, "Dashboards").click();
  await page.getByRole("link", { name: "Ratios" }).click();
  const tile = page.getByRole("region", { name: "Carts per 100 views" });
  await expect(tile.getByRole("row", { name: /^Formula \(A \/ B \* 100\)/ })).toContainText(
    "66.667",
  );
  await expect(tile.getByRole("row", { name: /^Carts minus views/ })).toContainText("-1");

  await visitor.close();
});
