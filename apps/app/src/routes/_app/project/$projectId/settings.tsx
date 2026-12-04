import { Button } from "@oxtrail/ui/components/button";
import { Checkbox } from "@oxtrail/ui/components/checkbox";
import { Label } from "@oxtrail/ui/components/label";
import { NativeSelect, NativeSelectOption } from "@oxtrail/ui/components/native-select";
import { createFileRoute, getRouteApi, useRouter } from "@tanstack/react-router";
import { useState } from "react";

import { GeoipAttribution } from "@/components/geoip";
import {
  type CountedPage,
  type GeoipDatabase,
  type Project,
  type RecordingRetention,
  type Release,
  type SymbolSet,
  api,
} from "@/lib/api";
import { formatTime } from "@/lib/format";

const project = getRouteApi("/_app/project/$projectId");

export const Route = createFileRoute("/_app/project/$projectId/settings")({
  head: () => ({ meta: [{ title: "Settings · Oxtrail" }] }),
  loader: async ({ params }) => {
    const [symbolSets, releases, geoip] = await Promise.all([
      api.symbolSets(params.projectId),
      api.releases(params.projectId),
      api.geoip(),
    ]);
    return { symbolSets, releases, geoip: geoip.database };
  },
  component: Settings,
});

function Settings() {
  const { project: current } = project.useLoaderData();
  const { user } = Route.useRouteContext();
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
        {user.is_admin ? <ResetToken project={current} /> : null}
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
      <Switches project={current} />
      <Geolocation />
      <section aria-labelledby="sentry">
        <h2 id="sentry" className="text-lg font-semibold">
          Sentry DSN
        </h2>
        <p className="mt-1 text-sm text-muted-foreground">
          Sentry's SDKs send their errors here with this DSN; they join PostHog's in the same
          issues. Their other data is accepted and dropped.
        </p>
        <code className="mt-3 block rounded-md border bg-muted px-3 py-2 text-xs break-all">
          {dsn(host, current.api_token, current.id)}
        </code>
      </section>
      <SourceMaps project={current} host={host} />
    </div>
  );
}

/** The `OXTRAIL_GEOIP_DB` database events get their country and city from, if any. */
function Geolocation() {
  const { geoip } = Route.useLoaderData();
  return (
    <section aria-labelledby="geolocation">
      <h2 id="geolocation" className="text-lg font-semibold">
        Geolocation
      </h2>
      {geoip ? (
        <GeoipInUse database={geoip} />
      ) : (
        <p className="mt-1 text-sm text-muted-foreground">
          Off. Set <code>OXTRAIL_GEOIP_DB</code> to a MaxMind-format <code>.mmdb</code> file, such
          as MaxMind GeoLite City or DB-IP Lite, and restart Oxtrail: events then get a country and
          city from the address they come from.
        </p>
      )}
    </section>
  );
}

function GeoipInUse({ database }: { database: GeoipDatabase }) {
  const built = new Date(database.build_epoch * 1000).toISOString();
  return (
    <div className="mt-1 grid gap-2">
      <p className="text-sm text-muted-foreground">
        Events get a country and city from <code>{database.database_type}</code>
        {database.description ? ` (${database.description})` : ""}, built {formatTime(built)}.
        Oxtrail reads the file again within an hour of it changing.
      </p>
      <GeoipAttribution database={database} />
    </div>
  );
}

const bytes = new Intl.NumberFormat(undefined, { maximumFractionDigits: 1 });

function formatBytes(size: number) {
  if (size < 1024) return `${size} B`;
  if (size < 1024 * 1024) return `${bytes.format(size / 1024)} KB`;
  return `${bytes.format(size / (1024 * 1024))} MB`;
}

/** `name version`, a git commit shortened to 7 characters. */
function releaseName(release: Release) {
  const version = /^[0-9a-f]{40}$/.test(release.version)
    ? release.version.slice(0, 7)
    : release.version;
  return `${release.project} ${version}`;
}

