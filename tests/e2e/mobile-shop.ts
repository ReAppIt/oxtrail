import { spawn } from "node:child_process";
import { createServer, request } from "node:http";
import type { AddressInfo } from "node:net";
import { gunzipSync } from "node:zlib";
import { type Locator, type Page, expect } from "@playwright/test";

/** One run of a mobile example's shop: its headless runner and its maestro/shop.yaml tap the same buttons. */
export type ShopRun = {
  /** The `signup_platform` the shop sets once on the person. */
  platform: "android" | "ios" | "react-native" | "flutter";
  /** The `shop_run` super property on every event the shop sends through PostHog's SDK. */
  run: string;
  email: string;
  /** `$lib` and `$os` of PostHog's events. */
  lib: string;
  os: string;
  /** Properties PostHog's SDK adds to every event, besides `$lib`, `$os` and `$session_id`. */
  deviceProperties: string[];
  /** Whether `add_to_cart` carries `engraving: null`: only posthog-react-native sends a null property. */
  sendsNull: boolean;
  /** `$screen` events by `$screen_name`: the shop's "Cart" and those the SDK captures itself. */
  screens: Record<string, number>;
  /** The logs' `service.name`; unset when the SDK sends no logs. */
  service?: string;
  /** If the run began with Oxtrail unreachable: the proxy's `late()`, which must hold the first `add_to_cart`. */
  late?: Map<string, number>;
};

/** Events the shop captures itself, how many in one run. */
const SHOP_EVENTS = {
  add_to_cart: 3,
  $identify: 1,
  $create_alias: 1,
  $groupidentify: 1,
} as const;

export function tab(page: Page, name: string) {
  return page.getByRole("navigation", { name: "Project", exact: true }).getByRole("link", { name });
}

/** The Events tab filtered to `event`, reloaded until it lists exactly `count`, newest first. */
export async function eventRows(page: Page, event: string, count: number) {
  await tab(page, "Events").click();
  await page.getByLabel("Event name").fill(event);
  await page.getByRole("button", { name: "Filter" }).click();
  await expect(page).toHaveURL(/[?&]event=/);
  const rows = page
    .getByRole("row")
    .filter({ has: page.getByRole("button", { name: event, exact: true }) });
  await expect(async () => {
    await page.reload();
    await expect(rows).toHaveCount(count, { timeout: 2_000 });
  }).toPass({ timeout: 90_000 });
  return rows;
}

/** The `event` rows of a person's or a group's page. */
function listed(page: Page, event: string) {
  return page
    .getByRole("region", { name: "Events" })
    .getByRole("button", { name: event, exact: true });
}

/** Opens an events table row; returns each property's shown value by name. */
async function openProperties(row: Locator) {
  await row.getByRole("button").first().click();
  const details = row.locator("xpath=following-sibling::tr[1]");
  return (name: string) => details.locator(`dt:text-is("${name}") + dd`);
}

/** A trends table's totals by row name, as the page shows them. */
async function totals(page: Page) {
  const rows = page.getByRole("region", { name: "Trends as a table" }).locator("tbody tr");
  const pairs = await rows.evaluateAll((found) =>
    found.map((row) => [
      row.querySelector("th")?.textContent ?? "",
      Number(row.querySelector("td")?.textContent?.replaceAll(/\D/g, "")),
    ]),
  );
  return Object.fromEntries(pairs);
}

/** Opens Trends for `events`, total counts broken down by `breakdown`. */
async function trends(page: Page, events: string[], breakdown: string) {
  await tab(page, "Insights").click();
  await page
    .getByRole("navigation", { name: "Insights" })
    .getByRole("link", { name: "Trends" })
    .click();
  for (const [index, event] of events.entries()) {
    if (index > 0) await page.getByRole("button", { name: "Add series" }).click();
    await page.getByLabel(`Event ${index + 1}`).selectOption(event);
  }
  await page.getByLabel("Break down by").selectOption(breakdown);
}

