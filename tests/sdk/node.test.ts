import { PostHog } from "posthog-node";
import { expect, test } from "vite-plus/test";

// Set by tests/sdk_node.rs, which runs Oxtrail and reads back what it stored; each of its tests runs one test here.
const { OXTRAIL_HOST: host = "", OXTRAIL_TOKEN: token = "" } = process.env;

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
