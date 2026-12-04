// posthog-node asking Oxtrail's /flags for one user's flags, as a server would: OXTRAIL_HOST, OXTRAIL_TOKEN,
// and DISTINCT_ID, the user. It reports what it got as `flags_read`.
import { PostHog } from "posthog-node";

const { OXTRAIL_HOST: host, OXTRAIL_TOKEN: token, DISTINCT_ID: user } = process.env;
if (!host || !token || !user) {
  throw new Error("Set OXTRAIL_HOST, OXTRAIL_TOKEN and DISTINCT_ID.");
}

const posthog = new PostHog(token, { host, flushAt: 1, flushInterval: 0 });
const errors: unknown[] = [];
posthog.on("error", (error) => errors.push(error));

// The user's plan as this server knows it: conditions on it hold before the person is stored.
const personProperties = { plan: "pro" };
const rollout = await posthog.getFeatureFlagResult("new-checkout", user, { personProperties });
const variant = await posthog.getFeatureFlagResult("button-color", user, { personProperties });
posthog.capture({
  distinctId: user,
  event: "flags_read",
  properties: {
    rollout: rollout?.enabled ?? false,
    variant: variant?.variant,
    payload: rollout?.payload,
  },
});
await posthog.shutdown();

if (errors.length > 0) {
  console.error(errors);
  process.exit(1);
}
console.log(`read as ${user}: ${JSON.stringify({ rollout, variant })}`);