/** Expects the trends table's totals to be `expected`, exactly; logs what it shows. */
async function expectTotals(page: Page, expected: Record<string, number>, what: string) {
  await expect(async () => {
    expect(await totals(page)).toEqual(expected);
  }).toPass({ timeout: 15_000 });
  console.log(`${what}: ${JSON.stringify(await totals(page))}`);
}

/**
 * Checks everything one run of the shop sent through PostHog's SDK, in the portal: each event counted by its
 * name and run, their properties, the person, the group, the screens, the sessions and the log lines.
 */
export async function expectShop(page: Page, shop: ShopRun) {
  const { run, email } = shop;

  // Newest first: after sign-out a new anonymous user's; signed in, in the company; anonymous, then identified.
  const carts = await eventRows(page, "add_to_cart", SHOP_EVENTS.add_to_cart);
  if (shop.late) {
    // Captured while down, accepted at least HELD_MS later: listed, by Oxtrail's clock, over a second before it answered.
    const first = carts.nth(2);
    const id = (await first.getByRole("button").first().getAttribute("aria-controls")) ?? "";
    const acceptedAt = shop.late.get(id.replace(/^event-/, ""));
    expect(acceptedAt, "the first add_to_cart, captured while Oxtrail was down").toBeDefined();
    const shown = Date.parse((await first.locator("time").getAttribute("datetime")) ?? "");
    expect(shown).toBeLessThan((acceptedAt ?? Number.NaN) - 1_000);
    console.log(
      `first add_to_cart listed ${(acceptedAt ?? 0) - shown} ms before Oxtrail's Date of its acceptance`,
    );
  }
  await expect(carts.nth(0).getByRole("link")).toHaveCount(0);
  await expect(carts.nth(1).getByRole("link", { name: email })).toBeVisible();
  await expect(carts.nth(2).getByRole("link", { name: email })).toBeVisible();

  const signedIn = await openProperties(carts.nth(1));
  await expect(signedIn("product")).toHaveText("Oxtrail mug");
  await expect(signedIn("price")).toHaveText("12");
  await expect(signedIn("weight_kg")).toHaveText("0.5");
  await expect(signedIn("in_stock")).toHaveText("true");
  await expect(signedIn("colours")).toHaveText('["orange","black"]');
  await expect(signedIn("size")).toHaveText('{"handle":true,"height_cm":9.5}');
  if (shop.sendsNull) await expect(signedIn("engraving")).toHaveText("—");
  else await expect(signedIn("engraving")).toHaveCount(0);
  await expect(signedIn("shop_run")).toHaveText(run);
  await expect(signedIn("signed_in")).toHaveText("true");
  await expect(signedIn("$groups")).toHaveText('{"company":"oxtrail"}');
  await expect(signedIn("$process_person_profile")).toHaveCount(0);
  await expect(signedIn("$lib")).toHaveText(shop.lib);
  await expect(signedIn("$os")).toHaveText(shop.os);
  await expect(signedIn("$session_id")).toHaveText(/^[0-9a-f-]{36}$/);
  for (const name of shop.deviceProperties) {
    await expect(signedIn(name), name).toHaveText(/\S/);
  }

  // `identified_only`: the anonymous events carry no person changes until identify.
  const anonymous = await openProperties(carts.nth(0));
  await expect(anonymous("shop_run")).toHaveText(run);
  await expect(anonymous("signed_in")).toHaveCount(0);
  await expect(anonymous("$groups")).toHaveCount(0);
  await expect(anonymous("$process_person_profile")).toHaveText("false");
  const beforeSignIn = await openProperties(carts.nth(2));
  await expect(beforeSignIn("$process_person_profile")).toHaveText("false");
  await expect(beforeSignIn("signed_in")).toHaveCount(0);

  // Every event of the shop's own, counted by its run tag; reset began a new session.
  await trends(page, Object.keys(SHOP_EVENTS), "shop_run");
  await expectTotals(
    page,
    Object.fromEntries(
      Object.entries(SHOP_EVENTS).map(([event, count]) => [`${event} – ${run}`, count]),
    ),
    "events by run",
  );
  await page.getByLabel("Measure 1").selectOption("Unique sessions");
  await expect(
    page
      .getByRole("region", { name: "Trends as a table" })
      .getByRole("row", { name: new RegExp(`^add_to_cart – ${run}`) })
      .getByRole("cell")
      .first(),
  ).toHaveText("2");

  await trends(page, ["$screen"], "$screen_name");
  await expectTotals(page, shop.screens, "screens");
  await trends(page, ["$screen"], "shop_run");
  const screens = Object.values(shop.screens).reduce((sum, count) => sum + count, 0);
  await expectTotals(page, { [run]: screens }, "screens by run");

  // The anonymous user before sign-in joined the person; the one after sign-out didn't.
  await eventRows(page, "add_to_cart", SHOP_EVENTS.add_to_cart);
  await carts.nth(1).getByRole("link", { name: email }).click();
  await expect(page.getByRole("heading", { name: email })).toBeVisible();
  await expect(page.getByText("Identified")).toBeVisible();
  const ids = page.locator("h3:text-is('Distinct IDs') + ul > li");
  await expect(ids).toHaveCount(3);
  await expect(ids.filter({ hasText: new RegExp(`^${email}$`) })).toHaveCount(1);
  await expect(ids.filter({ hasText: `loyalty-${email}` })).toHaveCount(1);
  await expect(page.locator('dt:text-is("email") + dd')).toHaveText(email);
  await expect(page.locator('dt:text-is("plan") + dd')).toHaveText("pro");
  await expect(page.locator('dt:text-is("signup_platform") + dd')).toHaveText(shop.platform);
  await expect(listed(page, "add_to_cart")).toHaveCount(2);
  // Sentry's user is PostHog's distinct ID: both reports of the failed checkout are the person's.
  await expect(listed(page, "$exception")).toHaveCount(2);

  await tab(page, "Groups").click();
  await expect(
    page
      .getByRole("navigation", { name: "Group types" })
      .getByRole("link", { name: "company(s)", exact: true }),
  ).toHaveAttribute("aria-current", "page");
  const group = page.getByRole("row", { name: /oxtrail/ });
  await expect(group).toContainText("Oxtrail");
  await group.getByRole("link", { name: "oxtrail" }).click();
  await expect(page.getByRole("heading", { name: "oxtrail" })).toBeVisible();
  await expect(page.locator('dt:text-is("name") + dd')).toHaveText("Oxtrail");
  await expect(page.locator('dt:text-is("plan") + dd')).toHaveText("enterprise");
  await expect(page.locator('dt:text-is("seats") + dd')).toHaveText("12");
  await expect(listed(page, "add_to_cart")).toHaveCount(1);

  if (shop.service) await expectLogs(page, shop.service);
}

