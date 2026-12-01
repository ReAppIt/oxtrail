import { PostHog } from "posthog-node";
import { expect, test } from "vite-plus/test";

// Set by tests/sdk_node.rs, which runs Oxtrail and reads back what it stored.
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
