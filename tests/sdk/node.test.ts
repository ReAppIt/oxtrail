import { PostHog } from "posthog-node";
import { expect, test } from "vite-plus/test";

// Set by tests/sdk_node.rs, which runs Oxtrail and reads back what it stored; each of its tests runs one test here.
const {
  OXTRAIL_HOST: host = "",
  OXTRAIL_TOKEN: token = "",
  OXTRAIL_PERSONAL_KEY: personalApiKey = "",
} = process.env;

test("posthog-node events reach Oxtrail", async () => {
  const errors: unknown[] = [];
  const client = new PostHog(token, { host, flushAt: 2, flushInterval: 0 });
  client.on("error", (error) => errors.push(error));

  client.capture({ distinctId: "user-1", event: "signed_up", properties: { plan: "free" } });
  client.capture({
    distinctId: "user-1",
    event: "$pageview",
    properties: { $current_url: "https://example.com/" },
  });
  client.identify({ distinctId: "user-1", properties: { email: "user@example.com" } });
  client.alias({ distinctId: "user-1", alias: "anonymous-1" });
  const flags = await client.getAllFlags("user-1");
  await client.shutdown();

  expect(errors).toEqual([]);
  expect(flags).toEqual({});
});

// The project has PostHog's consistency flags: `simple-flag` 45% with a payload, `multivariate-flag` 55%.
test("posthog-node reads flags from /flags", async () => {
  const errors: unknown[] = [];
  const client = new PostHog(token, { host, flushAt: 1, flushInterval: 0 });
  client.on("error", (error) => errors.push(error));

  expect(await client.getFeatureFlag("simple-flag", "distinct_id_1")).toBe(true);
  expect(await client.getFeatureFlag("multivariate-flag", "distinct_id_1")).toBe("second-variant");
  expect(await client.getFeatureFlagPayload("simple-flag", "distinct_id_1")).toEqual({ limit: 5 });
  expect(await client.getAllFlags("distinct_id_3")).toEqual({
    "simple-flag": false,
    "multivariate-flag": false,
  });
  await client.shutdown();

  expect(errors).toEqual([]);
});

// The project has a multivariate person flag, a group flag, a flag that depends on the first and a continuity
// flag (tests/sdk_node.rs). One client evaluates from /flags/definitions, the other asks /flags: 400 calls, 60 s.
test("posthog-node evaluates locally as /flags does", async () => {
  const errors: unknown[] = [];
  const local = new PostHog(token, { host, personalApiKey, flushAt: 100, flushInterval: 0 });
  const remote = new PostHog(token, { host, flushAt: 100, flushInterval: 0 });
  for (const client of [local, remote]) client.on("error", (error) => errors.push(error));
  expect(await local.waitForLocalEvaluationReady(5_000)).toBe(true);

  const compared = ["person-flag", "group-flag", "depends-on-person"];
  const seen: Record<string, Set<unknown>> = Object.fromEntries(
    compared.map((key) => [key, new Set()]),
  );
  let localMs = 0;
  let remoteMs = 0;
  for (let n = 0; n < 200; n++) {
    const options = {
      personProperties: {
        email: `user-${n}@${n % 3 ? "example.com" : "other.test"}`,
        age: 18 + (n % 40),
      },
      groups: { company: `company-${n % 50}` },
      groupProperties: {
        company: { plan: ["pro", "free", "enterprise"][n % 3], seats: (n * 7) % 100 },
      },
    };
    let started = performance.now();
    const here = await local.getAllFlags(`user-${n}`, { ...options, onlyEvaluateLocally: true });
    localMs += performance.now() - started;
    started = performance.now();
    const there = await remote.getAllFlags(`user-${n}`, options);
    remoteMs += performance.now() - started;
    for (const key of compared) {
      expect([n, key, here[key]]).toEqual([n, key, there[key]]);
      seen[key].add(here[key]);
    }
    expect(here).not.toHaveProperty("continuity-flag");
  }
  // Each flag gave more than one answer over the 200, so both sides of every rollout were compared.
  for (const key of compared) expect(seen[key].size, key).toBeGreaterThan(1);
  console.log(
    JSON.stringify({
      compared: 200 * compared.length,
      values: Object.fromEntries(compared.map((key) => [key, [...seen[key]]])),
      local_ms: Math.round(localMs),
      remote_ms: Math.round(remoteMs),
    }),
  );

  // posthog-node can't evaluate a continuity flag locally: it asks /flags, unless told not to.
  const continuity = { onlyEvaluateLocally: true, sendFeatureFlagEvents: false };
  expect(await local.getFeatureFlag("continuity-flag", "user-1", continuity)).toBeUndefined();
  const fallback = await local.getFeatureFlag("continuity-flag", "user-1");
  expect(fallback).toBe(await remote.getFeatureFlag("continuity-flag", "user-1"));
  expect(typeof fallback).toBe("boolean");

  await local.shutdown();
  await remote.shutdown();
  expect(errors).toEqual([]);
}, 60_000);
