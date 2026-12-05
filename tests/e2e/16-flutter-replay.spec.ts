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

const project = fileURLToPath(new URL("../../examples/flutter/", import.meta.url));
const email = "flutter-device@example.com";
const sdk = process.env.ANDROID_HOME;
const adb = sdk ? join(sdk, "platform-tools", "adb") : "adb";

/** Builds the debug APK with these `--dart-define`s and installs it on the emulator. */
async function installShop(defines: Record<string, string>) {
  const set = Object.entries(defines).map(([name, value]) => `--dart-define=${name}=${value}`);
  await runCommand(
    "flutter",
    ["build", "apk", "--debug", "--target-platform=android-x64", ...set],
    {
      cwd: project,
      timeout: 840_000,
    },
  );
  await runCommand(adb, ["install", "-r", "build/app/outputs/flutter-apk/app-debug.apk"], {
    cwd: project,
    timeout: 120_000,
  });
}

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
  await installShop({
    OXTRAIL_HOST: `http://10.0.2.2:${port}`,
    OXTRAIL_TOKEN: token,
    SENTRY_DSN: dsn.href,
    RUN_ID: run,
  });
  await runCommand("maestro", ["test", "maestro/shop.yaml"], { cwd: project, timeout: 300_000 });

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

test("posthog_flutter on an emulator: flags made in the portal reach the app through posthog-android, and one turned off there reads off after a relaunch", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(900_000); // a build, two launches and the Events page between them
  await signIn(page);
  const { first, second } = await expectFlagsReachApp(page, baseURL ?? "", {
    name: "posthog_flutter emulator",
    property: "plan",
    value: "pro",
    relaunch: "kept",
    run: async (env, launch) => {
      if (launch === 1) {
        await installShop({
          OXTRAIL_HOST: onEmulator(env.OXTRAIL_HOST),
          OXTRAIL_TOKEN: env.OXTRAIL_TOKEN,
          RUN_ID: "flags",
          FLAGS_USER: env.DISTINCT_ID,
        });
        // adb install -r keeps the shop test's data: the first launch is a new install's.
        await runCommand(adb, ["shell", "pm", "clear", "com.oxtrail.flutter_shop"], {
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
  // On Android the plugin asks through posthog-android (api_key), not as its Dart client does (token, config=true).
  for (const { path, body } of [...first.flags, ...second.flags]) {
    expect(Object.keys(body ?? {}), `posthog-android's /flags body: ${path}`).toContain("api_key");
    expect(Object.keys(body ?? {}), `posthog-android's /flags body: ${path}`).not.toContain(
      "token",
    );
    expect(path, "posthog-android's /flags path").not.toContain("config=true");
  }
  // getFeatureFlagResult's payload came over the method channel as a map, and went back to capture as one.
  expect(typeof first.read[0]?.payload, "flags_read's payload in what posthog-android sent").toBe(
    "object",
  );
});
