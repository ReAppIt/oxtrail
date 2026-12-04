import { type Locator, type Page, expect } from "@playwright/test";

import { createProject, signIn, test, waitForEvent } from "./admin.ts";

test.use({ locale: "en-US" });

function tab(page: Page, name: string) {
  return page.getByRole("navigation", { name: "Project", exact: true }).getByRole("link", { name });
}

/** The marker of the annotation that says `text`, on the charts inside `scope`. */
function marker(scope: Locator, text: string) {
  return scope.getByRole("button", { name: new RegExp(`^Annotation on .*: ${text}$`) });
}

/** Saves the trends query on the page as `name`, onto `dashboard`; leaves the saved insight's page open. */
async function saveTrends(page: Page, event: string, name: string, dashboard: string) {
  await tab(page, "Insights").click();
  await page
    .getByRole("navigation", { name: "Insights" })
    .getByRole("link", { name: "Trends" })
    .click();
  await page.getByLabel("Event 1").selectOption(event);
  await expect(page.locator(".recharts-line")).toHaveCount(1);
  await page.getByLabel("Name", { exact: true }).fill(name);
  await page.getByLabel("Add to dashboard").selectOption(dashboard);
  await page.getByRole("button", { name: "Save insight" }).click();
  await expect(page.getByRole("heading", { name })).toBeVisible();
}