/** The shop's log lines from `service`: three when added to the cart, the failed payment, the sign-out. */
export async function expectLogs(page: Page, service: string) {
  await tab(page, "Logs").click();
  await page.getByLabel("Service").selectOption(service);
  const lines = page.getByRole("list", { name: "Logs" }).getByRole("listitem");
  await expect(async () => {
    await page.reload();
    await expect(lines).toHaveCount(5, { timeout: 2_000 });
  }).toPass({ timeout: 60_000 });
  const added = lines.filter({ hasText: "Added to cart" });
  await expect(added).toHaveCount(3);
  for (const line of await added.all()) await expect(line).toContainText("info");
  await expect(lines.filter({ hasText: "Payment failed" })).toContainText("error");
  await expect(lines.filter({ hasText: "Signed out" })).toContainText("warn");
  await added.first().locator("summary").click();
  await expect(added.first().locator('dt:text-is("product") + dd')).toHaveText("Oxtrail mug");
  await expect(added.first().locator('dt:text-is("service.name") + dd')).toHaveText(service);
}

/** The SDK's own app lifecycle events of one launch on a device, the Home button and, if `resumed`, the return. */
export async function expectLifecycle(page: Page, { resumed = false } = {}) {
  await eventRows(page, "Application Installed", 1);
  await eventRows(page, "Application Backgrounded", 1);
  const opened = await eventRows(page, "Application Opened", resumed ? 2 : 1);
  if (!resumed) return;
  // Newest first: back from the background, then the launch.
  const back = await openProperties(opened.nth(0));
  await expect(back("from_background")).toHaveText("true");
  const launch = await openProperties(opened.nth(1));
  await expect(launch("from_background")).toHaveText("false");
}

