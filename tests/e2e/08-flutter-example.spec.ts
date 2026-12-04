import { execFile, spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { type Page, expect } from "@playwright/test";

import { createProject, signIn, test } from "./admin.ts";
import { expectFlagsReachApp } from "./flags.ts";
import { expectShop, tab, unreachableAtFirst } from "./mobile-shop.ts";

test.skip(!!spawnSync("flutter", ["--version"]).error, "needs Flutter on the PATH");

const example = fileURLToPath(new URL("../../examples/flutter/", import.meta.url));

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

test("posthog_flutter and sentry_flutter: the shop's events, person, group, screens and the failed checkout show in the dashboard", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(420_000); // the first run fetches packages and compiles the test
  await signIn(page);
  const token = await createProject(page, "Flutter example");
  const dsn =
    (await page.getByRole("region", { name: "Sentry DSN" }).locator("code").textContent()) ?? "";

  const run = Date.now().toString(36);
  const oxtrail = await unreachableAtFirst(baseURL ?? "", { logs: false });
  try {
    await promisify(execFile)("flutter", ["test", "test/shop_runner_test.dart"], {
      cwd: example,
      env: {
        ...process.env,
        OXTRAIL_HOST: oxtrail.url,
        OXTRAIL_TOKEN: token,
        SENTRY_DSN: dsn.trim(),
        RUN_ID: run,
        OXTRAIL_DELIVERED: oxtrail.delivered,
      },
      maxBuffer: 64 * 1024 * 1024,
      timeout: 360_000,
    });
  } finally {
    await oxtrail.close();
  }
  expect(oxtrail.refused()).toBeGreaterThan(0);

  // posthog_flutter's Dart client, which flutter test runs, says Linux and sends no logs.
  await expectShop(page, {
    platform: "flutter",
    run,
    email: `flutter-${run}@example.com`,
    lib: "posthog-flutter",
    os: "Linux",
    deviceProperties: [
      "$lib_version",
      "$os_version",
      "$device_type",
      "$screen_width",
      "$screen_height",
      "$locale",
      "$timezone",
    ],
    sendsNull: false,
    screens: { Cart: 1 },
    late: oxtrail.late(),
  });

  // Under flutter_test posthog_flutter reads test_api's Chain.capture chain, Sentry the bare trace: two issues.
  for (const library of ["posthog-flutter", "sentry.dart"]) {
    await openPaymentIssue(page, library);
    await expect(page.getByRole("heading", { name: "PaymentFailure", exact: true })).toBeVisible();
    await expect(page.getByRole("list", { name: "PaymentFailure stack trace" })).toContainText(
      "Shop._chargeCard",
    );
  }
});

test("posthog_flutter: flags made in the portal reach the app, and one turned off there goes off", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(420_000); // two flutter test runs, the first compiling when the shop's run didn't
  await signIn(page);
  await expectFlagsReachApp(page, baseURL ?? "", {
    name: "Flutter",
    property: "plan",
    value: "pro",
    run: async (env) => {
      await promisify(execFile)("flutter", ["test", "test/flags_runner_test.dart"], {
        cwd: example,
        env: { ...process.env, ...env },
        maxBuffer: 64 * 1024 * 1024,
        timeout: 180_000,
      });
    },
  });
});