/** How to upload source maps with PostHog's CLI, and what has been uploaded. */
function SourceMaps({ project: current, host }: { project: Project; host: string }) {
  const { symbolSets, releases } = Route.useLoaderData();
  const router = useRouter();
  // Pages after the first, once "Show more" has loaded them.
  const [more, setMore] = useState<{ sets: SymbolSet[]; next: string | null } | null>(null);
  const [note, setNote] = useState("");
  const sets = [...symbolSets.results, ...(more?.sets ?? [])];
  const next = more ? more.next : symbolSets.next;

  async function showMore() {
    if (!next) return;
    const page: CountedPage<SymbolSet> = await api.nextCounted(next);
    setMore({ sets: [...(more?.sets ?? []), ...page.results], next: page.next });
  }

  async function remove(action: () => Promise<void>, done: string) {
    setNote("");
    try {
      await action();
      setMore(null);
      await router.invalidate();
      setNote(done);
    } catch (error) {
      setNote(error instanceof Error ? error.message : "Not deleted. Try again.");
    }
  }

  return (
    <section aria-labelledby="source-maps" className="grid grid-cols-[minmax(0,1fr)] gap-3">
      <div>
        <h2 id="source-maps" className="text-lg font-semibold">
          Source maps
        </h2>
        <p className="mt-1 text-sm text-muted-foreground">
          PostHog's CLI uploads a production build's source maps here, with a personal API key
          (Account → API keys) and this project's ID, {current.id}. Errors from the minified build
          then show the original file, line, function and source.
        </p>
      </div>
      <pre className="overflow-x-auto rounded-md border bg-muted px-3 py-2 text-xs">
        {`POSTHOG_CLI_HOST=${host} POSTHOG_CLI_PROJECT_ID=${current.id} \\
POSTHOG_CLI_API_KEY=phx_… npx @posthog/cli sourcemap process --directory dist`}
      </pre>

      <h3 className="text-sm font-semibold">Symbol sets ({symbolSets.count})</h3>
      {sets.length === 0 ? (
        <p className="text-sm text-muted-foreground">None uploaded yet.</p>
      ) : (
        <ul aria-label="Symbol sets" className="grid grid-cols-[minmax(0,1fr)] text-sm">
          {sets.map((set) => (
            <li
              key={set.id}
              className="flex flex-wrap items-start justify-between gap-2 border-b py-2 last:border-0"
            >
              <div className="min-w-0">
                <p className="font-mono text-xs break-all">{set.ref}</p>
                <p className="text-xs text-muted-foreground">
                  {set.failure_reason
                    ? `Can't be read: ${set.failure_reason}`
                    : set.has_uploaded_file
                      ? `Uploaded ${formatTime(set.created_at)}`
                      : "Upload not finished"}
                  {set.size !== null ? ` · ${formatBytes(set.size)}` : ""}
                  {set.release ? ` · ${releaseName(set.release)}` : ""}
                  {set.last_used ? ` · last used ${formatTime(set.last_used)}` : ""}
                </p>
              </div>
              <ConfirmDelete
                label={`Delete symbol set ${set.ref}`}
                question="Delete this symbol set? Errors from its build stay minified."
                onConfirm={() =>
                  remove(() => api.deleteSymbolSet(String(current.id), set.id), "Deleted.")
                }
              />
            </li>
          ))}
        </ul>
      )}
      {next ? (
        <div>
          <Button variant="outline" onClick={() => void showMore()}>
            Show more
          </Button>
        </div>
      ) : null}

      <h3 className="text-sm font-semibold">Releases ({releases.count})</h3>
      {releases.results.length === 0 ? (
        <p className="text-sm text-muted-foreground">None yet.</p>
      ) : (
        <ul aria-label="Releases" className="grid grid-cols-[minmax(0,1fr)] text-sm">
          {releases.results.map((release) => (
            <li
              key={release.id}
              className="flex flex-wrap items-start justify-between gap-2 border-b py-2 last:border-0"
            >
              <div className="min-w-0">
                <p className="font-mono text-xs break-all">{releaseName(release)}</p>
                <p className="text-xs text-muted-foreground">
                  Created {formatTime(release.created_at)}
                </p>
              </div>
              <ConfirmDelete
                label={`Delete release ${releaseName(release)}`}
                question="Delete this release and its symbol sets?"
                onConfirm={() =>
                  remove(() => api.deleteRelease(String(current.id), release.id), "Deleted.")
                }
              />
            </li>
          ))}
        </ul>
      )}
      <p aria-live="polite" className="text-sm text-muted-foreground">
        {note}
      </p>
    </section>
  );
}

