import { Button } from "@oxtrail/ui/components/button";
import { Label } from "@oxtrail/ui/components/label";
import { NativeSelect, NativeSelectOption } from "@oxtrail/ui/components/native-select";
import { createFileRoute, useRouter } from "@tanstack/react-router";

import { type ErrorIssue, type FrameContext, type IssueStatus, api } from "@/lib/api";
import { formatTime, formatValue } from "@/lib/format";
import { oneOf } from "@/lib/insights";

import { ERROR_RANGES } from "./index";

/** A frame as the SDK sent it. */
type RawFrame = {
  function?: string;
  filename?: string;
  abs_path?: string;
  lineno?: number;
  colno?: number;
  in_app?: boolean;
};

/** A frame after resolution, as cymbal writes it. */
type ResolvedFrame = {
  raw_id?: string;
  mangled_name?: string;
  resolved_name?: string;
  source?: string;
  line?: number;
  column?: number;
  in_app?: boolean;
  resolved?: boolean;
  resolve_failure?: string;
};

type ExceptionItem = {
  type?: string;
  value?: string;
  stacktrace?:
    | { type: "resolved"; frames?: ResolvedFrame[] }
    | { type?: "raw"; frames?: RawFrame[] };
};

/** One frame as the page shows it. */
type Shown = {
  name: string;
  location: string;
  inApp: boolean;
  /** Why a frame from minified code shows as minified. */
  failure?: string;
  context?: FrameContext;
};

type ExceptionRelease = { version?: string; project?: string };

export const Route = createFileRoute("/_app/project/$projectId/errors/$issueId")({
  head: () => ({ meta: [{ title: "Error · Oxtrail" }] }),
  validateSearch: (
    search: Record<string, unknown>,
  ): { range: (typeof ERROR_RANGES)[number][0] } => ({
    range: oneOf(ERROR_RANGES, search.range, "-7d"),
  }),
  loaderDeps: ({ search }) => search,
  loader: async ({ params, deps }) => {
    const [issue, events, users, fingerprints] = await Promise.all([
      api.issue(params.projectId, params.issueId, deps.range),
      api.issueEvents(params.projectId, params.issueId, deps.range),
      api.users(),
      api.issueFingerprints(params.projectId, params.issueId),
    ]);
    const latest = events.results[0] ?? null;
    const rawIds = resolvedFrames(latest?.properties.$exception_list)
      .filter((frame) => frame.resolved && frame.raw_id)
      .map((frame) => frame.raw_id as string);
    const records =
      rawIds.length > 0
        ? (await api.stackFrames(params.projectId, [...new Set(rawIds)])).results
        : [];
    const contexts: Record<string, FrameContext> = {};
    for (const record of records) {
      if (record.context) contexts[record.raw_id] = record.context;
    }
    return {
      issue,
      latest,
      contexts,
      users: users.results,
      fingerprints: fingerprints.results,
    };
  },
  component: IssuePage,
});

/** Every frame of the resolved stack traces in an `$exception_list`. */
function resolvedFrames(list: unknown): ResolvedFrame[] {
  return ((list ?? []) as ExceptionItem[]).flatMap((exception) =>
    exception.stacktrace?.type === "resolved" ? (exception.stacktrace.frames ?? []) : [],
  );
}

/** The buttons for each status: their label and the change they send. */
const ACTIONS: Record<IssueStatus, [string, Record<string, string>][]> = {
  active: [
    ["Resolve", { status: "resolved" }],
    ["Resolve until next release", { status: "resolved", resolved_until: "new_release" }],
    ["Suppress", { status: "suppressed" }],
  ],
  resolved: [["Reopen", { status: "active" }]],
  suppressed: [["Stop suppressing", { status: "active" }]],
};

function statusText(issue: ErrorIssue) {
  switch (issue.status) {
    case "active":
      return "Active";
    case "suppressed":
      return "Suppressed: new occurrences are dropped";
    default:
      return issue.resolved_until === "new_release"
        ? "Resolved until the next release: an occurrence from a newer release reopens it"
        : "Resolved: a new occurrence reopens it";
  }
}

const numberFormat = new Intl.NumberFormat();

/** `name version`, a git commit shortened to 7 characters. */
function releaseText(release: ExceptionRelease) {
  const version = /^[0-9a-f]{40}$/.test(release.version ?? "")
    ? release.version?.slice(0, 7)
    : release.version;
  return [release.project, version].filter(Boolean).join(" ");
}

