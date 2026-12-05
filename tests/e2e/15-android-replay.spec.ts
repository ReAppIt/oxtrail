import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { expect, test } from "@playwright/test";

import { createProject, signIn } from "./admin.ts";
import { expectFlagsReachApp } from "./flags.ts";
import {
  expectCheckoutReports,
  expectLifecycle,
  expectRecording,
  expectShop,
  onEmulator,
  runCommand,
} from "./mobile-shop.ts";

const project = fileURLToPath(new URL("../../examples/android/", import.meta.url));
const email = "android-device@example.com";
const sdk = process.env.ANDROID_HOME;
const adb = sdk ? join(sdk, "platform-tools", "adb") : "adb";

/** Builds the app with these Gradle properties (`-Pname=value`) and installs it on the emulator. */
function installShop(properties: Record<string, string>) {
  const set = Object.entries(properties).map(([name, value]) => `-P${name}=${value}`);
  return runCommand("./gradlew", ["--quiet", ":app:installDebug", ...set], {
    cwd: project,
    timeout: 840_000,
  });
}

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
  await installShop({
    oxtrailHost: `http://10.0.2.2:${port}`,
    oxtrailToken: token,
    sentryDsn: dsn.href,
    runId: run,
  });
  await runCommand("maestro", ["test", "maestro/shop.yaml"], { cwd: project, timeout: 300_000 });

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

test("posthog-android on an emulator: flags made in the portal reach the app, and one turned off there reads off after a relaunch", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(900_000); // a build, two launches and the Events page between them
  await signIn(page);
  await expectFlagsReachApp(page, baseURL ?? "", {
    name: "posthog-android emulator",
    property: "plan",
    value: "pro",
    relaunch: "kept",
    run: async (env, launch) => {
      if (launch === 1) {
        await installShop({
          oxtrailHost: onEmulator(env.OXTRAIL_HOST),
          oxtrailToken: env.OXTRAIL_TOKEN,
          runId: "flags",
          flagsUser: env.DISTINCT_ID,
        });
        // installDebug keeps the shop test's data: the first launch is a new install's.
        await runCommand(adb, ["shell", "pm", "clear", "com.oxtrail.shop"], {
          cwd: project,
          timeout: 60_000,
        });
      }
      await runCommand("maestro", ["test", "maestro/flags.yaml"], {
        cwd: project,
        timeout: 300_000,
      });
    },
  });
});
