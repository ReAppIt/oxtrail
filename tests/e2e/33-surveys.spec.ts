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
  // Edit again starts from what was just saved, not from the form the router kept.
  await page.getByRole("link", { name: "Edit" }).click();
  await expect(page.getByLabel("Description", { exact: true })).toHaveValue(
    "Asked after the order is placed",
  );
  await page.getByRole("link", { name: "Cancel" }).click();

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

  // Resumed, it runs again: a new visitor gets it.
  await row.getByRole("link", { name: "After checkout" }).click();
  await page.getByRole("button", { name: "Resume" }).click();
  await expect(
    page.getByRole("status").filter({ hasText: "Resumed: it runs again." }),
  ).toBeVisible();
  await expect(page.getByText(/^Running · Popover/)).toBeVisible();
  const fourth = await visitor(browser);
  await fourth.shop.goto(shopUrl);
  await expect(
    fourth.shop.locator(`.PostHogSurvey-${surveyId}`).getByText("How was your visit?"),
  ).toBeVisible({ timeout: 20_000 });
  await fourth.context.close();
});

/** The project's number in the page's address. */
function projectOf(page: Page) {
  return /\/project\/(\d+)\//.exec(page.url())?.[1] ?? "";
}

test("surveys: a widget launched with the offer to turn surveys on, answered in its tab, stopped and archived, unarchived, deleted", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(180_000);
  const browser = page.context().browser()!;
  await signIn(page);
  const token = await createProject(page, "Survey widget");
  const shopUrl = `http://127.0.0.1:5174/?host=${encodeURIComponent(baseURL ?? "")}&token=${token}`;
  await expect(page.getByRole("checkbox", { name: "Show surveys in your apps" })).not.toBeChecked();

  await tab(page, "Surveys").click();
  await page.getByRole("link", { name: "New survey" }).click();
  await page.getByLabel("Name", { exact: true }).fill("Feedback tab");
  await page.getByLabel("Type", { exact: true }).selectOption("widget");
  await page.getByLabel("Tab label").fill("Tell us");
  await page.getByLabel("Question 1", { exact: true }).fill("What brought you here?");
  await page.getByRole("button", { name: "Create survey" }).click();
  await expect(page.getByText(/^Draft · Feedback button \(widget\)/)).toBeVisible();
  const surveyId = page.url().match(/\/surveys\/([0-9a-f-]{36})/)?.[1] ?? "";

  // Surveys are off for this project: the launch offers to turn them on.
  await page.getByRole("button", { name: "Launch" }).click();
  const launch = page.getByRole("group", { name: "Launch this survey?" });
  await expect(launch).toContainText("Surveys are off for this project");
  await launch.getByRole("button", { name: "Turn surveys on and launch" }).click();
  await expect(
    page.getByRole("status").filter({ hasText: "Surveys are on and the survey is launched." }),
  ).toBeVisible();
  await expect(page.getByText(/^Running · Feedback button \(widget\)/)).toBeVisible();

  // posthog-js draws the widget as a tab with its label; the survey opens from it.
  const shopper = await visitor(browser);
  await shopper.shop.goto(shopUrl);
  await shopper.shop.getByRole("button", { name: "Tell us" }).click({ timeout: 20_000 });
  const form = shopper.shop.locator(`.PostHogSurvey-${surveyId}`);
  await form.getByRole("textbox").fill("Your mugs");
  await form.getByRole("button", { name: "Submit" }).click();
  await expect(form.getByRole("textbox")).toBeHidden();

  // The visitor's page stays open until its events are counted: posthog-js sends them in batches.
  await untilShown(page, async () => {
    await expect(total(page, "Sent")).toContainText("1 person", { timeout: 1_000 });
  });
  await shopper.context.close();
  await expect(
    page.getByRole("list", { name: "Answers to question 1, newest first" }),
  ).toContainText("Your mugs");

  // Stop and archive: it stops first, so unarchived it reads as stopped.
  await page.getByRole("button", { name: "Stop and archive" }).click();
  await expect(page.getByRole("status").filter({ hasText: "Stopped and archived." })).toBeVisible();
  await expect(page.getByText(/^Archived · Feedback button \(widget\)/)).toBeVisible();
  await expect(page.getByRole("link", { name: "Edit" })).toHaveCount(0);
  await tab(page, "Surveys").click();
  await expect(page.getByText("Only archived surveys")).toBeVisible();
  await page.getByLabel("Status").selectOption("archived");
  await expect(page.getByRole("row", { name: /Feedback tab/ }).getByRole("cell")).toHaveText([
    "Feedback button (widget)",
    "Archived",
    "1",
    /\d/,
  ]);
  await page.getByRole("link", { name: "Feedback tab" }).click();
  await page.getByRole("button", { name: "Unarchive" }).click();
  await expect(page.getByRole("status").filter({ hasText: /^Unarchived\.$/ })).toBeVisible();
  await expect(page.getByText(/^Stopped · Feedback button \(widget\)/)).toBeVisible();
  await page.getByRole("button", { name: "Archive", exact: true }).click();
  await expect(page.getByRole("status").filter({ hasText: /^Archived\.$/ })).toBeVisible();
  await expect(page.getByText(/^Archived · /)).toBeVisible();

  // The delete confirmation says what goes with the survey.
  await page.getByRole("button", { name: "Delete" }).click();
  const remove = page.getByRole("group", { name: "Delete this survey?" });
  await expect(remove).toContainText(
    "Its 1 response is deleted with it: its results can't be shown again.",
  );
  await remove.getByRole("button", { name: "Yes, delete the survey and its responses" }).click();
  await expect(page).toHaveURL(/\/surveys$/);
  await expect(page.getByText("No surveys yet")).toBeVisible();
  const gone = await page.request.get(`/api/projects/${projectOf(page)}/surveys/${surveyId}/`);
  expect(gone.status()).toBe(404);
});

