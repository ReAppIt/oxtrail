import { execFile } from "node:child_process";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { type Page, expect } from "@playwright/test";

import { createProject, signIn, test } from "./admin.ts";
import { expectShop, tab, unreachableAtFirst } from "./mobile-shop.ts";

test.skip(process.platform !== "darwin", "posthog-ios runs on macOS: this runs in CI's macOS job");

/** Opens the Errors tab's issue of the failed checkout whose latest report came from `library`. */
async function openPaymentIssue(page: Page, library: string) {
  await tab(page, "Errors").click();
  const issue = page
    .getByRole("row")
    .filter({ hasText: "Payment provider unreachable" })
    .filter({ hasText: library });
  await expect(async () => {
    await page.reload();
    await expect(issue).toBeVisible({ timeout: 1_000 });
  }).toPass({ timeout: 30_000 });
  await expect(issue.getByRole("cell").first()).toHaveText("1");
  await expect(issue.getByRole("cell").nth(1)).toHaveText("1");
  await issue.getByRole("link").click();
}

test("posthog-ios and sentry-cocoa: the shop's events, person, group, screens, logs and the failed checkout show in the dashboard", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(600_000); // the first `swift run` builds the package
  await signIn(page);
  const token = await createProject(page, "iOS example");
  const dsn =
    (await page.getByRole("region", { name: "Sentry DSN" }).locator("code").textContent()) ?? "";

  const run = Date.now().toString(36);
  const oxtrail = await unreachableAtFirst(baseURL ?? "");
  try {
    await promisify(execFile)("swift", ["run", "--package-path", ".", "shop-runner"], {
      cwd: fileURLToPath(new URL("../../examples/ios/", import.meta.url)),
      env: {
        ...process.env,
        OXTRAIL_HOST: oxtrail.url,
        OXTRAIL_TOKEN: token,
        SENTRY_DSN: dsn.trim(),
        RUN_ID: run,
        OXTRAIL_DELIVERED: oxtrail.delivered,
      },
      maxBuffer: 64 * 1024 * 1024,
      timeout: 540_000,
    });
  } finally {
    await oxtrail.close();
  }
  expect(oxtrail.refused()).toBeGreaterThan(0);

  await expectShop(page, {
    platform: "ios",
    run,
    email: `ios-${run}@example.com`,
    lib: "posthog-ios",
    // shop-runner is posthog-ios built for macOS.
    os: "macOS",
    deviceProperties: [
      "$lib_version",
      "$os_version",
      "$device_model",
      "$device_type",
      "$locale",
      "$timezone",
    ],
    sendsNull: false,
    screens: { Cart: 1 },
    service: "ios-shop",
    upAt: oxtrail.upAt(),
  });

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
