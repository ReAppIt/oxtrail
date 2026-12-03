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

/** Prints each recording of the page's project, then the signed-in session's events with posthog-ios's replay state. */
async function logRecordings(page: Page) {
  await listRecordings(page).catch((error: unknown) =>
    console.log(`no recordings listed: ${String(error)}`),
  );
}

async function listRecordings(page: Page) {
  const project = /\/project\/(\d+)/.exec(page.url())?.[1];
  const response = await page.request.get(
    `/api/projects/${project}/session_recordings/?date_from=-3d&limit=50`,
  );
  const { results = [] } = (await response.json()) as {
    results?: {
      id: string;
      distinct_id: string;
      person?: { name: string | null };
      start_time: string;
      end_time: string;
      event_count: number;
      click_count: number;
      mouse_activity_count: number;
    }[];
  };
  for (const recording of results) {
    console.log(
      `recording ${recording.id} of ${recording.person?.name ?? recording.distinct_id}: ` +
        `${recording.start_time} to ${recording.end_time}, ${recording.event_count} events, ` +
        `${recording.click_count} clicks, ${recording.mouse_activity_count} pointer events`,
    );
  }
  if (results.length === 0) console.log(`no recordings yet (${response.status()})`);
  const signedIn = results.find((recording) => recording.person?.name === email);
  if (!signedIn) return;
  const session = [{ key: "$session_id", value: signedIn.id, operator: "exact", type: "event" }];
  const answer = await page.request.get(
    `/api/projects/${project}/events/?limit=100&properties=${encodeURIComponent(JSON.stringify(session))}`,
  );
  const { results: events = [] } = (await answer.json()) as {
    results?: { event: string; timestamp: string; properties: Record<string, unknown> }[];
  };
  for (const { event, timestamp, properties } of [...events].sort((a, b) =>
    a.timestamp.localeCompare(b.timestamp),
  )) {
    const [status, hold, unsent] = [
      properties.$recording_status,
      properties.$sdk_debug_replay_flush_hold_reason ?? "none",
      properties.$sdk_debug_replay_internal_buffer_length,
    ].map((value) => JSON.stringify(value));
    console.log(
      `  ${timestamp} ${event}: replay ${status}, hold ${hold}, ${unsent} snapshots unsent`,
    );
  }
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

  // posthog-ios delivers touches only after sign-out here: see the gap below.
  await logRecordings(page);
  try {
    await expectRecording(page, { email, sentBy: "posthog-ios", tapsAfterSignOut: true });
  } finally {
    await logRecordings(page);
  }

  // sentry-cocoa sends no exception frames, so the reports split until Apple frames resolve.
  await expectCheckoutReports(page);
  await expect(
    page.getByRole("heading", { name: /^(ShopFeatures\.)?PaymentError$/ }),
  ).toBeVisible();
});

// Gap in posthog-ios 4.2.1, intermittent: run 47079211567 got only the signed-in session's first frame though replay was active and unbuffered before the first tap.
test.fixme("posthog-ios on a simulator: the signed-in recording counts Maestro's taps", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(1_200_000);
  await shopOnSimulator(page, baseURL);
  await expectRecording(page, { email, sentBy: "posthog-ios" });
});

// Gap: Oxtrail never answers capturePerformance.network_timing, so posthog-ios sends no requests and the player lists none.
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
