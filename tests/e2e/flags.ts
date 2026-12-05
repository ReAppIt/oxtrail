import { createHash } from "node:crypto";
import { type Page, expect, test } from "@playwright/test";

import { createProject } from "./admin.ts";
import { oxtrailProxy, tab } from "./mobile-shop.ts";

/** docs/compat/flags.md §1: SHA-1 of `<key>.<distinct id><salt>`, its first 15 hex digits over 0xfffffffffffffff. */
export function hash(key: string, distinctId: string, salt = "") {
  const hex = createHash("sha1").update(`${key}.${distinctId}${salt}`).digest("hex").slice(0, 15);
  return Number(BigInt(`0x${hex}`)) / Number(0xfffffffffffffffn);
}

/** The first variant whose cumulative share exceeds the user's variant hash. */
export function variantOf(key: string, distinctId: string, variants: [string, number][]) {
  const at = hash(key, distinctId, "variant");
  let cumulative = 0;
  for (const [variant, share] of variants) {
    cumulative += share / 100;
    if (at < cumulative) return variant;
  }
  throw new Error("The shares don't reach the hash.");
}

/** PostHog's own vector (flag_matching_utils.rs) checks the hash before it predicts anything. */
export function expectPostHogsHash() {
  expect(hash("multivariate-flag", "distinct_id_2", "variant")).toBe(0.06390106281412483);
}

/** The boolean flag every example reads: on for everyone, with a JSON payload. */
export const ROLLOUT = { key: "new-checkout", payload: { theme: "dark", limit: 5 } };
/** The variant flag every example reads: `control` and `test` at 50/50 for the users a condition picks. */
export const VARIANT = {
  key: "button-color",
  variants: [
    ["control", 50],
    ["test", 50],
  ] as [string, number][],
};

/** Creates `ROLLOUT` through the portal's form; leaves its page open. */
export async function createRolloutFlag(page: Page) {
  await tab(page, "Feature flags").click();
  await page.getByRole("link", { name: "New flag" }).click();
  await page.getByLabel("Key", { exact: true }).fill(ROLLOUT.key);
  await page.getByLabel("Description", { exact: true }).fill("The one-page checkout");
  await page.getByLabel("Payload while on").fill('{"theme": "dark", "limit": 5}');
  await page.getByLabel("Rollout, % of users of condition set 1").fill("100");
  await page.getByRole("button", { name: "Create flag" }).click();
  await expect(page.getByRole("heading", { name: ROLLOUT.key })).toBeVisible();
  await expect(page.getByText("Enabled: everyone.")).toBeVisible();
}

/** Opens the portal's form on a new `VARIANT`, its two variants seeded at 50/50. */
export async function startVariantFlag(page: Page) {
  await tab(page, "Feature flags").click();
  await page.getByRole("link", { name: "New flag" }).click();
  await page.getByLabel("Key", { exact: true }).fill(VARIANT.key);
  await page.getByLabel("Type", { exact: true }).selectOption("multivariate");
  await expect(page.getByLabel("Key of variant 1")).toHaveValue("control");
  await expect(page.getByLabel("Rollout percentage of variant 2")).toHaveValue("50");
}

/** Creates the flag `startVariantFlag` began, for every user whose person property `property` equals `value`. */
export async function finishVariantFlag(page: Page, property: string, value: string) {
  await page.getByLabel("Rollout, % of users of condition set 1").fill("100");
  await page.getByRole("button", { name: "Add property filter to condition set 1" }).click();
  const field = page.getByLabel("Property of filter 1 of condition set 1");
  await expect(field).toBeFocused();
  await field.fill(property);
  await page.getByLabel("Values of filter 1 of condition set 1").fill(value);
  await page.getByRole("button", { name: "Create flag" }).click();
  await expect(page.getByRole("heading", { name: VARIANT.key })).toBeVisible();
  await expect(
    page.getByText(`Users where ${property} equals ${value}: 100% of them.`),
  ).toBeVisible();
}

