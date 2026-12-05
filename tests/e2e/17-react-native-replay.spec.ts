import { execFileSync } from "node:child_process";
import { delimiter, dirname, join } from "node:path";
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

const project = fileURLToPath(new URL("../../examples/react-native/", import.meta.url));
const email = "react-native-device@example.com";
const sdk = process.env.ANDROID_HOME;
const adb = sdk ? join(sdk, "platform-tools", "adb") : "adb";

/** Bundles the app with these `EXPO_PUBLIC_*` values, builds the release APK for the emulator and installs it. */
async function installShop(values: Record<string, string>) {
  const env = {
    ...process.env,
    PATH: `${dirname(process.execPath)}${delimiter}${process.env.PATH}`,
    ...Object.fromEntries(
      Object.entries(values).map(([name, value]) => [`EXPO_PUBLIC_${name}`, value]),
    ),
  };
  const abi = execFileSync(adb, ["shell", "getprop", "ro.product.cpu.abi"], { encoding: "utf8" });
  await runCommand(
    process.execPath,
    ["node_modules/expo/bin/cli", "prebuild", "--platform", "android", "--no-install"],
    { cwd: project, env, timeout: 120_000 },
  );
  // Gradle doesn't see the variables change, so the JS bundle is made again every time.
  await runCommand(
    "./gradlew",
    [
      "--quiet",
      ":app:createBundleReleaseJsAndAssets",
      "--rerun",
      ":app:assembleRelease",
      `-PreactNativeArchitectures=${abi.trim()}`,
    ],
    { cwd: join(project, "android"), env, timeout: 1_080_000 },
  );
  await runCommand(
    adb,
    ["install", "-r", "android/app/build/outputs/apk/release/app-release.apk"],
    {
      cwd: project,
      timeout: 120_000,
    },
  );
}

test.skip(
  process.env.OXTRAIL_DEVICE !== "react-native-android",
  "needs an Android emulator: CI's devices workflow sets OXTRAIL_DEVICE=react-native-android",
);

test("posthog-react-native and Sentry's React Native SDK on an emulator: the shop's data, the app's lifecycle, a recording and the failed checkout", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(1_200_000); // a cold build downloads the SDK, the NDK and the dependencies, and compiles C++
  await signIn(page);
  const token = await createProject(page, "React Native replay");
  const shown = await page
    .getByRole("region", { name: "Sentry DSN" })
    .locator("code")
    .textContent();
  await page.getByRole("checkbox", { name: "Record sessions" }).click();
  await expect(page.getByRole("status")).toHaveText("Saved.");

  // The emulator reaches the machine running it at 10.0.2.2; the bundler inlines these values.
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

  await expectShop(page, {
    platform: "react-native",
    run,
    email,
    lib: "posthog-react-native",
    os: "Android",
    deviceProperties: [
      "$lib_version",
      "$app_version",
      "$app_build",
      "$os_version",
      "$device_type",
      "$screen_width",
      "$screen_height",
      "$locale",
      "$timezone",
    ],
    sendsNull: true,
    // The shop has no navigation library, and the recording plugin turns posthog-android's screens off.
    screens: { Cart: 1 },
    service: "react-native-shop",
  });
  await expectLifecycle(page);

  // posthog-android records; @posthog/react-native-plugin names posthog-react-native as the sender.
  // A release build logs console.error as ReactNativeJS, then once more with its stack as ReactNative: two lines.
  await expectRecording(page, {
    email,
    sentBy: "posthog-react-native",
    consoleLine: "ReactNativeJS: Payment failed: Payment provider unreachable",
  });

  // Same parser on the same error.stack, Sentry's frames folded at intake.
  await expectCheckoutReports(page);
  await expect(page.getByRole("heading", { name: "Error", exact: true })).toBeVisible();
  await expect(page.getByRole("list", { name: "Error stack trace" })).toBeVisible();
});

test("posthog-react-native on an emulator: flags made in the portal reach the app, and one turned off there reads off after a relaunch", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(1_200_000); // a JS bundle and a release build, two launches and the Events page between them
  await signIn(page);
  await expectFlagsReachApp(page, baseURL ?? "", {
    name: "posthog-react-native emulator",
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
        await runCommand(adb, ["shell", "pm", "clear", "com.oxtrail.shop.rn"], {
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
