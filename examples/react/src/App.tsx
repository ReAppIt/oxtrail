import * as Sentry from "@sentry/react";
import posthog from "posthog-js";
import { type FormEvent, useState } from "react";

export function App({ configured }: { configured: boolean }) {
  const [cart, setCart] = useState(0);
  const [user, setUser] = useState<string>();
  const [failed, setFailed] = useState(false);

  function addToCart() {
    setCart((count) => count + 1);
    posthog.capture("add_to_cart", { product: "Oxtrail mug", price: 12 });
  }

  /** One error, reported to PostHog and to Sentry: both land in the same issue. */
  function failCheckout() {
    try {
      chargeCard();
    } catch (error) {
      console.error("Payment failed", error);
      posthog.captureException(error);
      Sentry.captureException(error);
      posthog.captureLog({
        body: "Payment failed",
        level: "error",
        attributes: { step: "checkout" },
      });
      setFailed(true);
    }
  }

  function signIn(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const email = new FormData(event.currentTarget).get("email");
    if (typeof email !== "string" || !email) return;
    posthog.identify(email, { email });
    setUser(email);
  }

  return (
    <main
      style={{ fontFamily: "system-ui", maxWidth: 480, margin: "2rem auto", padding: "0 1rem" }}
    >
      <h1>Example shop</h1>
      {configured ? null : (
        <p role="alert">Set VITE_OXTRAIL_HOST and VITE_OXTRAIL_TOKEN to send events.</p>
      )}
      <p>Oxtrail mug, 12 €</p>
      <button type="button" onClick={addToCart}>
        Add to cart
      </button>
      <p aria-live="polite">{cart === 0 ? "Your cart is empty." : `${cart} in your cart.`}</p>
      <button type="button" onClick={failCheckout}>
        Check out
      </button>
      {failed ? <p role="alert">The payment failed: it was reported.</p> : null}
      {user ? (
        <p>Signed in as {user}.</p>
      ) : (
        <form onSubmit={signIn}>
          <label htmlFor="email">Email</label>{" "}
          <input id="email" name="email" type="email" required />{" "}
          <button type="submit">Sign in</button>
        </form>
      )}
    </main>
  );
}

/** Stands for a payment provider that is down. */
function chargeCard(): never {
  throw new Error("Payment provider unreachable");
}
