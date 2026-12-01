import PostHog from "posthog-react-native";

/** The shop's PostHog client, sending every event as soon as it's captured. */
export function connect(host: string, token: string) {
  return new PostHog(token, { host, flushAt: 1, flushInterval: 1_000 });
}

export function addToCart(posthog: PostHog) {
  posthog.capture("add_to_cart", { product: "Oxtrail mug", price: 12 });
}

export function signIn(posthog: PostHog, email: string) {
  posthog.identify(email, { email });
}
