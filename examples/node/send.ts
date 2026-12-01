// posthog-node, unchanged, sending to Oxtrail: OXTRAIL_HOST, OXTRAIL_TOKEN, and RUN_ID to tell runs apart.
import { PostHog } from "posthog-node";

const { OXTRAIL_HOST: host, OXTRAIL_TOKEN: token, RUN_ID: run = "manual" } = process.env;
if (!host || !token) {
  throw new Error("Set OXTRAIL_HOST to Oxtrail's address and OXTRAIL_TOKEN to a project token.");
}

const posthog = new PostHog(token, { host, flushAt: 1, flushInterval: 0 });
const errors: unknown[] = [];
posthog.on("error", (error) => errors.push(error));

const user = `node-${run}`;
posthog.identify({ distinctId: user, properties: { email: `${user}@example.com`, plan: "pro" } });
posthog.capture({
  distinctId: user,
  event: "order_placed",
  properties: { run_id: run, total: 42 },
});
await posthog.shutdown();

if (errors.length > 0) {
  console.error(errors);
  process.exit(1);
}
console.log(`sent as ${user}`);
