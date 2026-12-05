import { randomUUID } from "node:crypto";
import { gunzipSync } from "node:zlib";

import { type Browser, type Page, type Request, expect } from "@playwright/test";

import { createProject, signIn, test } from "./admin.ts";
import {
  VARIANT,
  createRolloutFlag,
  expectPostHogsHash,
  finishVariantFlag,
  shownEvents,
  startVariantFlag,
  turnOff,
  variantOf,
} from "./flags.ts";
import { tab } from "./mobile-shop.ts";

test.use({ locale: "en-US" });

/** A visitor in examples/react who doesn't look automated, as posthog-js drops automated ones. */
async function visitor(browser: Browser) {
  const context = await browser.newContext();
  await context.addInitScript(() => {
    Object.defineProperty(navigator, "webdriver", { get: () => false });
    Object.defineProperty(navigator, "userAgentData", { get: () => undefined });
  });
  return { context, shop: await context.newPage() };
}

/** A posthog-js request's body as JSON: plain, gzipped, or base64 in a `data` form field. */
function bodyOf(request: Request): Record<string, unknown> | undefined {
  const raw = request.postDataBuffer();
  if (!raw) return undefined;
  const text = (raw[0] === 0x1f && raw[1] === 0x8b ? gunzipSync(raw) : raw).toString();
  const data = text.startsWith("data=") ? new URLSearchParams(text).get("data") : null;
  try {
    return JSON.parse(data ? Buffer.from(data, "base64").toString() : text) as Record<
      string,
      unknown
    >;
  } catch {
    return undefined;
  }
}

/** The example's line for flag `key`: "key: value, payload {…}". */
function flagLine(shop: Page, key: string) {
  return shop
    .getByRole("list", { name: "Your flags" })
    .getByRole("listitem")
    .filter({ hasText: `${key}:` });
}

