import * as Sentry from "@sentry/react-native";
import PostHog from "posthog-react-native";

/**
 * The shop's PostHog client, sending every event as soon as it's captured. With `replay`, a
 * native build records screenshots once the project's remote config turns recording on.
 */
export function connect(host: string, token: string, { replay = false } = {}) {
  return new PostHog(token, {
    host,
    flushAt: 1,
    flushInterval: 1_000,
    logs: { serviceName: "react-native-shop", flushIntervalMs: 1_000 },
    enableSessionReplay: replay,
  });
}

/** Starts Sentry for errors only: no session updates, no performance tracing. An empty `dsn` leaves it off. */
export function startSentry(dsn: string) {
  Sentry.init({ dsn, enableAutoSessionTracking: false, enableAutoPerformanceTracing: false });
}

export function addToCart(posthog: PostHog) {
  posthog.capture("add_to_cart", { product: "Oxtrail mug", price: 12 });
  posthog.captureLog({
    body: "Added to cart",
    level: "info",
    attributes: { product: "Oxtrail mug" },
  });
}

/** Always fails, as the payment provider is down: the failure goes to PostHog and to Sentry. */
export function checkOut(posthog: PostHog) {
  try {
    chargeCard();
  } catch (error) {
    posthog.captureException(error);
    Sentry.captureException(error);
  }
}

export function signIn(posthog: PostHog, email: string) {
  posthog.identify(email, { email });
}

/** Stands for a payment provider that is down. */
function chargeCard(): never {
  throw new Error("Payment provider unreachable");
}
