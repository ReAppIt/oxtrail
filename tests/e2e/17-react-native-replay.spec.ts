import { execFileSync } from "node:child_process";
import { delimiter, dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { expect, test } from "@playwright/test";

import { createProject, signIn } from "./admin.ts";
import {
  expectCheckoutReports,
  expectLifecycle,
  expectRecording,
  expectShop,
} from "./mobile-shop.ts";

const project = fileURLToPath(new URL("../../examples/react-native/", import.meta.url));
const email = "react-native-device@example.com";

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
  const env = {
    ...process.env,
    PATH: `${dirname(process.execPath)}${delimiter}${process.env.PATH}`,
    EXPO_PUBLIC_OXTRAIL_HOST: `http://10.0.2.2:${port}`,
    EXPO_PUBLIC_OXTRAIL_TOKEN: token,
    EXPO_PUBLIC_SENTRY_DSN: dsn.href,
    EXPO_PUBLIC_RUN_ID: run,
  };
  const sdk = process.env.ANDROID_HOME;
  const adb = sdk ? join(sdk, "platform-tools", "adb") : "adb";
  const abi = execFileSync(adb, ["shell", "getprop", "ro.product.cpu.abi"], { encoding: "utf8" });
  execFileSync(
    process.execPath,
    ["node_modules/expo/bin/cli", "prebuild", "--platform", "android", "--no-install"],
    { cwd: project, env, stdio: "inherit", timeout: 120_000 },
  );
  // Gradle doesn't see the variables change, so the JS bundle is made again every time.
  execFileSync(
    "./gradlew",
    [
      "--quiet",
      ":app:createBundleReleaseJsAndAssets",
      "--rerun",
      ":app:assembleRelease",
      `-PreactNativeArchitectures=${abi.trim()}`,
    ],
    { cwd: join(project, "android"), env, stdio: "inherit", timeout: 1_080_000 },
  );
  execFileSync(adb, ["install", "-r", "android/app/build/outputs/apk/release/app-release.apk"], {
    cwd: project,
    stdio: "inherit",
    timeout: 120_000,
  });
  execFileSync("maestro", ["test", "maestro/shop.yaml"], {
    cwd: project,
    stdio: "inherit",
    timeout: 300_000,
  });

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
