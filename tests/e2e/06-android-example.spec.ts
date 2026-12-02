import { execFileSync } from "node:child_process";
import { existsSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { type Page, expect } from "@playwright/test";

import { createProject, signIn, waitForEvent, waitForLog, test } from "./admin.ts";

const project = fileURLToPath(new URL("../../examples/android/", import.meta.url));

test.skip(
  !process.env.ANDROID_HOME && !existsSync(`${project}local.properties`),
  "needs the Android SDK: set ANDROID_HOME",
);

function tab(page: Page, name: string) {
  return page.getByRole("navigation", { name: "Project" }).getByRole("link", { name });
}

test("posthog-android and Sentry's Android SDK: events, the person, a log and one error issue show in the dashboard", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(900_000); // the first run downloads Gradle, the SDK's dependencies and Robolectric's Android
  await signIn(page);
  const token = await createProject(page, "Android example");
  const dsn =
    (await page.getByRole("region", { name: "Sentry DSN" }).locator("code").textContent()) ?? "";

  const run = Date.now().toString(36);
  const gradlew = process.platform === "win32" ? "gradlew.bat" : "./gradlew";
  execFileSync(
    gradlew,
    ["--quiet", ":app:testDebugUnitTest", "--tests", "com.oxtrail.shop.ShopRunner"],
    {
      cwd: project,
      env: {
        ...process.env,
        OXTRAIL_HOST: baseURL,
        OXTRAIL_TOKEN: token,
        SENTRY_DSN: dsn.trim(),
        RUN_ID: run,
      },
      stdio: "pipe",
      timeout: 840_000,
    },
  );
  const email = `android-${run}@example.com`;

  await tab(page, "Events").click();
  await waitForEvent(page, "add_to_cart");
  await waitForEvent(page, "$identify");
  await expect(page.getByRole("row", { name: /add_to_cart/ })).toContainText(email);
  await page.getByRole("button", { name: "add_to_cart" }).click();
  await expect(page.getByText("posthog-android", { exact: true })).toBeVisible();
  await expect(page.getByText("Android", { exact: true }).first()).toBeVisible();

  await page.getByRole("link", { name: email }).first().click();
  await expect(page.getByRole("heading", { name: email })).toBeVisible();
  await expect(page.getByText("Identified")).toBeVisible();

  await waitForLog(page, "Added to cart", "android-shop");

  // Both SDKs send the Throwable's own frames, and Sentry's user is PostHog's distinct ID: one issue, one user.
  await tab(page, "Errors").click();
  const issue = page.getByRole("row", { name: /Payment provider unreachable/ });
  await expect(async () => {
    await page.reload();
    await expect(issue.getByRole("cell").first()).toHaveText("2", { timeout: 1_000 });
  }).toPass({ timeout: 30_000 });
  await expect(issue.getByRole("cell").nth(1)).toHaveText("1");
  await issue.getByRole("link").click();
  await expect(
    page.getByRole("heading", { name: "IllegalStateException", exact: true }),
  ).toBeVisible();
  await expect(page.getByRole("list", { name: "IllegalStateException stack trace" })).toContainText(
    "chargeCard",
  );
});
