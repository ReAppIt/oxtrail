import posthog from "posthog-js";
import { useState } from "react";

/** A second failure, reported to PostHog only: an issue of its own. */
export function Coupon() {
  const [failed, setFailed] = useState(false);

  function applyCoupon() {
    try {
      checkCoupon();
    } catch (error) {
      posthog.captureException(error);
      setFailed(true);
    }
  }

  return (
    <section
      style={{ fontFamily: "system-ui", maxWidth: 480, margin: "0 auto", padding: "0 1rem" }}
    >
      <button type="button" onClick={applyCoupon}>
        Apply coupon
      </button>
      {failed ? <p role="status">The coupon could not be checked: it was reported.</p> : null}
    </section>
  );
}

/** Stands for a coupon service that is down. */
function checkCoupon(): never {
  throw new Error("Coupon service unreachable");
}
