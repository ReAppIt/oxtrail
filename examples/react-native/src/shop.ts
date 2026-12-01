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

export function addToCart(posthog: PostHog) {
  posthog.capture("add_to_cart", { product: "Oxtrail mug", price: 12 });
  posthog.captureLog({
    body: "Added to cart",
    level: "info",
    attributes: { product: "Oxtrail mug" },
  });
}

export function signIn(posthog: PostHog, email: string) {
  posthog.identify(email, { email });
}
