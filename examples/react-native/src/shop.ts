import * as Sentry from "@sentry/react-native";
import PostHog from "posthog-react-native";

let shopRun = "";

/**
 * The shop's PostHog client, sending every event as soon as it's captured, each tagged `shop_run` = `run`.
 * With `replay`, a native build records screenshots once the project's remote config turns recording on.
 */
export function connect(host: string, token: string, { run = "manual", replay = false } = {}) {
  const client = new PostHog(token, {
    host,
    flushAt: 1,
    flushInterval: 1_000,
    logs: { serviceName: "react-native-shop", flushIntervalMs: 1_000 },
    enableSessionReplay: replay,
  });
  shopRun = run;
  void client.register({ shop_run: run });
  return client;
}

/**
 * Starts Sentry for errors only: no session updates, no performance tracing. An empty `dsn` leaves it off.
 * Resolves once Sentry's user is PostHog's distinct ID, which the client reads from its storage first.
 */
export async function startSentry(dsn: string, posthog: PostHog) {
  Sentry.init({ dsn, enableAutoSessionTracking: false, enableAutoPerformanceTracing: false });
  await posthog.ready();
  Sentry.setUser({ id: posthog.getDistinctId() });
}

/** A property of every JSON type, null included. */
export function addToCart(posthog: PostHog) {
  posthog.capture("add_to_cart", {
    product: "Oxtrail mug",
    price: 12,
    weight_kg: 0.5,
    in_stock: true,
    colours: ["orange", "black"],
    size: { height_cm: 9.5, handle: true },
    engraving: null,
  });
  posthog.captureLog({
    body: "Added to cart",
    level: "info",
    attributes: { product: "Oxtrail mug" },
  });
}

export function viewCart(posthog: PostHog) {
  void posthog.screen("Cart");
}

/** Always fails, as the payment provider is down: the failure goes to PostHog, to Sentry and to the console. */
export function checkOut(posthog: PostHog) {
  try {
    chargeCard();
  } catch (error) {
    const reason = error instanceof Error ? error.message : String(error);
    posthog.captureException(error);
    Sentry.captureException(error);
    posthog.captureLog({
      body: "Payment failed",
      level: "error",
      attributes: { reason },
    });
    console.error(`Payment failed: ${reason}`);
  }
}

export function signIn(posthog: PostHog, email: string) {
  posthog.identify(email, {
    $set: { email, plan: "pro" },
    $set_once: { signup_platform: "react-native" },
  });
  void posthog.register({ signed_in: true });
  Sentry.setUser({ id: posthog.getDistinctId() });
}

/** Signs `userId` in on the pro plan, as `signIn` does; resolves once posthog-react-native has their flags. */
export async function loadFlags(posthog: PostHog, userId: string) {
  await posthog.ready();
  // identify sends `$set` with its event only, not with the flags request it starts.
  posthog.setPersonPropertiesForFlags({ plan: "pro" }, false);
  posthog.identify(userId, { $set: { plan: "pro" } });
  await posthog.reloadFeatureFlagsAsync();
}

/** Reports the flags tests/e2e/flags.ts makes as `flags_read`: new-checkout's state and payload, button-color's variant. */
export function reportFlags(posthog: PostHog) {
  const rollout = posthog.getFeatureFlagResult("new-checkout");
  const variant = posthog.getFeatureFlagResult("button-color");
  posthog.capture("flags_read", {
    rollout: rollout?.enabled ?? false,
    variant: variant?.variant ?? null,
    payload: rollout?.payload ?? null,
  });
}

export function linkLoyaltyCard(posthog: PostHog, email: string) {
  posthog.alias(`loyalty-${email}`);
}

export function shopForCompany(posthog: PostHog) {
  posthog.group("company", "oxtrail", { name: "Oxtrail", plan: "enterprise", seats: 12 });
}

/** `reset` forgets the person, the group and the super properties: the run's tag goes back on. */
export async function signOut(posthog: PostHog) {
  await posthog.unregister("signed_in");
  posthog.captureLog({ body: "Signed out", level: "warn" });
  posthog.reset();
  await posthog.register({ shop_run: shopRun });
  Sentry.setUser({ id: posthog.getDistinctId() });
}

/** Stands for a payment provider that is down. */
function chargeCard(): never {
  throw new Error("Payment provider unreachable");
}
