import posthog from "posthog-js";
import { expect, test } from "vite-plus/test";
import { commands, page, userEvent } from "vite-plus/test/browser";
import type { SentEvent } from "./vite.config.ts";

declare module "vite-plus/test/browser" {
  interface BrowserCommands {
    watchOxtrail: () => Promise<{ host: string; token: string }>;
    /** `fromNpm`: the scripts posthog-js loaded through Oxtrail's redirect to npm. */
    oxtrailTraffic: () => Promise<{ sent: SentEvent[]; problems: string[]; fromNpm: string[] }>;
    /** Writes the events Oxtrail accepted to OXTRAIL_SENT, for tests/sdk_browser.rs to compare. */
    saveSentEvents: () => Promise<void>;
  }
}

const sentNames = async () => (await commands.oxtrailTraffic()).sent.map(({ event }) => event);

test("posthog-js events reach Oxtrail", async () => {
  const { host, token } = await commands.watchOxtrail();
  document.body.innerHTML = `<button>Buy</button>`;

  // Headless Chromium's user agent reads as a bot, whose events posthog-js drops.
  posthog.init(token, { api_host: host, opt_out_useragent_filter: true });
  posthog.identify("user-1", { email: "user@example.com" });
  posthog.capture("signed_up", { plan: "pro" });
  await userEvent.click(page.getByRole("button", { name: "Buy" }));
  await expect
    .poll(sentNames, { timeout: 15_000 })
    .toEqual(expect.arrayContaining(["$pageview", "$identify", "signed_up", "$autocapture"]));

  // What posthog-js does when the user leaves: $pageleave by sendBeacon. Fired by hand, since
  // the page has to stay open for Playwright to see the beacon.
  window.dispatchEvent(new Event("pagehide"));
  await expect.poll(sentNames).toContain("$pageleave");
  // Vitest unloads the page after the test; that beacon would reach Oxtrail unseen.
  posthog.opt_out_capturing();

  const traffic = await commands.oxtrailTraffic();
  expect(traffic.fromNpm).toContain("surveys.js");
  expect(traffic.problems).toEqual([]);
  await commands.saveSentEvents();
});

// The project has PostHog's consistency flags: `simple-flag` 45% with a payload, `multivariate-flag` 55%.
test("posthog-js reads flags from /flags", async () => {
  const { host, token } = await commands.watchOxtrail();
  posthog.init(token, {
    api_host: host,
    opt_out_useragent_filter: true,
    bootstrap: { distinctID: "distinct_id_1" },
  });
  await expect
    .poll(() => posthog.getFeatureFlag("multivariate-flag"), { timeout: 15_000 })
    .toBe("second-variant");
  expect(posthog.getFeatureFlag("simple-flag")).toBe(true);
  expect(posthog.getFeatureFlagPayload("simple-flag")).toEqual({ limit: 5 });
  expect(posthog.getFeatureFlagPayload("multivariate-flag")).toBe("blue");
  await expect.poll(sentNames, { timeout: 15_000 }).toContain("$feature_flag_called");
  posthog.opt_out_capturing();

  expect((await commands.oxtrailTraffic()).problems).toEqual([]);
});
