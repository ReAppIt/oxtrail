// posthog-node, unchanged, sending to Oxtrail: OXTRAIL_HOST, OXTRAIL_TOKEN, and RUN_ID to tell runs apart.
// USER_IP, if set, is the address of the user this server serves, sent as `$ip` for geolocation.
import { randomUUID } from "node:crypto";
import { PostHog } from "posthog-node";

const {
  OXTRAIL_HOST: host,
  OXTRAIL_TOKEN: token,
  RUN_ID: run = "manual",
  USER_IP: ip,
} = process.env;
if (!host || !token) {
  throw new Error("Set OXTRAIL_HOST to Oxtrail's address and OXTRAIL_TOKEN to a project token.");
}

// posthog-node turns geolocation off unless told otherwise: its own address says nothing about the user.
const posthog = new PostHog(token, { host, flushAt: 1, flushInterval: 0, disableGeoip: !ip });
const errors: unknown[] = [];
posthog.on("error", (error) => errors.push(error));

const user = `node-${run}`;
posthog.identify({ distinctId: user, properties: { email: `${user}@example.com`, plan: "pro" } });
// The user's company, as a B2B app groups its users; the order counts for the company too.
const company = "acme";
posthog.groupIdentify({
  groupType: "company",
  groupKey: company,
  properties: { name: "Acme" },
  distinctId: user,
});
posthog.capture({
  distinctId: user,
  event: "order_placed",
  groups: { company },
  properties: { run_id: run, total: 42, ...(ip ? { $ip: ip } : {}) },
});
if (ip) {
  // A page this server rendered for that user, in the session their browser's posthog-js started.
  posthog.capture({
    distinctId: user,
    event: "$pageview",
    properties: {
      $current_url: "https://shop.example/",
      $pathname: "/",
      $session_id: randomUUID(),
      $ip: ip,
    },
  });
}
await posthog.shutdown();

if (errors.length > 0) {
  console.error(errors);
  process.exit(1);
}
console.log(`sent as ${user}`);