/** What one headless run sends through PostHog's SDK at least: events by name, log lines by body. */
const SHOP_DELIVERY = {
  events: { ...SHOP_EVENTS, $screen: 1, $exception: 1 },
  logs: { "Added to cart": 3, "Payment failed": 1, "Signed out": 1 },
};

/** A capture batch (V1 or `/batch`), an OTLP/JSON log request or a `/flags` body, as far as the proxy reads them. */
type Sent = {
  batch?: { uuid?: string; event?: string; properties?: Record<string, unknown> }[];
  resourceLogs?: { scopeLogs?: { logRecords?: { body?: { stringValue?: string } }[] }[] }[];
  [field: string]: unknown;
};

/** How long Oxtrail stays unreachable after it first refuses an event, and after the runner first asks. */
const HELD_MS = 4_000;

/** A request body as JSON, gzipped or not; undefined when it is neither. */
function parsed(encoding: string | undefined, body: Buffer) {
  try {
    return JSON.parse((encoding === "gzip" ? gunzipSync(body) : body).toString()) as Sent;
  } catch {
    return undefined;
  }
}

/**
 * Oxtrail at `target` behind a proxy that answers event batches 503, as an unreachable server would, for `outageMs`
 * from the first, and `HELD_MS` past any event's first refusal and the runner's first ask. `delivered` answers
 * "delivered" once Oxtrail has accepted `sends` (events by name) and, with `logs`, the shop's log lines, else what
 * it still waits for: a runner asks it once it has captured everything, and until delivered. It listens on `port`, or
 * on any free one.
 */
