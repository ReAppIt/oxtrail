import { type Page, expect } from "@playwright/test";

import { admin, createProject, signIn, test } from "./admin.ts";

function tab(page: Page, name: string) {
  return page.getByRole("navigation", { name: "Project", exact: true }).getByRole("link", { name });
}

/** Reloads `page` until `check` passes: the writer stores events in batches. */
async function eventually(page: Page, check: () => Promise<void>) {
  await expect(async () => {
    await page.reload();
    await check();
  }).toPass({ timeout: 30_000 });
}

test("error issues: assign, resolve until the next release, reopen from a newer one, merge and split", async ({
  page,
  context,
  baseURL,
}) => {
  test.setTimeout(120_000);
  await signIn(page);
  const token = await createProject(page, "Issue management");
  const projectId = /\/project\/(\d+)\//.exec(page.url())?.[1] ?? "";
  expect(projectId).toMatch(/^\d+$/);
  const dsn =
    (
      await page.getByRole("region", { name: "Sentry DSN" }).locator("code").textContent()
    )?.trim() ?? "";
  const release = async (version: string) => {
    const created = await page.request.post(`/api/projects/${projectId}/error_tracking/releases/`, {
      data: { project: "examples-react", version },
    });
    expect(created.status()).toBe(201);
  };
  await release("1.0.0");

  // examples/react at ?version= tags posthog-js's and Sentry's reports with that release.
  const shop = await context.newPage();
  await shop.addInitScript(() => {
    Object.defineProperty(navigator, "webdriver", { get: () => false });
    Object.defineProperty(navigator, "userAgentData", { get: () => undefined });
  });
  const open = (version: string) =>
    shop.goto(
      `http://127.0.0.1:5174/?host=${encodeURIComponent(baseURL ?? "")}&token=${token}&dsn=${encodeURIComponent(dsn)}&version=${version}`,
    );
  await open("1.0.0");
  await shop.getByRole("button", { name: "Check out" }).click();
  await expect(shop.getByRole("alert")).toHaveText("The payment failed: it was reported.");
  await shop.getByRole("button", { name: "Apply coupon" }).click();
  await expect(shop.getByRole("status")).toHaveText(
    "The coupon could not be checked: it was reported.",
  );

  await tab(page, "Errors").click();
  const payment = page.getByRole("row", { name: /Payment provider unreachable/ });
  const coupon = page.getByRole("row", { name: /Coupon service unreachable/ });
  await eventually(page, async () => {
    await expect(payment.getByRole("cell").first()).toHaveText("2", { timeout: 1_000 });
    await expect(coupon.getByRole("cell").first()).toHaveText("1", { timeout: 1_000 });
  });

  // Assign. The list has an "Assignee" filter too, so wait for the issue's page first.
  await payment.getByRole("link").click();
  await expect(page.getByRole("region", { name: "Fingerprints" })).toBeVisible();
  const assignee = page.getByLabel("Assignee");
  const assigned = page.waitForResponse((response) => response.url().endsWith("/assign/"));
  await assignee.selectOption({ label: admin.name });
  expect((await assigned).ok()).toBe(true);
  await page.reload();
  await expect(assignee.locator("option:checked")).toHaveText(admin.name);

  // Resolve until the next release: an occurrence from the same release leaves it resolved.
  await page.getByRole("button", { name: "Resolve until next release" }).click();
  const waiting = page.getByText(
    "Resolved until the next release: an occurrence from a newer release reopens it",
  );
  await expect(waiting).toBeVisible();
  // Sentry drops a repeat of its last event, so the second checkout comes from a new page load.
  await open("1.0.0");
  await shop.getByRole("button", { name: "Check out" }).click();
  const occurrences = page.locator("dl > div").filter({ hasText: "Occurrences" }).locator("dd");
  await eventually(page, async () => {
    await expect(occurrences).toHaveText("4", { timeout: 1_000 });
  });
  await expect(waiting).toBeVisible();

  // An occurrence from a newer release reopens it.
  await release("1.1.0");
  await open("1.1.0");
  await shop.getByRole("button", { name: "Check out" }).click();
  await eventually(page, async () => {
    await expect(page.getByText(/^Active( · |$)/)).toBeVisible({ timeout: 1_000 });
    await expect(occurrences).toHaveText("6", { timeout: 1_000 });
  });
  await expect(page.getByText("examples-react 1.1.0")).toBeVisible();

  // Merge the coupon's issue into the payment's: the first one selected.
  await tab(page, "Errors").click();
  await page.getByRole("checkbox", { name: /Payment provider unreachable/ }).check();
  await page.getByRole("checkbox", { name: /Coupon service unreachable/ }).check();
  await page.getByRole("button", { name: "Merge 2 issues" }).click();
  await expect(coupon).toHaveCount(0);
  await expect(payment.getByRole("cell").first()).toHaveText("7");
  await expect(payment.getByRole("cell").nth(2)).toHaveText(admin.name);

  // Split the coupon's fingerprint off again: a new issue with its occurrence.
  await payment.getByRole("link").click();
  const fingerprints = page.getByRole("region", { name: "Fingerprints" }).getByRole("listitem");
  await expect(fingerprints).toHaveCount(2);
  await fingerprints
    .nth(1)
    .getByRole("button", { name: /^Split off/ })
    .click();
  await expect(fingerprints).toHaveCount(1);
  await tab(page, "Errors").click();
  const split = page.getByRole("row", { name: /Untitled issue/ });
  await expect(split.getByRole("cell").first()).toHaveText("1");
  await expect(payment.getByRole("cell").first()).toHaveText("6");

  await shop.close();
});
