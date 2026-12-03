import { execFileSync, spawn } from "node:child_process";
import { appendFileSync, mkdirSync, writeFileSync } from "node:fs";
import { createServer, request } from "node:http";
import type { AddressInfo } from "node:net";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { gunzipSync } from "node:zlib";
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
const local = "http://127.0.0.1:8199";

test.skip(
  process.env.OXTRAIL_DEVICE !== "ios",
  "needs a booted iOS simulator: CI's devices workflow sets OXTRAIL_DEVICE=ios",
);

/** One `/s/` request: Oxtrail's status, and the block it should store, under its first record's session. */
interface SnapshotRequest {
  n: number;
  at: string;
  status: number;
  session?: string;
  distinctId?: string;
  records: number;
  types: string;
  first?: number;
  last?: number;
}

interface SnapshotEvent {
  distinct_id?: string;
  properties?: { $session_id?: string; $snapshot_data?: unknown };
}

/** Reads a `/s/` body as Oxtrail does: one block spanning every record's items. */
function readSnapshots(n: number, at: string, status: number, body: Buffer, gzip: boolean) {
  const read: SnapshotRequest = { n, at, status, records: 0, types: "unreadable" };
  let events: SnapshotEvent[];
  try {
    const parsed = JSON.parse((gzip ? gunzipSync(body) : body).toString()) as
      | SnapshotEvent
      | SnapshotEvent[];
    events = Array.isArray(parsed) ? parsed : [parsed];
  } catch {
    return read;
  }
  const items = events.flatMap(({ properties }) =>
    [properties?.$snapshot_data]
      .flat()
      .filter(
        (item): item is { type?: unknown; timestamp?: unknown } =>
          typeof item === "object" && item !== null,
      ),
  );
  const times = items.flatMap(({ timestamp }) =>
    typeof timestamp === "number" ? [timestamp] : [],
  );
  return {
    ...read,
    session: events[0]?.properties?.$session_id,
    distinctId: events[0]?.distinct_id,
    records: events.length,
    types: items.map(({ type }) => JSON.stringify(type)).join(","),
    first: times.length > 0 ? Math.min(...times) : undefined,
    last: times.length > 0 ? Math.max(...times) : undefined,
  };
}

/** Forwards the app's requests to `target`; keeps each `/s/` body and a JSON line about it in `dir`. */
async function snapshotProxy(target: string, dir: string) {
  const upstream = new URL(target);
  const sent: SnapshotRequest[] = [];
  mkdirSync(dir, { recursive: true });
  const server = createServer((incoming, answer) => {
    const path = incoming.url ?? "";
    const at = new Date().toISOString();
    const body: Buffer[] = [];
    incoming.on("data", (chunk: Buffer) => body.push(chunk));
    incoming.on("end", () => {
      const payload = Buffer.concat(body);
      const forwarded = request(
        {
          host: upstream.hostname,
          port: upstream.port,
          method: incoming.method,
          path,
          headers: { ...incoming.headers, host: upstream.host },
        },
        (response) => {
          const status = response.statusCode ?? 502;
          if (incoming.method === "POST" && /^\/s\/?(\?|$)/.test(path)) {
            const gzip = incoming.headers["content-encoding"] === "gzip";
            const one = readSnapshots(sent.length + 1, at, status, payload, gzip);
            sent.push(one);
            const name = `${String(one.n).padStart(3, "0")}-${status}.json${gzip ? ".gz" : ""}`;
            writeFileSync(join(dir, name), payload);
            appendFileSync(join(dir, "requests.jsonl"), `${JSON.stringify(one)}\n`);
          }
          answer.writeHead(status, response.headers);
          response.pipe(answer);
        },
      );
      forwarded.on("error", () => answer.destroy());
      forwarded.end(payload);
    });
  });
  await new Promise<void>((listening) => server.listen(0, "127.0.0.1", listening));
  return {
    url: `http://127.0.0.1:${(server.address() as AddressInfo).port}`,
    sent,
    close: () =>
      new Promise<void>((closed) => {
        server.closeAllConnections();
        server.close(() => closed());
      }),
  };
}

