import { createHash } from "node:crypto";
import { type Page, expect } from "@playwright/test";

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

/** What one run of an example gets: `DISTINCT_ID` and where to send, through `oxtrailProxy` (`OXTRAIL_DELIVERED`). */
export type FlagsRun = (env: Record<string, string>) => Promise<void>;

/**
 * The check each example runs: both flags made in the portal, then the example as a new user reads them through
 * its SDK and captures `flags_read` (`rollout`, `variant`, `payload`); the hash says what it must get, and Events
 * must show it with a `$feature_flag_called` per flag. Then `ROLLOUT` is turned off in the list, and the next run reads it off.
 */
export async function expectFlagsReachApp(
  page: Page,
  baseURL: string,
  example: { name: string; property: string; value: string; run: FlagsRun },
) {
  expectPostHogsHash();
  const token = await createProject(page, `${example.name} flags`);
  const projectId = page.url().match(/\/project\/(\d+)\//)?.[1] ?? "";
  // Mobile SDKs ask for flags only once the remote config says the project has some.
  await createRolloutFlag(page);
  await startVariantFlag(page);
  await finishVariantFlag(page, example.property, example.value);

  const distinctId = `${example.name.toLowerCase().replaceAll(" ", "-")}-${Date.now().toString(36)}`;
  const variant = variantOf(VARIANT.key, distinctId, VARIANT.variants);
  const runExample = async (sends: Record<string, number>) => {
    const oxtrail = await oxtrailProxy(baseURL, { sends });
    try {
      await example.run({
        OXTRAIL_HOST: oxtrail.url,
        OXTRAIL_TOKEN: token,
        OXTRAIL_DELIVERED: oxtrail.delivered,
        DISTINCT_ID: distinctId,
      });
    } finally {
      await oxtrail.close();
    }
    // What the SDK really sent, for the report: its /flags requests and $feature_flag_called properties.
    console.log(`${example.name} /flags: ${JSON.stringify(oxtrail.flags())}`);
    for (const event of ["$feature_flag_called", "flags_read"]) {
      console.log(`${example.name} ${event}: ${JSON.stringify(oxtrail.sent(event))}`);
    }
    const asked = oxtrail.flags().filter(({ body }) => body?.distinct_id === distinctId);
    expect(asked.length, `${example.name} asked /flags as ${distinctId}`).toBeGreaterThan(0);
    return oxtrail.sent("flags_read");
  };

  const [sent] = await runExample({ flags_read: 1, $feature_flag_called: 2 });
  // The SDK decoded the payload /flags carries as JSON text: Events shows an object and a string alike.
  expect(sent?.payload, `${example.name} read the payload as JSON`).toEqual(ROLLOUT.payload);
  const [read] = await shownEvents(page, projectId, "flags_read", 1);
  expect(read?.rollout).toBe("true");
  expect(read?.variant).toBe(variant);
  expect(JSON.parse(read?.payload ?? "null")).toEqual(ROLLOUT.payload);
  const called = await shownEvents(page, projectId, "$feature_flag_called", 2);
  const responses = (key: string) =>
    called.filter((call) => call.$feature_flag === key).map((call) => call.$feature_flag_response);
  for (const [key, value] of [
    [ROLLOUT.key, "true"],
    [VARIANT.key, variant],
  ]) {
    expect(responses(key).length, `$feature_flag_called for ${key}`).toBeGreaterThan(0);
    expect(new Set(responses(key))).toEqual(new Set([value]));
  }

  await turnOff(page, ROLLOUT.key);
  await runExample({ flags_read: 1 });
  const [after] = await shownEvents(page, projectId, "flags_read", 2);
  expect(after?.rollout).toBe("false");
  expect(after?.variant).toBe(variant);
}