function IssuePage() {
  const { issue, latest, contexts, users, fingerprints } = Route.useLoaderData();
  const { projectId } = Route.useParams();
  const router = useRouter();

  async function change(body: Record<string, string>) {
    await api.updateIssue(projectId, issue.id, body);
    await router.invalidate();
  }

  async function assign(user: string) {
    await api.assignIssue(projectId, issue.id, user || null);
    await router.invalidate();
  }

  async function split(fingerprint: string) {
    await api.splitIssue(projectId, issue.id, [fingerprint]);
    await router.invalidate();
  }

  const exceptions = (latest?.properties.$exception_list ?? []) as ExceptionItem[];
  const release = latest?.properties.$exception_release as ExceptionRelease | undefined;

  return (
    <article className="grid grid-cols-[minmax(0,1fr)] gap-6">
      <div className="flex flex-wrap items-start justify-between gap-4">
        <div className="min-w-0">
          <h2 className="text-lg font-semibold">{issue.name ?? "Error"}</h2>
          <p className="break-words text-muted-foreground">{issue.description}</p>
          <p className="mt-1 text-sm">
            {statusText(issue)}
            {issue.severity ? ` · ${issue.severity} severity` : ""}
          </p>
        </div>
        <div className="flex flex-wrap items-end gap-2">
          <div className="grid gap-1">
            <Label htmlFor="issue-assignee">Assignee</Label>
            <NativeSelect
              id="issue-assignee"
              value={issue.assignee?.id ?? ""}
              onChange={(event) => void assign(event.target.value)}
              className="w-48"
            >
              <NativeSelectOption value="">Unassigned</NativeSelectOption>
              {users.map((user) => (
                <NativeSelectOption key={user.id} value={user.id}>
                  {user.name || user.email}
                </NativeSelectOption>
              ))}
            </NativeSelect>
          </div>
          {ACTIONS[issue.status].map(([label, body]) => (
            <Button key={label} variant="outline" onClick={() => void change(body)}>
              {label}
            </Button>
          ))}
        </div>
      </div>

      <dl className="grid grid-cols-2 gap-3 sm:grid-cols-4">
        {[
          ["Occurrences", numberFormat.format(issue.impact.occurrences)],
          ["Users", numberFormat.format(issue.impact.users)],
          ["First seen", issue.first_seen ? formatTime(issue.first_seen) : "—"],
          ["Last seen", issue.last_seen ? formatTime(issue.last_seen) : "—"],
        ].map(([term, value]) => (
          <div key={term} className="rounded-lg border p-3">
            <dt className="text-sm text-muted-foreground">{term}</dt>
            <dd className="font-medium">{value}</dd>
          </div>
        ))}
      </dl>

      <section aria-labelledby="fingerprints-heading" className="grid gap-2">
        <h3 id="fingerprints-heading" className="font-medium">
          Fingerprints
        </h3>
        <p className="text-sm text-muted-foreground">
          Exceptions with one of these fingerprints belong to this issue. Splitting one off moves
          it, and its occurrences, to a new issue.
        </p>
        <ul className="grid gap-2">
          {fingerprints.map((fingerprint) => (
            <li
              key={fingerprint.fingerprint}
              className="flex flex-wrap items-center justify-between gap-2 rounded-lg border p-3"
            >
              <span className="min-w-0 font-mono text-xs break-all">{fingerprint.fingerprint}</span>
              <span className="flex items-center gap-3 text-sm text-muted-foreground">
                First seen {formatTime(fingerprint.created_at)}
                <Button
                  variant="outline"
                  size="sm"
                  disabled={fingerprints.length < 2}
                  onClick={() => void split(fingerprint.fingerprint)}
                  aria-label={`Split off ${fingerprint.fingerprint}`}
                >
                  Split off
                </Button>
              </span>
            </li>
          ))}
        </ul>
      </section>

      {latest ? (
        <section aria-labelledby="latest-heading" className="grid grid-cols-[minmax(0,1fr)] gap-3">
          <h3 id="latest-heading" className="font-medium">
            Latest occurrence
          </h3>
          <p className="text-sm break-words text-muted-foreground">
            {formatTime(latest.timestamp)} · {latest.distinct_id}
            {latest.properties.$lib ? ` · ${formatValue(latest.properties.$lib)}` : ""}
            {latest.properties.$current_url
              ? ` · ${formatValue(latest.properties.$current_url)}`
              : ""}
          </p>
          {release ? (
            <p className="text-sm">
              Release <span className="font-mono break-all">{releaseText(release)}</span>
            </p>
          ) : null}
          {exceptions.map((exception, index) => (
            <StackTrace key={index} exception={exception} contexts={contexts} />
          ))}
        </section>
      ) : null}
    </article>
  );
}