export async function oxtrailProxy(
  target: string,
  {
    logs = false,
    outageMs = 0,
    port = 0,
    sends,
  }: { logs?: boolean; outageMs?: number; port?: number; sends: Record<string, number> },
) {
  const upstream = new URL(target);
  let downAt: number | undefined;
  let heldUntil = 0;
  let up = outageMs === 0;
  let askedWhileDown = false;
  let refused = 0;
  const refusedIds = new Set<string>();
  const late = new Map<string, number>();
  const events = new Map<string, { event: string; properties: Record<string, unknown> }>();
  const flags: { path: string; body: Sent | undefined }[] = [];
  const lines: string[] = [];
  const down = (now: number) => {
    up ||= downAt !== undefined && now - downAt >= outageMs && now >= heldUntil;
    return !up;
  };
  const accepted = (path: string, sent: Sent | undefined, answeredAt: number) => {
    for (const { uuid, event, properties = {} } of sent?.batch ?? []) {
      if (!uuid || !event) continue;
      events.set(uuid, { event, properties });
      // Captured before it was refused, or before the runner asked, which it does once it has captured everything.
      if ((refusedIds.has(uuid) || askedWhileDown) && !late.has(uuid)) late.set(uuid, answeredAt);
    }
    if (!path.startsWith("/i/v1/logs")) return;
    for (const resource of sent?.resourceLogs ?? []) {
      for (const scope of resource.scopeLogs ?? []) {
        for (const record of scope.logRecords ?? []) lines.push(record.body?.stringValue ?? "");
      }
    }
  };
  const waitingFor = () => {
    const names = [...events.values()].map(({ event }) => event);
    const expected = [
      ...Object.entries(sends).map(([name, count]) => [name, names, count] as const),
      ...(logs ? Object.entries(SHOP_DELIVERY.logs) : []).map(
        ([body, count]) => [body, lines, count] as const,
      ),
    ];
    return expected
      .map(([what, seen, count]) => [what, seen.filter((one) => one === what).length, count])
      .filter(([, got, count]) => got < count)
      .map(([what, got, count]) => `${what} ${got}/${count}`)
      .join(", ");
  };
  const server = createServer((incoming, answer) => {
    const path = incoming.url ?? "";
    if (path === "/e2e/delivered") {
      const now = Date.now();
      if (!askedWhileDown && down(now)) {
        askedWhileDown = true;
        heldUntil = Math.max(heldUntil, now + HELD_MS);
      }
      const waiting = waitingFor();
      answer.writeHead(200, { "Content-Type": "text/plain" });
      answer.end(waiting ? `Oxtrail has accepted ${waiting}` : "delivered");
      return;
    }
    const body: Buffer[] = [];
    incoming.on("data", (chunk: Buffer) => body.push(chunk));
    incoming.on("end", () => {
      const raw = Buffer.concat(body);
      const sent = parsed(incoming.headers["content-encoding"], raw);
      if (/^\/(flags|decide)\b/.test(path)) flags.push({ path, body: sent });
      const batch = /^\/(i\/v1\/analytics\/events|batch|e|capture)\b/.test(path);
      const now = Date.now();
      if (batch && down(now)) {
        downAt ??= now;
        refused += 1;
        for (const { uuid } of sent?.batch ?? []) {
          if (!uuid || refusedIds.has(uuid)) continue;
          refusedIds.add(uuid);
          heldUntil = Math.max(heldUntil, now + HELD_MS);
        }
        answer.writeHead(503, { "Content-Type": "text/plain", "Retry-After": "1" });
        answer.end("transient error, please retry");
        return;
      }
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
          // Oxtrail's own clock: the second it answered, as its `Date` header says.
          if (status < 300) accepted(path, sent, Date.parse(response.headers.date ?? ""));
          answer.writeHead(status, response.headers);
          response.pipe(answer);
        },
      );
      forwarded.on("error", () => answer.destroy());
      forwarded.end(raw);
    });
  });
  await new Promise<void>((listening) => server.listen(port, "127.0.0.1", listening));
  const url = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
  return {
    url,
    delivered: `${url}/e2e/delivered`,
    refused: () => refused,
    /** Events captured while Oxtrail was down and accepted after, by uuid: Oxtrail's `Date` when it accepted each. */
    late: () => new Map(late),
    /** The `/flags` and `/decide` requests the SDK made, with their bodies. */
    flags: () => [...flags],
    /** The properties of each event named `event` that Oxtrail accepted, in the order they came. */
    sent: (event: string) =>
      [...events.values()].filter((one) => one.event === event).map((one) => one.properties),
    close: () =>
      new Promise<void>((closed) => {
        server.closeAllConnections();
        server.close(() => closed());
      }),
  };
}

/** `url` on this machine as an Android emulator reaches it: the host's loopback is 10.0.2.2 there. */
export function onEmulator(url: string) {
  const reached = new URL(url);
  reached.hostname = "10.0.2.2";
  return reached.origin;
}

/** Runs `command` without blocking this process, whose proxies keep answering the app; rejects unless it exits 0. */
export function runCommand(
  command: string,
  args: string[],
  options: { cwd: string; env?: NodeJS.ProcessEnv; timeout: number },
) {
  return new Promise<void>((done, failed) => {
    const child = spawn(command, args, { ...options, stdio: "inherit" });
    child.on("error", failed);
    child.on("close", (code, signal) =>
      code === 0
        ? done()
        : failed(
            new Error(`${command} ${args.join(" ")} ended with ${signal ?? `exit code ${code}`}`),
          ),
    );
  });
}

/** `oxtrailProxy` for a shop run: down at first, at least 5 s; delivered once the shop's events and logs are. */
export function unreachableAtFirst(
  target: string,
  options: Partial<Parameters<typeof oxtrailProxy>[1]> = {},
) {
  return oxtrailProxy(target, {
    logs: true,
    outageMs: 5_000,
    sends: SHOP_DELIVERY.events,
    ...options,
  });
}

/**
 * The recording of the shop's first session, which identify made the person's; opens its player. Its taps
 * count there, or with `tapsAfterSignOut` in the anonymous recording after sign-out, whose player it ends on.
 */
