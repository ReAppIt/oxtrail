import { execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { expect, test } from "@playwright/test";

import { createProject, signIn } from "./admin.ts";
import {
  expectCheckoutReports,
  expectLifecycle,
  expectRecording,
  expectShop,
} from "./mobile-shop.ts";

const project = fileURLToPath(new URL("../../examples/android/", import.meta.url));
const email = "android-device@example.com";

test.skip(
  process.env.OXTRAIL_DEVICE !== "android",
  "needs an Android emulator: CI's devices workflow sets OXTRAIL_DEVICE=android",
);

test("posthog-android and Sentry's Android SDK on an emulator: the shop's data, the app's lifecycle, a recording and the failed checkout", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(900_000); // the first build downloads Gradle and the SDK's dependencies
  await signIn(page);
  const token = await createProject(page, "Android replay");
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
    "./gradlew",
    [
      "--quiet",
      ":app:installDebug",
      `-PoxtrailHost=http://10.0.2.2:${port}`,
      `-PoxtrailToken=${token}`,
      `-PsentryDsn=${dsn.href}`,
      `-PrunId=${run}`,
    ],
    { cwd: project, stdio: "inherit", timeout: 840_000 },
  );
  execFileSync("maestro", ["test", "maestro/shop.yaml"], {
    cwd: project,
    stdio: "inherit",
    timeout: 300_000,
  });

  await expectShop(page, {
    platform: "android",
    run,
    email,
    lib: "posthog-android",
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
    // posthog-android names the activity as a screen when it starts.
    screens: { Cart: 1, MainActivity: 1 },
    service: "android-shop",
  });
  await expectLifecycle(page);

  // posthog-android records the app's logcat errors as console lines.
  await expectRecording(page, {
    email,
    sentBy: "posthog-android",
    consoleLine: "Shop: Payment failed: Payment provider unreachable",
  });

  // Both SDKs send the Throwable's own frames.
  await expectCheckoutReports(page);
  await expect(
    page.getByRole("heading", { name: "IllegalStateException", exact: true }),
  ).toBeVisible();
  await expect(page.getByRole("list", { name: "IllegalStateException stack trace" })).toContainText(
    "chargeCard",
  );
});
