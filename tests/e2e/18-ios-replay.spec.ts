import { spawn } from "node:child_process";
import { readFileSync } from "node:fs";
import { type ServerResponse, createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { type Page, expect, test } from "@playwright/test";

import { createProject, signIn } from "./admin.ts";
import { expectFlagsReachApp } from "./flags.ts";
import {
  expectCheckoutReports,
  expectLifecycle,
  expectRecording,
  expectShop,
  runCommand,
} from "./mobile-shop.ts";

const example = fileURLToPath(new URL("../../examples/ios/", import.meta.url));
const email = "ios-device@example.com";
const local = "http://127.0.0.1:8199";
const flow = readFileSync(join(example, "maestro/shop.yaml"), "utf8");
/** The flow's taps before it waits on SIGNED_IN_URL: each is one click of the signed-in recording. */
const signedInTaps =
  flow.slice(0, flow.indexOf("typeof SIGNED_IN_URL")).match(/^- tapOn:/gm)?.length ?? 0;
/** How long the spec waits for those clicks once the flow waits. */
const signedInWait = 240_000;

test.skip(
  process.env.OXTRAIL_DEVICE !== "ios",
  "needs a booted iOS simulator: CI's devices workflow sets OXTRAIL_DEVICE=ios",
);

interface Recording {
  id: string;
  distinct_id: string;
  person?: { name: string | null };
  start_time: string;
  end_time: string;
  event_count: number;
  click_count: number;
  mouse_activity_count: number;
}

/** The flow's wait on SIGNED_IN_URL: each request is held up to 5 s and answered "wait" until `settle`. */
async function checkpoint() {
  let verdict: "go" | "stop" | undefined;
  let reached: number | undefined;
  const held = new Set<ServerResponse>();
  const server = createServer((_, answer) => {
    reached ??= Date.now();
    if (verdict) {
      answer.end(verdict);
      return;
    }
    held.add(answer);
    const timer = setTimeout(() => answer.writableEnded || answer.end("wait"), 5_000);
    answer.on("close", () => {
      clearTimeout(timer);
      held.delete(answer);
    });
  });
  await new Promise<void>((listening) => server.listen(0, "127.0.0.1", listening));
  return {
    url: `http://127.0.0.1:${(server.address() as AddressInfo).port}/signed-in`,
    /** When the flow first asked, if it has. */
    reached: () => reached,
    /** The first call decides: "go" lets the flow sign out, "stop" fails it. */
    settle(answer: "go" | "stop") {
      verdict ??= answer;
      for (const one of held) if (!one.writableEnded) one.end(verdict);
    },
    close: () =>
      new Promise<void>((closed) => {
        server.closeAllConnections();
        server.close(() => closed());
      }),
  };
}

/** Runs one of the app's Maestro flows with `env` as its variables; rejects unless it passes. */
function maestro(env: Record<string, string>, flow = "maestro/shop.yaml") {
  return new Promise<void>((done, failed) => {
    const child = spawn(
      "maestro",
      ["test", ...Object.entries(env).flatMap(([key, value]) => ["-e", `${key}=${value}`]), flow],
      { cwd: example, stdio: "inherit", timeout: 900_000 },
    );
    child.on("error", failed);
    child.on("close", (code, signal) =>
      code === 0
        ? done()
        : failed(new Error(`maestro test ended with ${signal ?? `exit code ${code}`}`)),
    );
  });
}

/**
 * Builds the shop, installs it on the booted simulator and taps through it, sending to `host`; returns the run's tag.
 * With `signedIn`, the flow signs out only once the shopper's recording counts the taps it made signed in.
 */
async function shopOnSimulator(page: Page, host: string, { signedIn = false } = {}) {
  await signIn(page);
  const token = await createProject(page, "iOS replay");
  const dsn =
    (await page.getByRole("region", { name: "Sentry DSN" }).locator("code").textContent()) ?? "";
  await page.getByRole("checkbox", { name: "Record sessions" }).click();
  await expect(page.getByRole("status")).toHaveText("Saved.");

  await installShop();
  // The simulator shares this machine's network: the app reaches Oxtrail where the browser does.
  const run = Date.now().toString(36);
  const env = { OXTRAIL_HOST: host, OXTRAIL_TOKEN: token, SENTRY_DSN: dsn.trim(), RUN_ID: run };
  if (!signedIn) {
    await maestro(env);
    return run;
  }
  const gate = await checkpoint();
  try {
    const shopping = maestro({ ...env, SIGNED_IN_URL: gate.url });
    try {
      await expectSignedInClicks(page, gate.reached, shopping);
      gate.settle("go");
    } catch (error) {
      gate.settle("stop");
      await shopping.catch(() => undefined);
      throw error;
    }
    await shopping;
  } finally {
    await gate.close();
  }
  return run;
}

/** Builds the app as CI's devices workflow does, which leaves the spec only the check that it is up to date, and installs it. */
async function installShop() {
  await runCommand(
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
    { cwd: example, timeout: 600_000 },
  );
  await runCommand(
    "xcrun",
    ["simctl", "install", "booted", ".build/xcode/Build/Products/Debug-iphonesimulator/Shop.app"],
    { cwd: example, timeout: 120_000 },
  );
}

/** Polls until the shopper's recording counts `signedInTaps` clicks; throws with its numbers if Maestro ends or the wait runs out. */
async function expectSignedInClicks(
  page: Page,
  reached: () => number | undefined,
  shopping: Promise<void>,
) {
  let ended = false;
  const end = () => {
    ended = true;
  };
  shopping.then(end, end);
  let seen: Recording | undefined;
  const late = () => Date.now() - (reached() ?? Date.now()) > signedInWait;
  while (!ended && !late()) {
    seen = (await readRecordings(page)).find(({ person }) => person?.name === email) ?? seen;
    if (seen && seen.click_count >= signedInTaps) {
      const waited = Math.round((Date.now() - (reached() ?? Date.now())) / 1_000);
      console.log(
        `signed-in recording: ${seen.click_count} clicks of ${signedInTaps} taps, ${waited} s after the flow waited; ${describe(seen)}`,
      );
      return;
    }
    await new Promise((later) => setTimeout(later, 5_000));
  }
  await logRecordings(page);
  if (ended) await shopping;
  throw new Error(
    `${ended ? "maestro ended before signing out" : `${signedInWait / 1_000} s after the flow waited`}: ` +
      `the signed-in recording counts ${seen ? describe(seen) : "nothing yet"}, where the flow tapped ${signedInTaps} times`,
  );
}

function describe(recording: Recording) {
  return (
    `${recording.click_count} clicks, ${recording.event_count} events, ${recording.mouse_activity_count} pointer events, ` +
    `${recording.start_time} to ${recording.end_time}`
  );
}

function projectOf(page: Page) {
  return /\/project\/(\d+)/.exec(page.url())?.[1];
}

/** The recordings of the page's project from the last three days. */
async function readRecordings(page: Page) {
  const response = await page.request.get(
    `/api/projects/${projectOf(page)}/session_recordings/?date_from=-3d&limit=50`,
  );
  return ((await response.json()) as { results?: Recording[] }).results ?? [];
}

/** Prints each recording of the page's project with its stored blocks, and the signed-in session's events with posthog-ios's replay state. */
async function logRecordings(page: Page) {
  await listRecordings(page).catch((error: unknown) =>
    console.log(`no recordings listed: ${String(error)}`),
  );
}

async function listRecordings(page: Page) {
  const project = projectOf(page);
  const recordings = await readRecordings(page);
  for (const recording of recordings) {
    console.log(
      `recording ${recording.id} of ${recording.person?.name ?? recording.distinct_id}: ${describe(recording)}`,
    );
    const stored = await page.request.get(
      `/api/projects/${project}/session_recordings/${recording.id}/snapshots/`,
    );
    const { sources = [] } = (await stored.json()) as {
      sources?: { start_timestamp: string; end_timestamp: string }[];
    };
    console.log(`  ${sources.length} blocks stored:`);
    for (const { start_timestamp, end_timestamp } of sources) {
      console.log(`    ${start_timestamp} to ${end_timestamp}`);
    }
  }
  if (recordings.length === 0) console.log("no recordings yet");
  const signedIn = recordings.find((recording) => recording.person?.name === email);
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

test("posthog-ios and sentry-cocoa on a simulator: the shop's data, the app's lifecycle, both recordings and the failed checkout", async ({
  page,
  baseURL,
}) => {
  // A cold build, Maestro installing its driver on a fresh simulator, and the wait for the signed-in recording.
  test.setTimeout(1_500_000);
  // posthog-ios drops a session's touches and frames still queued for encoding when the session ends: sign out once they are stored.
  const run = await shopOnSimulator(page, baseURL ?? local, { signedIn: true });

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

  try {
    await expectRecording(page, { email, sentBy: "posthog-ios" });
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

// Gap: Oxtrail never answers capturePerformance.network_timing, so posthog-ios sends no requests and the player lists none.
test.fixme("posthog-ios on a simulator: the recording lists sentry-cocoa's report of the failed checkout as a network request", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(1_500_000);
  await shopOnSimulator(page, baseURL ?? local, { signedIn: true });
  await expectRecording(page, { email, sentBy: "posthog-ios" });
  const requests = page.getByRole("list", { name: "Network requests" }).getByRole("listitem");
  await expect(requests.filter({ hasText: /\/api\/\d+\/envelope\// })).toHaveCount(1);
});

test("posthog-ios on a simulator: flags made in the portal reach the app, and one turned off there reads off after a relaunch", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(900_000); // CI built the app already; two launches and the Events page between them
  await signIn(page);
  await expectFlagsReachApp(page, baseURL ?? local, {
    name: "posthog-ios simulator",
    property: "plan",
    value: "pro",
    relaunch: "kept",
    run: async (env, launch) => {
      // posthog-ios keeps its state per project token, and the token is new: the first launch is a new install's.
      if (launch === 1) await installShop();
      const values = { OXTRAIL_HOST: env.OXTRAIL_HOST, OXTRAIL_TOKEN: env.OXTRAIL_TOKEN };
      await maestro({ ...values, FLAGS_USER: env.DISTINCT_ID }, "maestro/flags.yaml");
    },
  });
});
