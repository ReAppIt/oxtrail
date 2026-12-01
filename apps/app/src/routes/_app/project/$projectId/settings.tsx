import { createFileRoute, getRouteApi } from "@tanstack/react-router";

const project = getRouteApi("/_app/project/$projectId");

export const Route = createFileRoute("/_app/project/$projectId/settings")({
  head: () => ({ meta: [{ title: "Settings · Oxtrail" }] }),
  component: Settings,
});

function Settings() {
  const { project: current } = project.useLoaderData();
  const host = window.location.origin;
  return (
    <div className="grid max-w-3xl gap-8">
      <section aria-labelledby="token">
        <h2 id="token" className="text-lg font-semibold">
          Project token
        </h2>
        <p className="mt-1 text-sm text-muted-foreground">
          PostHog's SDKs send with this token as their API key. It's not a secret: it only allows
          sending events.
        </p>
        <code className="mt-3 block border bg-muted px-3 py-2 text-xs break-all">
          {current.api_token}
        </code>
      </section>
      <section aria-labelledby="setup">
        <h2 id="setup" className="text-lg font-semibold">
          Send events
        </h2>
        <p className="mt-1 text-sm text-muted-foreground">
          Use PostHog's official SDK unchanged, with this Oxtrail as its host.
        </p>
        <h3 className="mt-4 text-sm font-semibold">Web (posthog-js)</h3>
        <pre className="mt-2 overflow-x-auto border bg-muted px-3 py-2 text-xs">
          {`posthog.init("${current.api_token}", { api_host: "${host}" });`}
        </pre>
        <h3 className="mt-4 text-sm font-semibold">Node.js (posthog-node)</h3>
        <pre className="mt-2 overflow-x-auto border bg-muted px-3 py-2 text-xs">
          {`new PostHog("${current.api_token}", { host: "${host}" });`}
        </pre>
      </section>
    </div>
  );
}
