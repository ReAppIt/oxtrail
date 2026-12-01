import posthog from "posthog-js";
import { type FormEvent, useState } from "react";

export function App({ configured }: { configured: boolean }) {
  const [cart, setCart] = useState(0);
  const [user, setUser] = useState<string>();

  function addToCart() {
    setCart((count) => count + 1);
    posthog.capture("add_to_cart", { product: "Oxtrail mug", price: 12 });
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