/** The frames of one exception, as the page shows them, oldest first. */
function shownFrames(exception: ExceptionItem, contexts: Record<string, FrameContext>): Shown[] {
  const stack = exception.stacktrace;
  if (stack?.type === "resolved") {
    return (stack.frames ?? []).map((frame) => ({
      name: frame.resolved_name ?? frame.mangled_name ?? "?",
      location: `${frame.source ?? ""}${frame.line ? `:${frame.line}` : ""}${frame.column ? `:${frame.column}` : ""}`,
      inApp: frame.in_app !== false,
      failure: frame.resolved === false ? frame.resolve_failure : undefined,
      context: frame.raw_id ? contexts[frame.raw_id] : undefined,
    }));
  }
  return ((stack?.frames ?? []) as RawFrame[]).map((frame) => ({
    name: frame.function ?? "?",
    location: `${frame.filename || frame.abs_path || ""}${frame.lineno ? `:${frame.lineno}` : ""}${frame.colno ? `:${frame.colno}` : ""}`,
    inApp: frame.in_app !== false,
  }));
}

/** One exception, its frames newest first: where it was thrown at the top. */
function StackTrace({
  exception,
  contexts,
}: {
  exception: ExceptionItem;
  contexts: Record<string, FrameContext>;
}) {
  const frames = shownFrames(exception, contexts).reverse();
  const opened = frames.findIndex((frame) => frame.inApp && frame.context);
  return (
    <div className="grid grid-cols-[minmax(0,1fr)] gap-2 rounded-lg border p-3">
      <p className="font-mono text-sm break-words">
        <span className="font-semibold">{exception.type}</span>
        {exception.value ? `: ${exception.value}` : ""}
      </p>
      {frames.length === 0 ? (
        <p className="text-sm text-muted-foreground">No stack trace.</p>
      ) : (
        <ol
          className="grid grid-cols-[minmax(0,1fr)] gap-1 font-mono text-xs"
          aria-label={`${exception.type ?? "Error"} stack trace`}
        >
          {frames.map((frame, index) => (
            <li key={index} className={frame.inApp ? undefined : "text-muted-foreground"}>
              <span className="font-semibold">{frame.name}</span>{" "}
              <span className="break-all">{frame.location}</span>
              {frame.inApp ? "" : " (library)"}
              {frame.failure ? (
                <span className="block text-muted-foreground">Minified: {frame.failure}</span>
              ) : null}
              {frame.context ? (
                <SourceContext
                  context={frame.context}
                  label={`Source of ${frame.name} at ${frame.location}`}
                  open={index === opened}
                />
              ) : null}
            </li>
          ))}
        </ol>
      )}
    </div>
  );
}

/** The original source around a frame, its own line marked. */
function SourceContext({
  context,
  label,
  open,
}: {
  context: FrameContext;
  label: string;
  open: boolean;
}) {
  const lines = [...context.before, context.line, ...context.after];
  return (
    <details open={open} className="mt-1 mb-2">
      <summary className="cursor-pointer text-muted-foreground">Source</summary>
      <div className="mt-1 overflow-x-auto rounded-md border bg-muted">
        <ol aria-label={label} className="min-w-max py-1">
          {lines.map((line) => {
            const current = line.number === context.line.number;
            return (
              <li
                key={line.number}
                aria-current={current ? "location" : undefined}
                className={`flex gap-3 border-l-2 px-2 ${current ? "border-primary bg-background font-semibold" : "border-transparent"}`}
              >
                <span className="w-8 shrink-0 text-right text-muted-foreground select-none">
                  {line.number}
                </span>
                <code className="whitespace-pre">{line.line}</code>
              </li>
            );
          })}
        </ol>
      </div>
    </details>
  );
}