/** A Delete button that asks once more. */
function ConfirmDelete({
  label,
  question,
  onConfirm,
}: {
  label: string;
  question: string;
  onConfirm: () => Promise<void>;
}) {
  const [confirming, setConfirming] = useState(false);
  if (!confirming) {
    return (
      <Button variant="outline" size="sm" aria-label={label} onClick={() => setConfirming(true)}>
        Delete
      </Button>
    );
  }
  return (
    <div className="flex flex-wrap items-center gap-2 text-xs">
      <span>{question}</span>
      <Button variant="destructive" size="sm" onClick={() => void onConfirm()}>
        Yes, delete
      </Button>
      <Button variant="outline" size="sm" onClick={() => setConfirming(false)}>
        Cancel
      </Button>
    </div>
  );
}

/** Asks once more, then gives the project a new token; the old one stops working at once. */
function ResetToken({ project: current }: { project: Project }) {
  const router = useRouter();
  const [confirming, setConfirming] = useState(false);
  const [note, setNote] = useState("");

  async function reset() {
    setNote("");
    try {
      await api.resetToken(current.id);
      await router.invalidate();
      setConfirming(false);
      setNote("The token was reset. The old one no longer works: give the SDKs the new one.");
    } catch (error) {
      setNote(error instanceof Error ? error.message : "Not reset. Try again.");
    }
  }

  return (
    <div className="mt-3 grid gap-2 text-sm">
      {confirming ? (
        <div className="flex flex-wrap items-center gap-2">
          <span>SDKs and Sentry DSNs that use this token stop sending at once. Reset it?</span>
          <Button variant="destructive" onClick={reset}>
            Yes, reset the token
          </Button>
          <Button variant="outline" onClick={() => setConfirming(false)}>
            Cancel
          </Button>
        </div>
      ) : (
        <div>
          <Button variant="outline" onClick={() => setConfirming(true)}>
            Reset token
          </Button>
        </div>
      )}
      <p aria-live="polite" className="text-muted-foreground">
        {note}
      </p>
    </div>
  );
}

const RECORDING_RETENTION: { value: RecordingRetention; label: string }[] = [
  { value: "30d", label: "30 days" },
  { value: "90d", label: "90 days" },
  { value: "1y", label: "1 year" },
  { value: "5y", label: "5 years" },
];

/** PostHog's logs retention presets; the API takes 14 or any multiple of 30 up to 2580. */
const LOGS_RETENTION_DAYS = [14, 30, 90, 360];

/** PostHog's `logsRetentionDaysLabel`. */
function logsRetentionLabel(days: number) {
  if (days === 360) return "1 year (360 days)";
  if (days % 30 === 0 && days / 30 > 12) return `${days / 30} months (${days} days)`;
  return `${days} days`;
}