export async function expectRecording(
  page: Page,
  shop: {
    email: string;
    sentBy: string | RegExp;
    consoleLine?: string;
    tapsAfterSignOut?: boolean;
  },
) {
  await tab(page, "Replays").click();
  const recordings = page.getByRole("row").filter({ has: page.getByRole("link") });
  // Newest first: the shopper's oldest recording is the first session, whatever the SDK names the next one's.
  const row = recordings.filter({ hasText: shop.email }).last();
  await expect(async () => {
    await page.reload();
    await expect(row).toBeVisible({ timeout: 1_000 });
  }).toPass({ timeout: 120_000 });
  await row.getByRole("link").click();
  await expect(page.locator("dt:text-is('Sent by') + dd")).toHaveText(shop.sentBy);
  await expect(page.frameLocator(".replay-screen iframe").locator("img").first()).toBeVisible();
  if (shop.consoleLine) {
    const line = page
      .getByRole("list", { name: "Console logs" })
      .getByRole("listitem")
      .filter({ has: page.getByText(shop.consoleLine, { exact: true }) });
    await expect(line).toHaveCount(1);
    await expect(line).toContainText("error");
  }
  if (shop.tapsAfterSignOut) {
    // The anonymous session after sign-out: the newest recording without the shopper's email.
    await page.getByRole("link", { name: "All recordings" }).click();
    const anonymous = recordings.filter({ hasNotText: shop.email }).first();
    await expect(async () => {
      await page.reload();
      await expect(anonymous).toBeVisible({ timeout: 1_000 });
    }).toPass({ timeout: 60_000 });
    await anonymous.getByRole("link").click();
    await expect(page.locator("dt:text-is('Sent by') + dd")).toHaveText(shop.sentBy);
  }
  // Maestro's taps are touches the SDK records.
  const touches = page.locator("dt:text-is('Clicks and keypresses') + dd");
  await expect(async () => {
    await page.reload();
    await expect(touches).toHaveText(/^[1-9]\d* clicks/, { timeout: 1_000 });
  }).toPass({ timeout: 60_000 });
  console.log(`recording: ${await touches.textContent()}`);
}

/** Both reports of the failed checkout, in one issue or two, each issue one user; opens the first issue. */
export async function expectCheckoutReports(page: Page) {
  await tab(page, "Errors").click();
  const issues = page.getByRole("row").filter({ hasText: "Payment provider unreachable" });
  await expect(async () => {
    await page.reload();
    const counts = await issues.evaluateAll((found) =>
      found.map((row) => {
        const cells = row.querySelectorAll("td");
        return { occurrences: Number(cells[0]?.textContent), users: Number(cells[1]?.textContent) };
      }),
    );
    expect(counts.reduce((sum, issue) => sum + issue.occurrences, 0)).toBe(2);
    expect(counts.map((issue) => issue.users)).toEqual(counts.map(() => 1));
  }).toPass({ timeout: 60_000 });
  console.log(`the failed checkout's reports are in ${await issues.count()} issue(s)`);
  await issues.first().getByRole("link").click();
}

/**
 * From a new project's settings page: turns surveys on, then creates and launches a popover of a rating (1 to 5)
 * and an open question through the API. Returns its project id and survey id.
 */
export async function launchedSurvey(page: Page) {
  const project = /\/project\/(\d+)\//.exec(page.url())?.[1] ?? "";
  await page.getByRole("checkbox", { name: "Show surveys in your apps" }).click();
  await expect(page.getByRole("status").filter({ hasText: "Saved." })).toBeVisible();
  const created = await page.request.post(`/api/projects/${project}/surveys/`, {
    data: {
      name: "Mobile survey",
      type: "popover",
      questions: [
        { type: "rating", question: "How was it?", display: "number", scale: 5 },
        { type: "open", question: "What should we change?" },
      ],
    },
  });
  expect(created.ok()).toBe(true);
  const { id } = (await created.json()) as { id: string };
  const launched = await page.request.post(`/api/projects/${project}/surveys/${id}/launch/`, {
    data: {},
  });
  expect(launched.ok()).toBe(true);
  return { project, id };
}
