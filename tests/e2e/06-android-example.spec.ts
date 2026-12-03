import { execFile } from "node:child_process";
import { existsSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { expect } from "@playwright/test";

import { createProject, signIn, test } from "./admin.ts";
import { expectShop, tab, unreachableAtFirst } from "./mobile-shop.ts";

const project = fileURLToPath(new URL("../../examples/android/", import.meta.url));

test.skip(
  !process.env.ANDROID_HOME && !existsSync(`${project}local.properties`),
  "needs the Android SDK: set ANDROID_HOME",
);

test(
  "posthog-android and Sentry's Android SDK: the shop's events, person, group, screens, logs and one error issue show in the dashboard",
  { tag: "@robolectric" },
  async ({ page, baseURL }) => {
    test.setTimeout(900_000); // the first run downloads Gradle, the SDK's dependencies and Robolectric's Android
    await signIn(page);
    const token = await createProject(page, "Android example");
    const dsn =
      (await page.getByRole("region", { name: "Sentry DSN" }).locator("code").textContent()) ?? "";

    const run = Date.now().toString(36);
    const oxtrail = await unreachableAtFirst(baseURL ?? "");
    try {
      await promisify(execFile)(
        process.platform === "win32" ? "gradlew.bat" : "./gradlew",
        ["--quiet", ":app:testDebugUnitTest", "--tests", "com.oxtrail.shop.ShopRunner"],
        {
          cwd: project,
          env: {
            ...process.env,
            OXTRAIL_HOST: oxtrail.url,
            OXTRAIL_TOKEN: token,
            SENTRY_DSN: dsn.trim(),
            RUN_ID: run,
            OXTRAIL_DELIVERED: oxtrail.delivered,
          },
          maxBuffer: 64 * 1024 * 1024,
          timeout: 840_000,
        },
      );
    } finally {
      await oxtrail.close();
    }
    expect(oxtrail.refused()).toBeGreaterThan(0);

    await expectShop(page, {
      platform: "android",
      run,
      email: `android-${run}@example.com`,
      lib: "posthog-android",
      os: "Android",
      deviceProperties: [
        "$lib_version",
        "$app_version",
        "$app_build",
        "$os_version",
        "$device_model",
        "$screen_width",
        "$screen_height",
        "$locale",
        "$timezone",
      ],
      sendsNull: false,
      // Robolectric starts the activity, which posthog-android names as a screen.
      screens: { Cart: 1, MainActivity: 1 },
      service: "android-shop",
      upAt: oxtrail.upAt(),
    });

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
    await expect(
      page.getByRole("list", { name: "IllegalStateException stack trace" }),
    ).toContainText("chargeCard");
  },
);