/** Builds the shop, installs it on the booted simulator and taps through it, sending to `host`; returns the run's tag. */
async function shopOnSimulator(page: Page, host: string) {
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
  const env = { OXTRAIL_HOST: host, OXTRAIL_TOKEN: token, SENTRY_DSN: dsn.trim(), RUN_ID: run };
  // Not execFileSync: a proxy in this process forwards the app's requests meanwhile.
  await new Promise<void>((done, failed) => {
    const maestro = spawn(
      "maestro",
      [
        "test",
        ...Object.entries(env).flatMap(([key, value]) => ["-e", `${key}=${value}`]),
        "maestro/shop.yaml",
      ],
      { cwd: example, stdio: "inherit", timeout: 600_000 },
    );
    maestro.on("error", failed);
    maestro.on("close", (code, signal) =>
      code === 0
        ? done()
        : failed(new Error(`maestro test ended with ${signal ?? `exit code ${code}`}`)),
    );
  });
  return run;
}

/**
 * Prints each recording of the page's project with its stored blocks, the signed-in session's events with
 * posthog-ios's replay state, and each `/s/` request in `sent` Oxtrail answered 2xx that no stored block matches.
 */
async function logRecordings(page: Page, sent: SnapshotRequest[]) {
  await listRecordings(page, sent).catch((error: unknown) =>
    console.log(`no recordings listed: ${String(error)}`),
  );
}

async function listRecordings(page: Page, sent: SnapshotRequest[]) {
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
  const blocks = new Map<string, [number, number][]>();
  for (const recording of results) {
    console.log(
      `recording ${recording.id} of ${recording.person?.name ?? recording.distinct_id}: ` +
        `${recording.start_time} to ${recording.end_time}, ${recording.event_count} events, ` +
        `${recording.click_count} clicks, ${recording.mouse_activity_count} pointer events`,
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
    blocks.set(
      recording.id,
      sources.map(({ start_timestamp, end_timestamp }) => [
        Date.parse(start_timestamp),
        Date.parse(end_timestamp),
      ]),
    );
  }
  if (results.length === 0) console.log(`no recordings yet (${response.status()})`);
  const accepted = sent.filter(({ status }) => status >= 200 && status < 300);
  const missing = accepted.filter(({ session, first, last }) => {
    const spans = blocks.get(session ?? "") ?? [];
    const at = spans.findIndex(([start, end]) => start === first && end === last);
    if (at >= 0) spans.splice(at, 1);
    return at < 0;
  });
  console.log(
    `/s/: ${sent.length} requests, ${accepted.length} answered 2xx, ${missing.length} of them with no stored block`,
  );
  for (const one of missing) {
    const span = [one.first, one.last].map((ms) =>
      ms === undefined ? "?" : new Date(ms).toISOString(),
    );
    console.log(
      `  #${one.n} at ${one.at} (${one.status}): ${one.records} records of ${one.session} by ${one.distinctId}, ` +
        `types ${one.types}, ${span.join(" to ")}`,
    );
  }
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
  const oxtrail = await snapshotProxy(baseURL ?? local, test.info().outputPath("snapshots"));
  try {
    await shopAndReplay(page, oxtrail.url, oxtrail.sent);
  } finally {
    await oxtrail.close();
  }
});

/** The main test's checks once the app sends to `host`, whose `/s/` requests are `sent`. */
async function shopAndReplay(page: Page, host: string, sent: SnapshotRequest[]) {
  const run = await shopOnSimulator(page, host);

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

  // The signed-in recording intermittently lacks its taps: see the gap below.
  await logRecordings(page, sent);
  try {
    await expectRecording(page, { email, sentBy: "posthog-ios", tapsAfterSignOut: true });
  } finally {
    await logRecordings(page, sent);
  }

  // sentry-cocoa sends no exception frames, so the reports split until Apple frames resolve.
  await expectCheckoutReports(page);
  await expect(
    page.getByRole("heading", { name: /^(ShopFeatures\.)?PaymentError$/ }),
  ).toBeVisible();
}

// Gap, intermittent: in runs 47079211567 and 47124647947 Oxtrail answered 2xx to /s/ requests their recordings lack; the main test prints which.
test.fixme("posthog-ios on a simulator: the signed-in recording counts Maestro's taps", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(1_200_000);
  await shopOnSimulator(page, baseURL ?? local);
  await expectRecording(page, { email, sentBy: "posthog-ios" });
});

// Gap: Oxtrail never answers capturePerformance.network_timing, so posthog-ios sends no requests and the player lists none.
test.fixme("posthog-ios on a simulator: the recording lists sentry-cocoa's report of the failed checkout as a network request", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(1_200_000);
  await shopOnSimulator(page, baseURL ?? local);
  await expectRecording(page, { email, sentBy: "posthog-ios" });
  const requests = page.getByRole("list", { name: "Network requests" }).getByRole("listitem");
  await expect(requests.filter({ hasText: /\/api\/\d+\/envelope\// })).toHaveCount(1);
});
