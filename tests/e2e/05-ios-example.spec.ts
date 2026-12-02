import { execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { type Page, expect } from "@playwright/test";

import { createProject, signIn, waitForEvent, waitForLog, test } from "./admin.ts";

test.skip(process.platform !== "darwin", "posthog-ios runs on macOS: this runs in CI's macOS job");

/** Opens the Errors tab's issue of the failed checkout whose latest report came from `library`. */
async function openPaymentIssue(page: Page, library: string) {
  await page
    .getByRole("navigation", { name: "Project" })
    .getByRole("link", { name: "Errors" })
    .click();
  const issue = page
    .getByRole("row")
    .filter({ hasText: "Payment provider unreachable" })
    .filter({ hasText: library });
  await expect(async () => {
    await page.reload();
    await expect(issue).toBeVisible({ timeout: 1_000 });
  }).toPass({ timeout: 30_000 });
  await expect(issue.getByRole("cell").first()).toHaveText("1");
  await issue.getByRole("link").click();
}

test("posthog-ios and sentry-cocoa: events, the identified person, a log and the failed checkout show in the dashboard", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(600_000); // the first `swift run` builds the package
  await signIn(page);
  const token = await createProject(page, "iOS example");
  const dsn =
    (await page.getByRole("region", { name: "Sentry DSN" }).locator("code").textContent()) ?? "";

  const run = Date.now().toString(36);
  execFileSync("swift", ["run", "--package-path", ".", "shop-runner"], {
    cwd: fileURLToPath(new URL("../../examples/ios/", import.meta.url)),
    env: {
      ...process.env,
      OXTRAIL_HOST: baseURL,
      OXTRAIL_TOKEN: token,
      SENTRY_DSN: dsn.trim(),
      RUN_ID: run,
    },
    stdio: "pipe",
    timeout: 540_000,
  });
  const email = `ios-${run}@example.com`;

  await page.getByRole("link", { name: "Events" }).click();
  await waitForEvent(page, "add_to_cart");
  await waitForEvent(page, "$identify");
  // add_to_cart came before identify, anonymously, and now belongs to the person.
  await expect(page.getByRole("row", { name: /add_to_cart/ })).toContainText(email);
  await page.getByRole("button", { name: "add_to_cart" }).click();
  await expect(page.getByText("$lib", { exact: true })).toBeVisible();
  await expect(page.getByText("posthog-ios", { exact: true })).toBeVisible();

  await page.getByRole("link", { name: email }).first().click();
  await expect(page.getByRole("heading", { name: email })).toBeVisible();
  await expect(page.getByText("Identified")).toBeVisible();
  // Sentry's user is PostHog's distinct ID: both reports of the failure are this person's.
  await expect(async () => {
    await page.reload();
    await expect(page.getByRole("button", { name: "$exception", exact: true })).toHaveCount(2, {
      timeout: 1_000,
    });
  }).toPass({ timeout: 30_000 });

  await waitForLog(page, "Added to cart", "ios-shop");

  // sentry-cocoa types the error by its domain and sends no exception frames; posthog-ios sends the call stack: two issues.
  await openPaymentIssue(page, "posthog-ios");
  await expect(page.getByRole("heading", { name: "PaymentError", exact: true })).toBeVisible();
  await expect(page.getByRole("list", { name: "PaymentError stack trace" })).toContainText(
    "checkOut",
  );
  await openPaymentIssue(page, "sentry.cocoa");
  await expect(
    page.getByRole("heading", { name: "ShopFeatures.PaymentError", exact: true }),
  ).toBeVisible();
});
