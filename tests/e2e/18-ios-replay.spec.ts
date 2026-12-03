import { execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { type Page, expect, test } from "@playwright/test";

import { createProject, signIn } from "./admin.ts";
import {
  expectCheckoutReports,
  expectLifecycle,
  expectRecording,
  expectShop,
} from "./mobile-shop.ts";

const example = fileURLToPath(new URL("../../examples/ios/", import.meta.url));
const email = "ios-device@example.com";

test.skip(
  process.env.OXTRAIL_DEVICE !== "ios",
  "needs a booted iOS simulator: CI's devices workflow sets OXTRAIL_DEVICE=ios",
);

/** Builds the shop, installs it on the booted simulator and taps through it, recorded; returns the run's tag. */
async function shopOnSimulator(page: Page, baseURL: string | undefined) {
  await signIn(page);
  const token = await createProject(page, "iOS replay");
  const dsn =
    (await page.getByRole("region", { name: "Sentry DSN" }).locator("code").textContent()) ?? "";
  await page.getByRole("checkbox", { name: "Record sessions" }).click();
  await expect(page.getByRole("status")).toHaveText("Saved.");

  // The same build as CI's devices workflow, so there it only checks that the app is up to date.
  execFileSync(
    "xcodebuild",
    [
      "build",
      "-quiet",
      "-project",
      "App/Shop.xcodeproj",
      "-scheme",
      "Shop",
      "-destination",
      "generic/platform=iOS Simulator",
      "-derivedDataPath",
      ".build/xcode",
      `ARCHS=${process.arch === "x64" ? "x86_64" : "arm64"}`,
    ],
    { cwd: example, stdio: "inherit", timeout: 600_000 },
  );
  execFileSync(
    "xcrun",
    ["simctl", "install", "booted", ".build/xcode/Build/Products/Debug-iphonesimulator/Shop.app"],
    { cwd: example, stdio: "inherit", timeout: 120_000 },
  );
  // The simulator shares this machine's network: the app reaches Oxtrail where the browser does.
  const run = Date.now().toString(36);
  execFileSync(
    "maestro",
    [
      "test",
      "-e",
      `OXTRAIL_HOST=${baseURL ?? "http://127.0.0.1:8199"}`,
      "-e",
      `OXTRAIL_TOKEN=${token}`,
      "-e",
      `SENTRY_DSN=${dsn.trim()}`,
      "-e",
      `RUN_ID=${run}`,
      "maestro/shop.yaml",
    ],
    { cwd: example, stdio: "inherit", timeout: 600_000 },
  );
  return run;
}

test("posthog-ios and sentry-cocoa on a simulator: the shop's data, the app's lifecycle, a recording and the failed checkout", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(1_200_000); // a cold build, and Maestro installing its driver on a fresh simulator
  const run = await shopOnSimulator(page, baseURL);

  await expectShop(page, {
    platform: "ios",
    run,
    email,
    lib: "posthog-ios",
    os: "iOS",
    deviceProperties: [
      "$lib_version",
      "$app_version",
      "$app_build",
      "$os_version",
      "$device_model",
      "$device_name",
      "$screen_width",
      "$screen_height",
      "$locale",
      "$timezone",
    ],
    sendsNull: false,
    // posthog-ios drops the screen name of SwiftUI's root hosting view, AnyView.
    screens: { Cart: 1 },
    service: "ios-shop",
  });
  // The flow brings the app back after Home, which sends the Application Backgrounded iOS held.
  await expectLifecycle(page, { resumed: true });

  await expectRecording(page, { email, sentBy: "posthog-ios" });

  // sentry-cocoa sends no exception frames, so the reports split until Apple frames resolve.
  await expectCheckoutReports(page);
  await expect(
    page.getByRole("heading", { name: /^(ShopFeatures\.)?PaymentError$/ }),
  ).toBeVisible();
});

// Gap: Oxtrail keeps posthog-ios's rrweb/network@1 events in the recording, but the player shows no requests.
test.fixme("posthog-ios on a simulator: the recording lists sentry-cocoa's report of the failed checkout as a network request", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(1_200_000);
  await shopOnSimulator(page, baseURL);
  await expectRecording(page, { email, sentBy: "posthog-ios" });
  const requests = page.getByRole("list", { name: "Network requests" }).getByRole("listitem");
  await expect(requests.filter({ hasText: /\/api\/\d+\/envelope\// })).toHaveCount(1);
});
