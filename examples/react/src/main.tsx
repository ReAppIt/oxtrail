// posthog-js and Sentry's React SDK from npm, unchanged, sending to Oxtrail. The address, token and DSN
// come from VITE_OXTRAIL_HOST, VITE_OXTRAIL_TOKEN and VITE_SENTRY_DSN, or ?host=, ?token= and ?dsn=;
// ?version= names the app's release, "examples-react" at that version; ?distinct_id= the visitor's ID.
import * as Sentry from "@sentry/react";
import posthog from "posthog-js";
// Session replay's recorder, bundled, so recording needs no script from a CDN.
import "posthog-js/dist/lazy-recorder";
// Web vitals' measuring, bundled too, for when the project's settings turn web vitals on.
import "posthog-js/dist/web-vitals-with-attribution";
// Surveys' renderer, bundled too, for when the project's settings turn surveys on.
import "posthog-js/dist/surveys";
import { StrictMode } from "react";
import { createRoot } from "react-dom/client";

import { App } from "./App";
import { Coupon } from "./Coupon";
import { Flags } from "./Flags";

const params = new URLSearchParams(window.location.search);
const host = params.get("host") ?? import.meta.env.VITE_OXTRAIL_HOST;
const token = params.get("token") ?? import.meta.env.VITE_OXTRAIL_TOKEN;

const dsn = params.get("dsn") ?? import.meta.env.VITE_SENTRY_DSN;
const version = params.get("version");
const distinctID = params.get("distinct_id");

if (host && token) {
  posthog.init(token, { api_host: host, bootstrap: distinctID ? { distinctID } : undefined });
  if (version) posthog.register({ $app_namespace: "examples-react", $app_version: version });
}
if (dsn) {
  Sentry.init({ dsn, release: version ? `examples-react@${version}` : undefined });
  // Sentry's user follows PostHog's distinct ID, identify included, so both SDKs' reports count one user.
  const shareUser = () => Sentry.setUser({ id: posthog.get_distinct_id() });
  shareUser();
  posthog.on("eventCaptured", shareUser);
}

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <App configured={Boolean(host && token)} />
    <Coupon />
    {host && token ? <Flags /> : null}
  </StrictMode>,
);