/** Session replay and logs settings, saved as they change; one status line reports both. */
function Switches({ project: current }: { project: Project }) {
  const router = useRouter();
  const [status, setStatus] = useState("");
  const logsDays = current.logs_settings?.retention_days ?? 14;
  const logsOptions = LOGS_RETENTION_DAYS.includes(logsDays)
    ? LOGS_RETENTION_DAYS
    : [...LOGS_RETENTION_DAYS, logsDays].sort((a, b) => a - b);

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
    <>
      <section aria-labelledby="replay">
        <h2 id="replay" className="text-lg font-semibold">
          Session replay
        </h2>
        <p className="mt-1 text-sm text-muted-foreground">
          PostHog's SDKs record sessions when this is on: posthog-js records the page, the mobile
          SDKs send screenshots when their own session replay option is on too.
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
          <div className="flex flex-wrap items-center gap-2">
            <Label htmlFor="recording-retention">Keep recordings for</Label>
            <NativeSelect
              id="recording-retention"
              value={current.session_recording_retention_period}
              onChange={(event) =>
                void change({
                  session_recording_retention_period: event.target.value as RecordingRetention,
                })
              }
              className="w-32"
            >
              {RECORDING_RETENTION.map(({ value, label }) => (
                <NativeSelectOption key={value} value={value}>
                  {label}
                </NativeSelectOption>
              ))}
            </NativeSelect>
          </div>
        </div>
        <p className="mt-2 text-sm text-muted-foreground">
          A recording keeps the period it started with, counted from the start of its day (UTC).
          Oxtrail deletes it, with its views, within an hour of that.
        </p>
      </section>
      <section aria-labelledby="web-vitals">
        <h2 id="web-vitals" className="text-lg font-semibold">
          Web vitals
        </h2>
        <p className="mt-1 text-sm text-muted-foreground">
          posthog-js measures LCP, CLS, FCP and INP on web pages and sends them as{" "}
          <code>$web_vitals</code> events when this is on. Web analytics shows them.
        </p>
        <div className="mt-3 flex items-center gap-2">
          <Checkbox
            id="web-vitals-on"
            checked={current.autocapture_web_vitals_opt_in}
            onCheckedChange={(checked) => void change({ autocapture_web_vitals_opt_in: checked })}
          />
          <Label htmlFor="web-vitals-on">Capture web vitals</Label>
        </div>
      </section>
      <section aria-labelledby="surveys">
        <h2 id="surveys" className="text-lg font-semibold">
          Surveys
        </h2>
        <p className="mt-1 text-sm text-muted-foreground">
          The SDKs learn of running surveys from the project's config, which lists them only when
          this is on. A launch or a stop reaches apps within five minutes.
        </p>
        <div className="mt-3 flex items-center gap-2">
          <Checkbox
            id="surveys-on"
            checked={current.surveys_opt_in}
            onCheckedChange={(checked) => void change({ surveys_opt_in: checked })}
          />
          <Label htmlFor="surveys-on">Show surveys in your apps</Label>
        </div>
      </section>
      <section aria-labelledby="logs">
        <h2 id="logs" className="text-lg font-semibold">
          Logs
        </h2>
        <div className="mt-3 flex flex-wrap items-center gap-2">
          <Label htmlFor="logs-retention">Keep logs for</Label>
          <NativeSelect
            id="logs-retention"
            value={String(logsDays)}
            onChange={(event) =>
              void change({ logs_settings: { retention_days: Number(event.target.value) } })
            }
            className="w-48"
          >
            {logsOptions.map((days) => (
              <NativeSelectOption key={days} value={String(days)}>
                {logsRetentionLabel(days)}
              </NativeSelectOption>
            ))}
          </NativeSelect>
        </div>
        <p className="mt-2 text-sm text-muted-foreground">
          Oxtrail deletes logs older than this every hour, including logs it took before a change.
        </p>
        <p role="status" className="mt-2 text-sm text-muted-foreground">
          {status}
        </p>
      </section>
    </>
  );
}

/** `scheme://<token>@<host>/<number>`: the project token is the DSN's public key. */
function dsn(origin: string, token: string, number: number) {
  const url = new URL(origin);
  return `${url.protocol}//${token}@${url.host}/${number}`;
}
