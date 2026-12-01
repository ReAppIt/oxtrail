// posthog-js from npm, unchanged, sending to Oxtrail. The address and token come from
// VITE_OXTRAIL_HOST and VITE_OXTRAIL_TOKEN, or from ?host= and ?token= (the portal tests set those).
import posthog from "posthog-js";
import { StrictMode } from "react";
import { createRoot } from "react-dom/client";

import { App } from "./App";

const params = new URLSearchParams(window.location.search);
const host = params.get("host") ?? import.meta.env.VITE_OXTRAIL_HOST;
const token = params.get("token") ?? import.meta.env.VITE_OXTRAIL_TOKEN;

if (host && token) {
  posthog.init(token, { api_host: host });
}

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <App configured={Boolean(host && token)} />
  </StrictMode>,
);
