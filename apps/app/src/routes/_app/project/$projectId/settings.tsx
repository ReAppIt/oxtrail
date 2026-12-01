import { Checkbox } from "@oxtrail/ui/components/checkbox";
import { Label } from "@oxtrail/ui/components/label";
import { createFileRoute, getRouteApi, useRouter } from "@tanstack/react-router";
import { useState } from "react";

import { type Project, api } from "@/lib/api";

const project = getRouteApi("/_app/project/$projectId");

export const Route = createFileRoute("/_app/project/$projectId/settings")({
  head: () => ({ meta: [{ title: "Settings · Oxtrail" }] }),
  component: Settings,
});

function Settings() {
  const { project: current } = project.useLoaderData();
  const host = window.location.origin;
  return (
    <div className="grid max-w-3xl grid-cols-[minmax(0,1fr)] gap-8">
      <section aria-labelledby="token">
        <h2 id="token" className="text-lg font-semibold">
          Project token
        </h2>
        <p className="mt-1 text-sm text-muted-foreground">
          PostHog's SDKs send with this token as their API key. It's not a secret: it only allows
          sending events.
        </p>
        <code className="mt-3 block rounded-md border bg-muted px-3 py-2 text-xs break-all">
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
        <pre className="mt-2 overflow-x-auto rounded-md border bg-muted px-3 py-2 text-xs">
          {`posthog.init("${current.api_token}", { api_host: "${host}" });`}
        </pre>
        <h3 className="mt-4 text-sm font-semibold">Node.js (posthog-node)</h3>
        <pre className="mt-2 overflow-x-auto rounded-md border bg-muted px-3 py-2 text-xs">
          {`new PostHog("${current.api_token}", { host: "${host}" });`}
        </pre>
      </section>
      <Replay project={current} />
      {current.sentry_number ? (
        <section aria-labelledby="sentry">
          <h2 id="sentry" className="text-lg font-semibold">
            Sentry DSN
          </h2>
          <p className="mt-1 text-sm text-muted-foreground">
            Sentry's SDKs send their errors here with this DSN; they join PostHog's in the same
            issues. Their other data is accepted and dropped.
          </p>
          <code className="mt-3 block rounded-md border bg-muted px-3 py-2 text-xs break-all">
            {dsn(host, current.api_token, current.sentry_number)}
          </code>
        </section>
      ) : null}
    </div>
  );
}

/** The project's session replay switches, saved as they change. */
function Replay({ project: current }: { project: Project }) {
  const router = useRouter();
  const [status, setStatus] = useState("");

  async function change(changes: Parameters<typeof api.updateProject>[1]) {
    setStatus("Saving…");
    try {
      await api.updateProject(current.id, changes);
      await router.invalidate();
      setStatus("Saved.");
    } catch (error) {
      setStatus(error instanceof Error ? error.message : "Not saved. Try again.");
    }
  }

  return (
    <section aria-labelledby="replay">
      <h2 id="replay" className="text-lg font-semibold">
        Session replay
      </h2>
      <p className="mt-1 text-sm text-muted-foreground">
        PostHog's SDKs record sessions when this is on: posthog-js records the page, the mobile SDKs
        send screenshots when their own session replay option is on too.
      </p>
      <div className="mt-3 grid gap-3">
        <div className="flex items-center gap-2">
          <Checkbox
            id="record-sessions"
            checked={current.session_recording_opt_in}
            onCheckedChange={(checked) => void change({ session_recording_opt_in: checked })}
          />
          <Label htmlFor="record-sessions">Record sessions</Label>
        </div>
        <div className="flex items-center gap-2">
          <Checkbox
            id="record-console"
            checked={current.capture_console_log_opt_in}
            onCheckedChange={(checked) => void change({ capture_console_log_opt_in: checked })}
          />
          <Label htmlFor="record-console">Keep browser console logs in recordings</Label>
        </div>
      </div>
      <p role="status" className="mt-2 text-sm text-muted-foreground">
        {status}
      </p>
    </section>
  );
}

/** `scheme://<token>@<host>/<number>`: the project token is the DSN's public key. */
function dsn(origin: string, token: string, number: number) {
  const url = new URL(origin);
  return `${url.protocol}//${token}@${url.host}/${number}`;
}