/** Sends `survey sent` events of `surveyId` as posthog-js would, one submission each, stamped now. */
async function sendResponses(
  page: Page,
  token: string,
  surveyId: string,
  responses: Record<string, string | string[]>[],
) {
  const batch = responses.map((answers, at) => ({
    event: "survey sent",
    distinct_id: `seeded-${at + 1}`,
    // After the launch, oldest first, so the visitors' later answers are the newest.
    timestamp: new Date(Date.now() + at * 10).toISOString(),
    properties: {
      $survey_id: surveyId,
      $survey_submission_id: `seeded-${surveyId}-${at + 1}`,
      $survey_completed: true,
      ...Object.fromEntries(
        Object.entries(answers).map(([id, answer]) => [`$survey_response_${id}`, answer]),
      ),
    },
  }));
  const sent = await page.request.post("/batch/", { data: { api_key: token, batch } });
  expect(sent.ok()).toBe(true);
}

test("surveys: choices with typed answers, an NPS split, a refusal at its question, pages of responses, an archived response and who answered", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(240_000);
  const browser = page.context().browser()!;
  await signIn(page);
  const token = await createProject(page, "Survey answers");
  const shopUrl = `http://127.0.0.1:5174/?host=${encodeURIComponent(baseURL ?? "")}&token=${token}`;
  await page.getByRole("checkbox", { name: "Show surveys in your apps" }).click();
  await expect(page.getByRole("status").filter({ hasText: "Saved." })).toBeVisible();
  const project = projectOf(page);

  await tab(page, "Surveys").click();
  await page.getByRole("link", { name: "New survey" }).click();
  await page.getByLabel("Name", { exact: true }).fill("Choices and scores");
  await page.getByLabel("Type of question 1").selectOption("single_choice");
  await page.getByLabel("Question 1", { exact: true }).fill("Where did you hear of us?");
  await page.getByLabel("Choice 1 of question 1").fill("Search");
  await page.getByLabel("Choice 2 of question 1").fill("A friend");
  await page
    .getByRole("checkbox", {
      name: "Add a last choice where people type their own answer of question 1",
    })
    .click();
  await page.getByRole("button", { name: "Add question" }).click();
  await page.getByLabel("Type of question 2").selectOption("multiple_choice");
  await page.getByLabel("Question 2", { exact: true }).fill("What do you <script>use</script>?");
  await page.getByLabel("Choice 1 of question 2").fill("Web");
  await page.getByLabel("Choice 2 of question 2").fill("App");
  await page
    .getByRole("checkbox", {
      name: "Add a last choice where people type their own answer of question 2",
    })
    .click();
  await page.getByRole("button", { name: "Add question" }).click();
  await page.getByLabel("Type of question 3").selectOption("rating");
  await page.getByLabel("Question 3", { exact: true }).fill("How likely are you to recommend us?");
  await page.getByLabel("Scale of question 3").selectOption("10");
  await page.getByRole("button", { name: "Add question" }).click();
  await page.getByLabel("Question 4", { exact: true }).fill("Anything else?");

  // The server names the second question (attr questions.1): its refusal shows there.
  await page.getByRole("button", { name: "Create survey" }).click();
  const refusal = "Question 2: question: the tag <script> isn't allowed.";
  await expect(page.getByRole("alert").filter({ hasText: refusal })).toBeFocused();
  await expect(page.getByRole("group", { name: /^Question 2/ })).toHaveAccessibleDescription(
    refusal,
  );
  await expect(page.getByRole("group", { name: /^Question 1/ })).not.toHaveAccessibleDescription(
    refusal,
  );
  await page.getByLabel("Question 2", { exact: true }).fill("What do you use?");
  await page.getByRole("button", { name: "Create survey" }).click();
  await expect(page.getByText(/^Draft · Popover/)).toBeVisible();
  const surveyId = page.url().match(/\/surveys\/([0-9a-f-]{36})/)?.[1] ?? "";
  await page.getByRole("button", { name: "Launch" }).click();
  await page.getByRole("button", { name: "Yes, launch" }).click();
  await expect(page.getByText(/^Running · Popover/)).toBeVisible();

  // Ten responses sent as posthog-js sends them, before the two visitors answer.
  const survey = (await (
    await page.request.get(`/api/projects/${project}/surveys/${surveyId}/`)
  ).json()) as { questions: { id: string }[] };
  const [where, uses, likely, anything] = survey.questions.map((question) => question.id);
  const scores = [0, 6, 7, 8, 10, 10, 9, 6, 7, 10];
  await sendResponses(
    page,
    token,
    surveyId,
    scores.map((score, at) => ({
      [where]: [`Radio ad ${at + 1}`, "Search", "A friend"][(at + 1) % 3],
      [uses]: ["App"],
      [likely]: String(score),
      [anything]: `Seeded answer ${at + 1}`,
    })),
  );

  // A signed-in visitor types in both open choices; a second one picks fixed ones.
  const email = `surveys-${Date.now().toString(36)}@example.com`;
  const first = await visitor(browser);
  await first.shop.goto(shopUrl);
  await first.shop.getByLabel("Email").fill(email);
  await first.shop.getByRole("button", { name: "Sign in" }).click();
  await expect(first.shop.getByText(`Signed in as ${email}.`)).toBeVisible();
  const popover = first.shop.locator(`.PostHogSurvey-${surveyId}`);
  await expect(popover.getByText("Where did you hear of us?")).toBeVisible({ timeout: 20_000 });
  await popover.getByRole("textbox", { name: "Other - please specify" }).click();
  await popover.getByRole("textbox", { name: "Other - please specify" }).fill("A podcast");
  await popover.getByRole("button", { name: "Submit" }).click();
  await popover.getByRole("checkbox", { name: "Web" }).check();
  await popover.getByRole("textbox", { name: "Other - please specify" }).click();
  await popover.getByRole("textbox", { name: "Other - please specify" }).fill("A watch app");
  await popover.getByRole("button", { name: "Submit" }).click();
  await popover.getByRole("button", { name: "Rate 9" }).click();
  await popover.getByRole("button", { name: "Submit" }).click();
  await popover.getByRole("textbox").fill("Lovely mugs");
  await popover.getByRole("button", { name: "Submit" }).click();
  await expect(popover.getByRole("textbox")).toBeHidden();

  const second = await visitor(browser);
  await second.shop.goto(shopUrl);
  const again = second.shop.locator(`.PostHogSurvey-${surveyId}`);
  await expect(again.getByText("Where did you hear of us?")).toBeVisible({ timeout: 20_000 });
  await again.getByRole("radio", { name: "Search" }).check();
  await again.getByRole("button", { name: "Submit" }).click();
  await again.getByRole("checkbox", { name: "App" }).check();
  await again.getByRole("button", { name: "Submit" }).click();
  await again.getByRole("button", { name: "Rate 3" }).click();
  await again.getByRole("button", { name: "Submit" }).click();
  await again.getByRole("textbox").fill("Too slow");
  await again.getByRole("button", { name: "Submit" }).click();
  await expect(again.getByRole("textbox")).toBeHidden();

  await untilShown(page, async () => {
    await expect(total(page, "Sent")).toContainText("12 in all", { timeout: 1_000 });
  });
  await first.context.close();
  await second.context.close();

  // Fixed choices as bars; what was typed in "Other" listed, the fixed choices left out.
  const heard = page.getByRole("region", { name: "Answers to question 1" });
  await expect(heard.getByRole("row", { name: /^Search / }).getByRole("cell")).toHaveText([
    "",
    "5",
    "41.7%",
  ]);
  await expect(
    heard.getByRole("row", { name: /^Other \(typed answers\)/ }).getByRole("cell"),
  ).toHaveText(["", "4", "33.3%"]);
  const typed = page.getByRole("list", { name: "Typed answers to question 1, newest first" });
  await expect(typed.getByRole("listitem")).toHaveCount(4);
  await expect(typed.getByRole("listitem").first()).toContainText("A podcast");
  await expect(typed.getByRole("listitem").first()).toContainText(email);
  await expect(typed).not.toContainText("Search");
  const typedUses = page.getByRole("list", { name: "Typed answers to question 2, newest first" });
  await expect(typedUses.getByRole("listitem")).toHaveCount(1);
  await expect(typedUses).toContainText("A watch app");

  // NPS: 0 to 6 detract, 7 and 8 are passive, 9 and 10 promote.
  const split = page.getByRole("region", { name: "Answers to question 3" }).locator("..");
  await expect(split.getByRole("definition")).toHaveText(["4", "3", "5"]);

  // Pages: an open question's answers five at a time, every response ten at a time.
  const anything_ = page.getByRole("list", { name: "Answers to question 4, newest first" });
  await expect(anything_.getByRole("listitem")).toHaveCount(5);
  await page.getByRole("button", { name: "Load more answers to question 4" }).click();
  await expect(anything_.getByRole("listitem")).toHaveCount(10);
  await page.getByRole("button", { name: "Load more answers to question 4" }).click();
  await expect(anything_.getByRole("listitem")).toHaveCount(12);
  await expect(page.getByRole("button", { name: "Load more answers to question 4" })).toHaveCount(
    0,
  );
  const responses = page.getByRole("list", { name: "Responses, newest first" });
  await expect(responses.getByRole("listitem")).toHaveCount(10);
  await page.getByRole("button", { name: "Load more responses" }).click();
  await expect(responses.getByRole("listitem")).toHaveCount(12);
  await expect(
    page.getByRole("status").filter({ hasText: "2 more responses shown." }),
  ).toBeVisible();
  await expect(page.getByRole("button", { name: "Load more responses" })).toHaveCount(0);

  // A response names its person, who is linked to their page.
  const theirs = responses.getByRole("listitem").filter({ hasText: "Lovely mugs" });
  await theirs.getByRole("link", { name: email }).click();
  await expect(page.getByRole("heading", { name: email })).toBeVisible();
  await page.goBack();

  // Archived, a response is marked; hidden, it leaves the totals and the lists.
  const archiveIt = page.getByRole("button", { name: `Archive the response from ${email}` });
  await archiveIt.click();
  await expect(
    page.getByRole("status").filter({ hasText: `The response from ${email} is archived.` }),
  ).toBeVisible();
  await expect(
    responses
      .getByRole("listitem")
      .filter({ hasText: "Lovely mugs" })
      .getByText("Archived", { exact: true }),
  ).toBeVisible();
  await expect(total(page, "Sent")).toContainText("12 in all");
  await page.getByRole("switch", { name: "Hide archived responses" }).click();
  await expect(page).toHaveURL(/archived=hidden/);
  await expect(total(page, "Sent")).toContainText("11 in all");
  await expect(page.getByRole("list", { name: "Responses, newest first" })).not.toContainText(
    email,
  );
  await expect(
    page.getByRole("list", { name: "Answers to question 4, newest first" }),
  ).not.toContainText("Lovely mugs");
  await page.reload();
  await expect(page.getByRole("switch", { name: "Hide archived responses" })).toBeChecked();
  await expect(total(page, "Sent")).toContainText("11 in all");
  await page.getByRole("switch", { name: "Hide archived responses" }).click();
  await expect(total(page, "Sent")).toContainText("12 in all");
  await page.getByRole("button", { name: `Unarchive the response from ${email}` }).click();
  await expect(
    page
      .getByRole("status")
      .filter({ hasText: `The response from ${email} is no longer archived.` }),
  ).toBeVisible();

  // Survey answers are named by their question wherever a property is picked or shown.
  const label = "Where did you hear of us? (survey: Choices and scores)";
  await page.goto(`/project/${project}/insights/trends`);
  await page.getByLabel("Break down by").selectOption({ label });
  await expect(page.getByText(`, by ${label}`)).toBeVisible();
  await tab(page, "Events").click();
  await page.getByRole("button", { name: "survey sent", exact: true }).first().click();
  await expect(page.getByRole("term").filter({ hasText: label })).toContainText(
    `$survey_response_${where}`,
  );
});

