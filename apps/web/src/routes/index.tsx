import { buttonVariants } from "@oxtrail/ui/components/button";
import { cn } from "@oxtrail/ui/lib/utils";
import { createFileRoute } from "@tanstack/react-router";

import { REPOSITORY } from "../site";

export const Route = createFileRoute("/")({
  component: Landing,
});

const PLANNED = [
  {
    title: "Product analytics",
    text: "Events, persons, trends, funnels, retention, saved insights and dashboards.",
  },
  {
    title: "Web analytics",
    text: "Visitors, pages, referrers, devices, countries and web vitals.",
  },
  {
    title: "Error tracking",
    text: "Exceptions grouped into issues, with source maps uploaded by PostHog's CLI.",
  },
  {
    title: "Logs",
    text: "OpenTelemetry logs, with search and live tail.",
  },
];

const RUN = `cargo run -- project create "My app"   # prints a phc_ project token
cargo run                              # serves on port 8000`;

const INIT = `posthog.init("<project token>", {
  api_host: "https://oxtrail.example.com",
});`;

function Landing() {
  return (
    <div className="mx-auto max-w-5xl px-4">
      <section className="py-16 sm:py-24">
        <p className="text-sm text-muted-foreground">Early development · MIT licensed</p>
        <h1 className="mt-3 max-w-3xl text-4xl font-semibold tracking-tight text-balance sm:text-5xl">
          Product analytics, errors and logs in one binary
        </h1>
        <p className="mt-6 max-w-2xl text-lg text-muted-foreground">
          Oxtrail is a self-hosted backend for PostHog&apos;s official SDKs. Keep your app&apos;s
          tracking code as it is, point the SDK at your own server, and keep the data in one
          database file.
        </p>
        <div className="mt-8 flex flex-wrap gap-3">
          <a href={REPOSITORY} className={cn(buttonVariants({ size: "lg" }), "h-10 px-4 text-sm")}>
            View on GitHub
          </a>
          <a
            href="#run"
            className={cn(buttonVariants({ variant: "outline", size: "lg" }), "h-10 px-4 text-sm")}
          >
            Run it
          </a>
        </div>
      </section>

      <section className="border-t py-12" aria-labelledby="today">
        <h2 id="today" className="text-2xl font-semibold">
          Today
        </h2>
        <p className="mt-3 max-w-2xl">
          Events from posthog-js and posthog-node arrive and are stored: both SDKs run unchanged
          against Oxtrail in its test suite. The SDKs for Android, iOS and Flutter speak the same
          protocol and are next to be tested. One Rust binary with an embedded database: no
          ClickHouse, Kafka or Redis to run.
        </p>
      </section>

      <section className="border-t py-12" aria-labelledby="planned">
        <h2 id="planned" className="text-2xl font-semibold">
          Planned for the first version
        </h2>
        <ul className="mt-6 grid gap-6 sm:grid-cols-2">
          {PLANNED.map(({ title, text }) => (
            <li key={title}>
              <h3 className="font-medium">{title}</h3>
              <p className="mt-1 text-muted-foreground">{text}</p>
            </li>
          ))}
        </ul>
        <p className="mt-6 text-muted-foreground">
          Then session replay, feature flags and surveys.
        </p>
      </section>

      <section className="border-t py-12" aria-labelledby="run">
        <h2 id="run" className="text-2xl font-semibold">
          Run it
        </h2>
        <p className="mt-3 max-w-2xl">
          From a clone of the repository, create a project and start the server:
        </p>
        <pre className="mt-4 overflow-x-auto border bg-muted p-4 text-sm">
          <code>{RUN}</code>
        </pre>
        <p className="mt-6 max-w-2xl">
          Then point your SDK at it, with the project token as its API key:
        </p>
        <pre className="mt-4 overflow-x-auto border bg-muted p-4 text-sm">
          <code>{INIT}</code>
        </pre>
      </section>
    </div>
  );
}