/** Turns flag `key` off with the list's switch, once the server has answered. */
export async function turnOff(page: Page, key: string) {
  await tab(page, "Feature flags").click();
  const enabled = page.getByRole("switch", { name: `Enabled: ${key}` });
  await expect(enabled).toBeChecked();
  const disabled = page.waitForResponse(
    (response) => response.url().endsWith("/disable/") && response.request().method() === "POST",
  );
  await enabled.click();
  expect((await disabled).ok()).toBe(true);
  await expect(enabled).not.toBeChecked();
  await expect(page.getByRole("status").filter({ hasText: `${key} is disabled.` })).toBeVisible();
}

/** Project `projectId`'s `event` events as its Events page shows them, newest first, once there are `atLeast`. */
export async function shownEvents(page: Page, projectId: string, event: string, atLeast: number) {
  await page.goto(`/project/${projectId}/events?event=${encodeURIComponent(event)}`);
  const rows = page.getByRole("button", { name: event, exact: true });
  await expect(async () => {
    await page.reload();
    await expect(rows.nth(atLeast - 1)).toBeVisible({ timeout: 1_000 });
  }).toPass({ timeout: 90_000 });
  const shown: Record<string, string>[] = [];
  for (const row of await rows.all()) {
    await row.click();
    const terms = page.locator(`[id="${await row.getAttribute("aria-controls")}"] dl > div`);
    await expect(terms.first()).toBeVisible();
    const pairs = await terms.evaluateAll((divs) =>
      divs.map((div) => [
        div.querySelector("dt")?.textContent ?? "",
        div.querySelector("dd")?.textContent ?? "",
      ]),
    );
    shown.push(Object.fromEntries(pairs));
  }
  return shown;
}