test("surveys: a busy server, a refused range and a launch past the running surveys' bound are said where they happen", async ({
  page,
}) => {
  test.setTimeout(120_000);
  await signIn(page);
  await createProject(page, "Survey bounds");
  await page.getByRole("checkbox", { name: "Show surveys in your apps" }).click();
  await expect(page.getByRole("status").filter({ hasText: "Saved." })).toBeVisible();
  const project = projectOf(page);

  // Sixteen running surveys of about 62 KB each, as stored: a seventeenth passes 1 MiB.
  const ids: string[] = [];
  for (let at = 0; at < 17; at += 1) {
    const created = await page.request.post(`/api/projects/${project}/surveys/`, {
      data: {
        name: `Long survey ${at + 1}`,
        type: "popover",
        questions: Array.from({ length: 13 }, (_, number) => ({
          type: "open",
          question: `${number + 1} ${"Tell us more. ".repeat(335)}`,
        })),
      },
    });
    expect(created.ok()).toBe(true);
    ids.push(((await created.json()) as { id: string }).id);
  }
  for (const id of ids.slice(0, 16)) {
    const launched = await page.request.post(`/api/projects/${project}/surveys/${id}/launch/`, {
      data: {},
    });
    expect(launched.ok()).toBe(true);
  }

  // The launch's refusal shows at the button that asked, and the survey stays a draft.
  await page.goto(`/project/${project}/surveys/${ids[16]}`);
  await page.getByRole("button", { name: "Launch" }).click();
  const launch = page.getByRole("group", { name: "Launch this survey?" });
  await launch.getByRole("button", { name: "Yes, launch" }).click();
  const bound = /^A project's running surveys are served in at most 1048576 bytes/;
  await expect(launch.getByRole("alert")).toHaveText(bound);
  await expect(launch.getByRole("button", { name: "Yes, launch" })).toHaveAccessibleDescription(
    bound,
  );
  await expect(page.getByText(/^Draft · Popover/)).toBeVisible();

  // A results request the server is too busy for says so, and Try again reads it.
  const stats = (url: URL) => url.pathname === `/api/projects/${project}/surveys/${ids[0]}/stats/`;
  await page.route(stats, (route) =>
    route.fulfill({
      status: 429,
      contentType: "application/json",
      body: JSON.stringify({
        type: "throttled_error",
        code: "throttled",
        detail: "Too many queries are running right now — please try again in a moment.",
        attr: null,
      }),
    }),
  );
  await page.goto(`/project/${project}/surveys/${ids[0]}`);
  const busy = page
    .getByRole("alert")
    .filter({ hasText: "Oxtrail is busy answering other requests" });
  await expect(busy).toBeVisible();
  await page.unroute(stats);
  await busy.getByRole("button", { name: "Try again" }).click();
  await expect(total(page, "Sent")).toContainText("0 in all");

  // A refused read shows the server's sentence, with its advice.
  const advice =
    "This range's survey responses hold more than 64 MiB, the most one request reads; ask for a shorter one with date_from and date_to.";
  await page.route(stats, (route) =>
    route.fulfill({
      status: 400,
      contentType: "application/json",
      body: JSON.stringify({
        type: "validation_error",
        code: "invalid_input",
        detail: advice,
        attr: null,
      }),
    }),
  );
  await page.getByLabel("Date range").selectOption("-90d");
  await expect(page.getByRole("alert").filter({ hasText: advice })).toBeVisible();
  await expect(page.getByRole("button", { name: "Try again" })).toHaveCount(0);
  await page.unroute(stats);
});
