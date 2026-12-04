import posthog, { type FeatureFlagResult } from "posthog-js";
import { useEffect, useState } from "react";

/** Every flag Oxtrail gives this visitor, each read as an app reads it, which reports the call. */
export function Flags() {
  const [flags, setFlags] = useState<FeatureFlagResult[]>();

  useEffect(
    () =>
      posthog.onFeatureFlags(() =>
        setFlags(
          posthog
            .getAllFeatureFlags()
            .map((flag) => posthog.getFeatureFlagResult(flag.key) ?? flag),
        ),
      ),
    [],
  );

  return (
    <section
      aria-labelledby="flags-heading"
      style={{ fontFamily: "system-ui", maxWidth: 480, margin: "0 auto", padding: "0 1rem" }}
    >
      <h2 id="flags-heading">Feature flags</h2>
      {flags === undefined ? (
        <p>Loading flags…</p>
      ) : flags.length === 0 ? (
        <p>No flags for you.</p>
      ) : (
        <ul aria-label="Your flags">
          {flags.map((flag) => (
            <li key={flag.key}>
              <code>{flag.key}</code>: {flag.variant ?? (flag.enabled ? "on" : "off")}
              {flag.payload === undefined || flag.payload === null ? null : (
                <>
                  , payload <code>{JSON.stringify(flag.payload)}</code>
                </>
              )}
            </li>
          ))}
        </ul>
      )}
    </section>
  );
}
