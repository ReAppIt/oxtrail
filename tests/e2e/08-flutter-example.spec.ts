import { execFileSync, spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { type Page, expect } from "@playwright/test";

import { createProject, signIn, waitForEvent, test } from "./admin.ts";

test.skip(!!spawnSync("flutter", ["--version"]).error, "needs Flutter on the PATH");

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

test("posthog_flutter and sentry_flutter: events, the identified person and the failed checkout show in the dashboard", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(300_000); // the first run fetches packages and compiles the test
  await signIn(page);
  const token = await createProject(page, "Flutter example");
  const dsn =
    (await page.getByRole("region", { name: "Sentry DSN" }).locator("code").textContent()) ?? "";

  const run = Date.now().toString(36);
  execFileSync("flutter", ["test", "test/shop_runner_test.dart"], {
    cwd: fileURLToPath(new URL("../../examples/flutter/", import.meta.url)),
    env: {
      ...process.env,
      OXTRAIL_HOST: baseURL,
      OXTRAIL_TOKEN: token,
      SENTRY_DSN: dsn.trim(),
      RUN_ID: run,
    },
    stdio: "pipe",
    timeout: 240_000,
  });
  const email = `flutter-${run}@example.com`;

  await page.getByRole("link", { name: "Events" }).click();
  await waitForEvent(page, "add_to_cart");
  await waitForEvent(page, "$identify");
  await expect(page.getByRole("row", { name: /add_to_cart/ })).toContainText(email);
  await page.getByRole("button", { name: "add_to_cart" }).click();
  await expect(page.getByText("posthog-flutter", { exact: true })).toBeVisible();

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

  // Under flutter_test posthog_flutter reads test_api's Chain.capture chain, Sentry the bare trace: two issues.
  for (const library of ["posthog-flutter", "sentry.dart"]) {
    await openPaymentIssue(page, library);
    await expect(page.getByRole("heading", { name: "PaymentFailure", exact: true })).toBeVisible();
    await expect(page.getByRole("list", { name: "PaymentFailure stack trace" })).toContainText(
      "Shop._chargeCard",
    );
  }
});
