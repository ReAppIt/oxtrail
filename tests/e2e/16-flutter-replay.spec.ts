import { execFileSync } from "node:child_process";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { expect, test } from "@playwright/test";

import { createProject, signIn } from "./admin.ts";
import {
  expectCheckoutReports,
  expectLifecycle,
  expectRecording,
  expectShop,
} from "./mobile-shop.ts";

const project = fileURLToPath(new URL("../../examples/flutter/", import.meta.url));
const email = "flutter-device@example.com";

test.skip(
  process.env.OXTRAIL_DEVICE !== "flutter-android",
  "needs an Android emulator: CI's devices workflow sets OXTRAIL_DEVICE=flutter-android",
);

test("posthog_flutter and sentry_flutter on an emulator: the shop's data, its logs, the app's lifecycle, a recording and the failed checkout", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(900_000); // a cold build downloads Gradle, the SDK's dependencies and Flutter's engine
  await signIn(page);
  const token = await createProject(page, "Flutter replay");
  const shown = await page
    .getByRole("region", { name: "Sentry DSN" })
    .locator("code")
    .textContent();
  await page.getByRole("checkbox", { name: "Record sessions" }).click();
  await expect(page.getByRole("status")).toHaveText("Saved.");

  // The emulator reaches the machine running it at 10.0.2.2.
  const port = new URL(baseURL ?? "http://127.0.0.1:8199").port;
  const dsn = new URL(shown?.trim() ?? "");
  dsn.host = `10.0.2.2:${port}`;
  const run = Date.now().toString(36);
  execFileSync(
    "flutter",
    [
      "build",
      "apk",
      "--debug",
      "--target-platform=android-x64",
      `--dart-define=OXTRAIL_HOST=http://10.0.2.2:${port}`,
      `--dart-define=OXTRAIL_TOKEN=${token}`,
      `--dart-define=SENTRY_DSN=${dsn.href}`,
      `--dart-define=RUN_ID=${run}`,
    ],
    { cwd: project, stdio: "inherit", timeout: 840_000 },
  );
  const sdk = process.env.ANDROID_HOME;
  execFileSync(
    sdk ? join(sdk, "platform-tools", "adb") : "adb",
    ["install", "-r", "build/app/outputs/flutter-apk/app-debug.apk"],
    { cwd: project, stdio: "inherit", timeout: 120_000 },
  );
  execFileSync("maestro", ["test", "maestro/shop.yaml"], {
    cwd: project,
    stdio: "inherit",
    timeout: 300_000,
  });

  // On Android posthog_flutter sends through posthog-android, without its automatic screens.
  await expectShop(page, {
    platform: "flutter",
    run,
    email,
    lib: "posthog-flutter",
    os: "Android",
    deviceProperties: [
      "$lib_version",
      "$app_version",
      "$app_build",
      "$os_version",
      "$device_manufacturer",
      "$device_model",
      "$screen_width",
      "$screen_height",
      "$locale",
      "$timezone",
    ],
    sendsNull: false,
    screens: { Cart: 1 },
    service: "flutter-shop",
  });
  await expectLifecycle(page);

  await expectRecording(page, { email, sentBy: /^posthog-/ });

  // Same frames from the same trace, async gaps matched at intake.
  await expectCheckoutReports(page);
  await expect(page.getByRole("heading", { name: "PaymentFailure", exact: true })).toBeVisible();
  await expect(page.getByRole("list", { name: "PaymentFailure stack trace" })).toContainText(
    "Shop._chargeCard",
  );
});