test("feature flags: made in the portal, read by posthog-js, reported, turned off, refused", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(240_000); // the writer stores $feature_flag_called in batches
  expectPostHogsHash();
  const browser = page.context().browser()!;
  await signIn(page);
  const token = await createProject(page, "Flags");
  const projectId = page.url().match(/\/project\/(\d+)\//)?.[1] ?? "";
  const distinctId = `visitor-${randomUUID()}`;
  const shopUrl = `http://127.0.0.1:5174/?host=${encodeURIComponent(baseURL ?? "")}&token=${token}&distinct_id=${distinctId}&utm_campaign=spring-sale`;

  await tab(page, "Feature flags").click();
  await expect(page.getByText("No feature flags yet")).toBeVisible();

  // A boolean flag for everyone, with a JSON payload.
  await createRolloutFlag(page);
  const snippets = page.getByRole("region", { name: "Read it in your app" });
  await expect(snippets.locator("pre").first()).toContainText(`posthog.init("${token}"`);
  await expect(snippets.locator("pre").first()).toContainText(
    'posthog.getFeatureFlagResult("new-checkout")',
  );

  // Two variants at 50/50 for users whose first visit came from the spring campaign.
  await startVariantFlag(page);

  // Condition sets by keyboard: the focus follows the moved set, and the move is announced.
  await page.getByRole("button", { name: "Add condition set" }).click();
  await expect(page.getByLabel("Rollout, % of users of condition set 2")).toBeFocused();
  await page.getByRole("button", { name: "Move up condition set 2" }).press("Enter");
  await expect(page.getByRole("button", { name: "Move down condition set 1" })).toBeFocused();
  await expect(
    page.getByRole("status").filter({ hasText: "Condition set 2 moved to position 1 of 2." }),
  ).toHaveCount(1);
  await expect(page.getByLabel("Rollout, % of users of condition set 1")).toHaveValue("100");
  await page.getByRole("button", { name: "Remove condition set 2" }).press("Enter");
  await expect(page.getByRole("button", { name: "Add condition set" })).toBeFocused();

  await finishVariantFlag(page, "$initial_utm_campaign", "spring-sale");

  // posthog-js gets both, the variant the documented hash gives this visitor.
  const expected = variantOf(VARIANT.key, distinctId, VARIANT.variants);
  const { context, shop } = await visitor(browser);
  // What posthog-js asks /flags, logged as the mobile SDKs' requests are.
  const asked: { url: string; body: Record<string, unknown> | undefined }[] = [];
  shop.on("request", (request) => {
    if (new URL(request.url()).pathname.startsWith("/flags")) {
      asked.push({ url: request.url(), body: bodyOf(request) });
    }
  });
  await shop.goto(shopUrl);
  await expect(flagLine(shop, "new-checkout")).toHaveText(
    'new-checkout: on, payload {"theme":"dark","limit":5}',
    { timeout: 20_000 },
  );
  await expect(flagLine(shop, "button-color")).toHaveText(`button-color: ${expected}`);
  console.log(`posthog-js /flags: ${JSON.stringify(asked)}`);
  expect(
    asked.filter(({ body }) => body?.distinct_id === distinctId).length,
    `posthog-js asked /flags as ${distinctId}`,
  ).toBeGreaterThan(0);

  // Each read is reported as $feature_flag_called, with the value the visitor got.
  const calls = await shownEvents(page, projectId, "$feature_flag_called", 2);
  console.log(`posthog-js $feature_flag_called: ${JSON.stringify(calls)}`);
  expect(calls).toHaveLength(2);
  const reported = Object.fromEntries(calls.map((call) => [call.$feature_flag, call]));
  expect(reported["new-checkout"]?.$feature_flag_response).toBe("true");
  expect(JSON.parse(reported["new-checkout"]?.$feature_flag_payload ?? "")).toEqual({
    theme: "dark",
    limit: 5,
  });
  expect(reported["button-color"]?.$feature_flag_response).toBe(expected);

  // Turned off in the list: after a reload the example no longer gets it.
  await turnOff(page, "new-checkout");
  await shop.reload();
  await expect(flagLine(shop, "new-checkout")).toHaveCount(0, { timeout: 20_000 });
  await expect(flagLine(shop, "button-color")).toHaveText(`button-color: ${expected}`);

  // The condition now reads a property the visitor lacks: the flag is off for them.
  await page.getByRole("link", { name: "button-color" }).click();
  await page.getByRole("link", { name: "Edit" }).click();
  await page.getByLabel("Property of filter 1 of condition set 1").fill("plan");
  await page.getByLabel("Values of filter 1 of condition set 1").fill("pro");
  await page.getByRole("button", { name: "Save changes" }).click();
  await expect(page.getByText("Users where plan equals pro: 100% of them.")).toBeVisible();
  await shop.reload();
  await expect(flagLine(shop, "button-color")).toHaveText("button-color: off", {
    timeout: 20_000,
  });

  // The server's refusal is the check, shown at the variants table; what was typed stays.
  await page.getByRole("link", { name: "Edit" }).click();
  await page.getByLabel("Rollout percentage of variant 2").fill("40");
  await expect(page.getByText("Together: 90%. They must make 100%.")).toBeVisible();
  await page.getByRole("button", { name: "Save changes" }).click();
  const message = "Variant rollout percentages must sum to 100, got 90.";
  await expect(page.getByRole("alert").filter({ hasText: message })).toBeFocused();
  await expect(page.getByRole("group", { name: "Variants" })).toHaveAccessibleDescription(
    /Variant rollout percentages must sum to 100, got 90\./,
  );
  await expect(page.getByLabel("Rollout percentage of variant 2")).toHaveValue("40");
  await expect(page.getByLabel("Property of filter 1 of condition set 1")).toHaveValue("plan");

  // A teammate changes the rollout meanwhile: the save is refused as a conflict, and reloading keeps the split.
  await page.getByLabel("Rollout percentage of variant 1").fill("60");
  const teammate = await page.context().newPage();
  await teammate.goto(page.url().replace(/\/edit$/, ""));
  await teammate.getByLabel("Rollout, % of condition set 1").fill("50");
  const rolled = teammate.waitForResponse((response) =>
    response.url().endsWith("/set_release_condition_rollout/"),
  );
  await teammate.getByRole("button", { name: "Set rollout of condition set 1" }).click();
  expect((await rolled).ok()).toBe(true);
  await teammate.close();
  await page.getByRole("button", { name: "Save changes" }).click();
  const conflict = page.getByRole("alert").filter({ hasText: "someone else saved this flag" });
  await expect(conflict).toBeFocused();
  await expect(conflict).toContainText("updated by ann@example.com");
  await conflict.getByRole("button", { name: "Load the saved flag and keep my changes" }).click();
  await expect(page.getByLabel("Rollout, % of users of condition set 1")).toHaveValue("50");
  await expect(page.getByLabel("Rollout percentage of variant 1")).toHaveValue("60");
  await expect(page.getByLabel("Rollout percentage of variant 2")).toHaveValue("40");
  await page.getByRole("button", { name: "Save changes" }).click();
  await expect(page.getByText("Users where plan equals pro: 50% of them.")).toBeVisible();
  await expect(page.getByRole("row", { name: /^control/ })).toContainText("60%");
  await expect(page.getByRole("row", { name: /^test/ })).toContainText("40%");

  // A key Oxtrail doesn't have, read as an app reads one it expects: what posthog-js reports is logged.
  await shop.goto(`${shopUrl}&read_flag=no-such-flag`);
  await expect(shop.getByText("Read by key: no-such-flag: missing")).toBeVisible({
    timeout: 20_000,
  });
  const missing = [
    { key: "$feature_flag", value: "no-such-flag", operator: "exact", type: "event" },
  ];
  const reports = `/api/projects/${projectId}/events/?properties=${encodeURIComponent(JSON.stringify(missing))}`;
  let missingCalls: unknown[] = [];
  for (const until = Date.now() + 60_000; missingCalls.length === 0 && Date.now() < until;) {
    await new Promise((later) => setTimeout(later, 2_000));
    const answer = await page.request.get(reports);
    missingCalls = ((await answer.json()) as { results?: { properties: unknown }[] }).results ?? [];
  }
  console.log(
    `posthog-js $feature_flag_called for a missing flag: ${JSON.stringify(missingCalls)}`,
  );

  await context.close();
});