test("annotations: added from a trends chart, shown by scope, edited and deleted", async ({
  page,
  browser,
  baseURL,
}) => {
  await signIn(page);
  const token = await createProject(page, "Annotations");
  const project = page.url().match(/\/project\/(\d+)\//)?.[1];

  // A visitor of examples/react views the shop and adds to the cart, through posthog-js.
  const context = await browser.newContext();
  await context.addInitScript(() => {
    Object.defineProperty(navigator, "webdriver", { get: () => false });
    Object.defineProperty(navigator, "userAgentData", { get: () => undefined });
  });
  const shop = await context.newPage();
  await shop.goto(
    `http://127.0.0.1:5174/?host=${encodeURIComponent(baseURL ?? "")}&token=${token}`,
  );
  await shop.getByRole("button", { name: "Add to cart" }).click();
  await expect(shop.getByText("1 in your cart.")).toBeVisible();
  await tab(page, "Events").click();
  await waitForEvent(page, "add_to_cart");
  await waitForEvent(page, "$pageview");
  await context.close();

  await tab(page, "Dashboards").click();
  await page.getByLabel("Name", { exact: true }).fill("Launch");
  await page.getByRole("button", { name: "Create dashboard" }).click();
  await expect(page.getByRole("heading", { name: "Launch" })).toBeVisible();
  await saveTrends(page, "add_to_cart", "Carts", "Launch");
  await saveTrends(page, "$pageview", "Pageviews", "Launch");

  // An annotation from the saved trends chart, at its last day, for the whole project.
  const chart = page.getByRole("region", { name: "Pageviews" });
  await chart.getByRole("button", { name: "Add annotation" }).click();
  const form = chart.getByRole("form", { name: "Add annotation" });
  await expect(form.getByLabel("Shows on")).toHaveValue("project");
  const options = await form.getByLabel("Shows on").locator("option").allTextContents();
  expect(options).toEqual(["This insight", "This project", "Every project"]);
  await form.getByLabel("Note").fill("Launched the spring sale");
  const created = page.waitForResponse(
    (response) =>
      response.url().includes("/annotations/") && response.request().method() === "POST",
  );
  await form.getByRole("button", { name: "Save annotation" }).click();
  expect((await created).status()).toBe(201);
  await expect(chart.getByRole("status")).toContainText("Annotation added on");
  const onChart = marker(chart, "Launched the spring sale");
  await expect(onChart).toHaveCount(1);

  // Its text shows on hover, and on keyboard focus: the marker sits just before "Add annotation".
  await onChart.hover();
  const tooltip = page.locator('[data-slot="tooltip-content"]');
  await expect(tooltip).toContainText("Launched the spring sale");
  await page.mouse.move(0, 0);
  await expect(tooltip).toBeHidden();
  await chart.getByRole("button", { name: "Add annotation" }).focus();
  await page.keyboard.press("Shift+Tab");
  await expect(onChart).toBeFocused();
  await expect(tooltip).toContainText("Launched the spring sale");
  await page.keyboard.press("Escape");

  // One hidden from the interface, made through the API as a deploy tool would, shows nowhere.
  const hidden = await page.request.post(`/api/projects/${project}/annotations/`, {
    data: {
      content: "Hidden deploy",
      scope: "project",
      date_marker: new Date().toISOString(),
      hidden_in_user_interface: true,
      creation_type: "GIT",
    },
  });
  expect(hidden.status()).toBe(201);

  // Project-scoped: on the dashboard tile of the other insight too.
  await tab(page, "Dashboards").click();
  await page.getByRole("link", { name: "Launch" }).click();
  const carts = page.getByRole("region", { name: "Carts" });
  const pageviews = page.getByRole("region", { name: "Pageviews" });
  await expect(marker(carts, "Launched the spring sale")).toHaveCount(1);
  await expect(marker(pageviews, "Launched the spring sale")).toHaveCount(1);
  await expect(page.getByRole("button", { name: /Hidden deploy/ })).toHaveCount(0);

  // Edited on the list page: new text, and scoped to the insight it was made on.
  await tab(page, "Annotations").click();
  await expect(page.getByRole("row", { name: /Launched the spring sale/ })).toContainText(
    "This project",
  );
  await expect(page.getByText("Hidden deploy")).toHaveCount(0);
  await page.getByRole("button", { name: "Edit Launched the spring sale" }).click();
  const edit = page.getByRole("form", { name: "Edit annotation" });
  await edit.getByLabel("Note").fill("Spring sale, second week");
  await edit.getByLabel("Shows on").selectOption("Insight: Pageviews");
  const saved = page.waitForResponse(
    (response) =>
      response.url().includes("/annotations/") && response.request().method() === "PATCH",
  );
  await edit.getByRole("button", { name: "Save" }).click();
  expect((await saved).status()).toBe(200);
  await expect(page.getByRole("status")).toHaveText("Annotation saved.");
  const row = page.getByRole("row", { name: /Spring sale, second week/ });
  await expect(row.getByRole("link", { name: "Insight: Pageviews" })).toBeVisible();

  // A 400 lands at the field it names, and what was typed stays.
  await page.getByRole("button", { name: "New annotation" }).click();
  const create = page.getByRole("form", { name: "New annotation" });
  const tooLong = "x".repeat(8_193);
  await create.getByLabel("Note").fill(tooLong);
  await create.getByRole("button", { name: "Add annotation" }).click();
  await expect(
    create.getByText("Ensure this field has no more than 8192 characters; it has 8193."),
  ).toBeVisible();
  await expect(create.getByLabel("Note")).toHaveAttribute("aria-invalid", "true");
  await expect(create.getByLabel("Note")).toHaveValue(tooLong);
  await create.getByRole("button", { name: "Cancel" }).click();

  // Insight-scoped: on its own tile, not on the other insight's.
  await tab(page, "Dashboards").click();
  await page.getByRole("link", { name: "Launch" }).click();
  await expect(marker(pageviews, "Spring sale, second week")).toHaveCount(1);
  await expect(carts.locator("[data-annotation-marker]")).toHaveCount(0);

  // Deleted on the list page: gone from the list and from the chart.
  await tab(page, "Annotations").click();
  await page.getByRole("button", { name: "Delete Spring sale, second week" }).click();
  const deleted = page.waitForResponse(
    (response) =>
      response.url().includes("/annotations/") && response.request().method() === "PATCH",
  );
  await page.getByRole("button", { name: "Yes, delete" }).click();
  expect((await deleted).status()).toBe(200);
  await expect(page.getByRole("status")).toHaveText("Annotation deleted.");
  await page.reload();
  await expect(page.getByText("No annotations yet")).toBeVisible();
  await tab(page, "Dashboards").click();
  await page.getByRole("link", { name: "Launch" }).click();
  await expect(pageviews.locator(".recharts-line")).toHaveCount(1);
  await expect(page.locator("[data-annotation-marker]")).toHaveCount(0);
});
