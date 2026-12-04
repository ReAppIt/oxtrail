import { type Browser, type Page, expect } from "@playwright/test";

import { createProject, signIn, test } from "./admin.ts";

// The numbers are checked as en-US formats them.
test.use({ locale: "en-US" });

function tab(page: Page, name: string) {
  return page.getByRole("navigation", { name: "Project", exact: true }).getByRole("link", { name });
}

/** A visitor in examples/react who doesn't look automated, as posthog-js drops automated ones. */
async function visitor(browser: Browser) {
  const context = await browser.newContext();
  await context.addInitScript(() => {
    Object.defineProperty(navigator, "webdriver", { get: () => false });
    Object.defineProperty(navigator, "userAgentData", { get: () => undefined });
  });
  return { context, shop: await context.newPage() };
}

/** One of the survey's totals: "Shown", "Dismissed" or "Sent". */
function total(page: Page, term: string) {
  return page
    .locator("dl > div")
    .filter({ has: page.getByRole("term").getByText(term, { exact: true }) });
}

/** Reloads the survey's page until `check` passes: the writer stores events in batches. */
async function untilShown(page: Page, check: () => Promise<void>) {
  await expect(async () => {
    await page.reload();
    await check();
  }).toPass({ timeout: 45_000 });
}

test("surveys: created and launched in the portal, answered in posthog-js, counted, stopped", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(240_000); // three visitors, each waiting for the writer's batches
  const browser = page.context().browser()!;
  await signIn(page);
  const token = await createProject(page, "Surveys");
  const shopUrl = `http://127.0.0.1:5174/?host=${encodeURIComponent(baseURL ?? "")}&token=${token}`;

  await page.getByRole("checkbox", { name: "Show surveys in your apps" }).click();
  await expect(page.getByRole("status").filter({ hasText: "Saved." })).toBeVisible();

  await tab(page, "Surveys").click();
  await expect(page.getByText("No surveys yet")).toBeVisible();
  await page.getByRole("link", { name: "New survey" }).click();

  await page.getByLabel("Type of question 1").selectOption("rating");
  await page.getByLabel("Question 1", { exact: true }).fill("How was your visit?");
  await page.getByLabel("Scale of question 1").selectOption("5");
  await page.getByRole("button", { name: "Add question" }).click();
  await expect(page.getByLabel("Question 2", { exact: true })).toBeFocused();
  await page.keyboard.type("What should we change?");

  // Reordered by keyboard: the focus follows the moved question, and the move is announced.
  await page.getByRole("button", { name: "Move up question 2" }).press("Enter");
  await expect(page.getByLabel("Question 1", { exact: true })).toHaveValue(
    "What should we change?",
  );
  await expect(page.getByRole("button", { name: "Move down question 1" })).toBeFocused();
  await expect(
    page.getByRole("status").filter({ hasText: "Question 2 moved to position 1 of 2." }),
  ).toHaveCount(1);
  await page.keyboard.press("Enter");
  await expect(page.getByLabel("Question 1", { exact: true })).toHaveValue("How was your visit?");
  await expect(page.getByRole("button", { name: "Move up question 2" })).toBeFocused();

  await page.getByRole("checkbox", { name: "Keep partial responses" }).click();

  // The server's refusal is the check, shown at the field it names; what was typed stays.
  await page.getByRole("button", { name: "Create survey" }).click();
  const name = page.getByLabel("Name", { exact: true });
  await expect(
    page.getByRole("alert").filter({ hasText: "This field may not be blank." }),
  ).toBeFocused();
  await expect(name).toHaveAttribute("aria-invalid", "true");
  await expect(name).toHaveAccessibleDescription("This field may not be blank.");
  await expect(page.getByLabel("Question 2", { exact: true })).toHaveValue(
    "What should we change?",
  );
  await name.fill("After checkout");
  await page.getByRole("button", { name: "Create survey" }).click();

  await expect(page.getByRole("heading", { name: "After checkout" })).toBeVisible();
  const surveyId = page.url().match(/\/surveys\/([0-9a-f-]{36})/)?.[1] ?? "";
  expect(surveyId).not.toBe("");
  await expect(page.getByText(/^Draft · Popover/)).toBeVisible();
  await page.getByRole("button", { name: "Launch" }).click();
  await page
    .getByRole("group", { name: "Launch this survey?" })
    .getByRole("button", { name: "Yes, launch" })
    .click();
  await expect(page.getByRole("status").filter({ hasText: "Launched." })).toBeVisible();
  await expect(page.getByText(/^Running · Popover/)).toBeVisible();

  // posthog-js draws the popover in an open shadow root, which Playwright's locators enter.
  const first = await visitor(browser);
  await first.shop.goto(shopUrl);
  const popover = first.shop.locator(`.PostHogSurvey-${surveyId}`);
  await expect(popover.getByText("How was your visit?")).toBeVisible({ timeout: 20_000 });
  await popover.getByRole("button", { name: "Rate 4" }).click();
  await popover.getByRole("button", { name: "Submit" }).click();
  await popover.getByRole("textbox").fill("A bigger mug, please");
  await popover.getByRole("button", { name: "Submit" }).click();
  await expect(popover.getByRole("textbox")).toBeHidden();

  // Two `survey sent` of one submission, partial then complete: one response, the rating once.
  const ratings = page.getByRole("region", { name: "Answers to question 1" });
  const answers = page.getByRole("list", { name: "Answers to question 2, newest first" });
  await untilShown(page, async () => {
    await expect(total(page, "Sent")).toContainText("1 person", { timeout: 1_000 });
  });
  await expect(total(page, "Sent")).toContainText("1 in all");
  await expect(total(page, "Shown")).toContainText("1 person");
  await expect(ratings.getByRole("row", { name: /^4 / }).getByRole("cell")).toHaveText([
    "",
    "1",
    "100%",
  ]);
  await expect(page.getByText("1 response · average 4")).toBeVisible();
  await expect(answers.getByRole("listitem")).toHaveCount(1);
  await expect(answers.getByRole("listitem")).toContainText("A bigger mug, please");

  // A running survey's form shows what can't change, and why.
  await page.getByRole("link", { name: "Edit" }).click();
  await expect(page.getByText("This survey is running, so what your apps show")).toBeVisible();
  await expect(page.getByLabel("Question 1", { exact: true })).toBeDisabled();
  await expect(page.getByRole("checkbox", { name: "Keep partial responses" })).toBeDisabled();
  await expect(page.getByLabel("Name", { exact: true })).toBeEnabled();
  await page.getByRole("link", { name: "Cancel" }).click();

  // Rated, then closed before the end: with partial responses on, a response.
  const second = await visitor(browser);
  await second.shop.goto(shopUrl);
  const again = second.shop.locator(`.PostHogSurvey-${surveyId}`);
  await expect(again.getByText("How was your visit?")).toBeVisible({ timeout: 20_000 });
  await again.getByRole("button", { name: "Rate 2" }).click();
  await again.getByRole("button", { name: "Submit" }).click();
  await expect(again.getByRole("textbox")).toBeVisible();
  await again.getByRole("button", { name: "Close survey" }).click();
  await expect(again.getByRole("textbox")).toBeHidden();

  await untilShown(page, async () => {
    await expect(total(page, "Sent")).toContainText("2 people", { timeout: 1_000 });
  });
  await expect(total(page, "Sent")).toContainText("2 in all");
  await expect(total(page, "Dismissed")).toContainText("0 people");
  await expect(total(page, "Shown")).toContainText("2 people");
  await expect(ratings.getByRole("row", { name: /^2 / }).getByRole("cell")).toHaveText([
    "",
    "1",
    "50%",
  ]);
  await expect(ratings.getByRole("row", { name: /^4 / }).getByRole("cell")).toHaveText([
    "",
    "1",
    "50%",
  ]);
  await expect(page.getByText("2 responses · average 3")).toBeVisible();
  await expect(answers.getByRole("listitem")).toHaveCount(1);
  await page.getByLabel("Date range").selectOption("-24h");
  await expect(page).toHaveURL(/range=-24h/);
  await expect(total(page, "Sent")).toContainText("2 in all");
  await first.context.close();
  await second.context.close();

  await page.getByRole("button", { name: "Stop", exact: true }).click();
  await expect(page.getByRole("status").filter({ hasText: "Stopped." })).toBeVisible();
  await expect(page.getByText(/^Stopped · Popover/)).toBeVisible();

  // Stopped, its display can change, but its questions stay: they have answers.
  await page.getByRole("link", { name: "Edit" }).click();
  await expect(page.getByText("This survey has responses, so its questions stay")).toBeVisible();
  await expect(page.getByLabel("Question 1", { exact: true })).toBeDisabled();
  await expect(page.getByRole("checkbox", { name: "Keep partial responses" })).toBeEnabled();
  await page.getByLabel("Description", { exact: true }).fill("Asked after the order is placed");
  await page.getByRole("button", { name: "Save changes" }).click();
  await expect(page.getByText("Asked after the order is placed")).toBeVisible();

  await tab(page, "Surveys").click();
  const row = page.getByRole("row", { name: /After checkout/ });
  await expect(row.getByRole("cell")).toHaveText(["Popover", "Stopped", "2", /\d/]);

  // A new visitor after the stop: posthog-js's config lists no survey, and none is drawn.
  const third = await visitor(browser);
  const config = third.shop.waitForResponse((response) =>
    new URL(response.url()).pathname.endsWith(`/array/${token}/config`),
  );
  await third.shop.goto(shopUrl);
  const { surveys } = (await (await config).json()) as { surveys?: unknown };
  expect(surveys).toBeDefined();
  expect(JSON.stringify(surveys)).not.toContain(surveyId);
  const listed = await page.request.get(`/api/surveys/?token=${token}`);
  expect(await listed.text()).not.toContain(surveyId);
  await expect(third.shop.getByRole("heading", { name: "Example shop" })).toBeVisible();
  await third.shop.waitForTimeout(3_000); // the first visitor's popover showed well within this
  await expect(third.shop.locator(`.PostHogSurvey-${surveyId}`)).toHaveCount(0);
  await third.context.close();
});