/** A project with both flags, made in the portal before any app starts, and a new user the hash gives a variant. */
async function flagsProject(page: Page, name: string, property: string, value: string) {
  expectPostHogsHash();
  const token = await createProject(page, `${name} flags`);
  const projectId = page.url().match(/\/project\/(\d+)\//)?.[1] ?? "";
  // Mobile SDKs ask for flags only once the remote config says the project has some.
  await createRolloutFlag(page);
  await startVariantFlag(page);
  await finishVariantFlag(page, property, value);
  const distinctId = `${name.toLowerCase().replaceAll(" ", "-")}-${Date.now().toString(36)}`;
  const variant = variantOf(VARIANT.key, distinctId, VARIANT.variants);
  return { name, token, projectId, distinctId, variant };
}

type FlagsProject = Awaited<ReturnType<typeof flagsProject>>;

/** What one launch sent through `oxtrail`, once it has accepted `sends` (events by name) or a minute has passed. */
async function launchSent(
  { name, distinctId }: FlagsProject,
  oxtrail: Awaited<ReturnType<typeof oxtrailProxy>>,
  launch: number,
  sends: Record<string, number>,
) {
  const missing = () =>
    Object.entries(sends)
      .filter(([event, count]) => oxtrail.sent(event).length < count)
      .map(([event, count]) => `${event} ${oxtrail.sent(event).length}/${count}`);
  for (const until = Date.now() + 60_000; missing().length > 0 && Date.now() < until;) {
    await new Promise((later) => setTimeout(later, 500));
  }
  // What the SDK really sent, for the report and CI's log: its /flags requests and its flag events.
  console.log(`${name} launch ${launch} /flags: ${JSON.stringify(oxtrail.flags())}`);
  for (const event of ["$feature_flag_called", "flags_read"]) {
    console.log(`${name} launch ${launch} ${event}: ${JSON.stringify(oxtrail.sent(event))}`);
  }
  expect(missing(), `${name} launch ${launch}: events Oxtrail has yet to accept`).toEqual([]);
  const flags = oxtrail.flags();
  const asked = flags.filter(({ body }) => body?.distinct_id === distinctId);
  expect(asked.length, `${name} launch ${launch} asked /flags as ${distinctId}`).toBeGreaterThan(0);
  const anonymous = flags.map(({ body }) => body?.$anon_distinct_id).filter(Boolean);
  return { flags, read: oxtrail.sent("flags_read"), anonymous: new Set(anonymous) };
}

/** Events shows the first read: `ROLLOUT` on with its payload, `VARIANT` as the hash says, a `$feature_flag_called` each. */
async function expectFlagsShown(page: Page, { projectId, variant }: FlagsProject) {
  const [read] = await shownEvents(page, projectId, "flags_read", 1);
  expect(read?.rollout, "flags_read's rollout").toBe("true");
  expect(read?.variant, "flags_read's variant").toBe(variant);
  expect(JSON.parse(read?.payload ?? "null"), "flags_read's payload").toEqual(ROLLOUT.payload);
  const called = await shownEvents(page, projectId, "$feature_flag_called", 2);
  const responses = (key: string) =>
    called.filter((call) => call.$feature_flag === key).map((call) => call.$feature_flag_response);
  for (const [key, value] of [
    [ROLLOUT.key, "true"],
    [VARIANT.key, variant],
  ]) {
    expect(responses(key).length, `$feature_flag_called for ${key}`).toBeGreaterThan(0);
    expect(new Set(responses(key)), `$feature_flag_response of ${key}`).toEqual(new Set([value]));
  }
}

/** One launch of an example: `env` names its user and where it sends (`oxtrailProxy`); `launch` is 1, then 2. */
export type FlagsRun = (env: Record<string, string>, launch: number) => Promise<void>;

/**
 * Both flags made in the portal; the example, as a new user, reads them through its SDK and captures `flags_read`, which
 * Events must show as the hash says, with a `$feature_flag_called` each. `ROLLOUT` is turned off in the list and the
 * next launch reads it off: a new install (`fresh`), or the same app with its data and cached flags (`kept`, on devices).
 */
export async function expectFlagsReachApp(
  page: Page,
  baseURL: string,
  example: {
    name: string;
    property: string;
    value: string;
    run: FlagsRun;
    relaunch?: "fresh" | "kept";
  },
) {
  const { name, relaunch = "fresh" } = example;
  const project = await test.step(`${name}: both flags made in the portal`, () =>
    flagsProject(page, name, example.property, example.value));
  // Both launches go through the same port: a device app is built with the proxy's address.
  let port = 0;
  const launch = async (n: number, sends: Record<string, number>) => {
    const oxtrail = await oxtrailProxy(baseURL, { sends, port });
    port = Number(new URL(oxtrail.url).port);
    try {
      const env = {
        OXTRAIL_HOST: oxtrail.url,
        OXTRAIL_TOKEN: project.token,
        OXTRAIL_DELIVERED: oxtrail.delivered,
        DISTINCT_ID: project.distinctId,
      };
      await example.run(env, n);
      return await launchSent(project, oxtrail, n, sends);
    } finally {
      await oxtrail.close();
    }
  };

  const first = await test.step(`${name}: the app reads both flags`, async () => {
    const sent = await launch(1, { flags_read: 1, $feature_flag_called: 2 });
    // The SDK decoded the payload /flags carries as JSON text: Events shows an object and a string alike.
    expect(sent.read[0]?.payload, `${name} read the payload as JSON`).toEqual(ROLLOUT.payload);
    return sent;
  });
  await test.step(`${name}: Events shows what the hash gives ${project.distinctId}`, () =>
    expectFlagsShown(page, project));
  await test.step(`${name}: ${ROLLOUT.key} turned off in the list`, () =>
    turnOff(page, ROLLOUT.key));
  const second =
    await test.step(`${name}: launched again (${relaunch}), the app reads it off`, async () => {
      const sent = await launch(2, { flags_read: 1 });
      const [after] = await shownEvents(page, project.projectId, "flags_read", 2);
      expect(after?.rollout, "flags_read's rollout once turned off").toBe("false");
      expect(after?.variant, "flags_read's variant once turned off").toBe(project.variant);
      const same = [...sent.anonymous].filter((id) => first.anonymous.has(id));
      if (relaunch === "fresh") expect(same, `${name}'s second run began as the first`).toEqual([]);
      else
        expect(
          same.length,
          `${name}'s second launch kept the first's anonymous id`,
        ).toBeGreaterThan(0);
      return sent;
    });
  return { first, second };
}
