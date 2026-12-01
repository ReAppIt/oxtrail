import { Button } from "@oxtrail/ui/components/button";
import { createFileRoute, useRouter } from "@tanstack/react-router";

import { type IssueStatus, api } from "@/lib/api";
import { formatTime, formatValue } from "@/lib/format";
import { oneOf } from "@/lib/insights";

import { ERROR_RANGES } from "./index";

type Frame = {
  function?: string;
  filename?: string;
  abs_path?: string;
  lineno?: number;
  colno?: number;
  in_app?: boolean;
};

type ExceptionItem = {
  type?: string;
  value?: string;
  stacktrace?: { frames?: Frame[] };
};

export const Route = createFileRoute("/_app/project/$projectId/errors/$issueId")({
  head: () => ({ meta: [{ title: "Error · Oxtrail" }] }),
  validateSearch: (
    search: Record<string, unknown>,
  ): { range: (typeof ERROR_RANGES)[number][0] } => ({
    range: oneOf(ERROR_RANGES, search.range, "-7d"),
  }),
  loaderDeps: ({ search }) => search,
  loader: async ({ params, deps }) => {
    const [issue, events] = await Promise.all([
      api.issue(params.projectId, params.issueId, deps.range),
      api.issueEvents(params.projectId, params.issueId, deps.range),
    ]);
    return { issue, latest: events.results[0] ?? null };
  },
  component: IssuePage,
});

const ACTIONS: Record<IssueStatus, [IssueStatus, string][]> = {
  active: [
    ["resolved", "Resolve"],
    ["suppressed", "Suppress"],
  ],
  resolved: [["active", "Reopen"]],
  suppressed: [["active", "Stop suppressing"]],
};

const STATUS_TEXT: Record<IssueStatus, string> = {
  active: "Active",
  resolved: "Resolved: a new occurrence reopens it",
  suppressed: "Suppressed: new occurrences are dropped",
};

const numberFormat = new Intl.NumberFormat();

function IssuePage() {
  const { issue, latest } = Route.useLoaderData();
  const { projectId } = Route.useParams();
  const router = useRouter();

  async function setStatus(status: IssueStatus) {
    await api.updateIssue(projectId, issue.id, { status });
    await router.invalidate();
  }

  const exceptions = (latest?.properties.$exception_list ?? []) as ExceptionItem[];

  return (
    <article className="grid gap-6">
      <div className="flex flex-wrap items-start justify-between gap-4">
        <div className="min-w-0">
          <h2 className="text-lg font-semibold">{issue.name ?? "Error"}</h2>
          <p className="break-words text-muted-foreground">{issue.description}</p>
          <p className="mt-1 text-sm">
            {STATUS_TEXT[issue.status]}
            {issue.severity ? ` · ${issue.severity} severity` : ""}
          </p>
        </div>
        <div className="flex gap-2">
          {ACTIONS[issue.status].map(([status, label]) => (
            <Button key={status} variant="outline" onClick={() => void setStatus(status)}>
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
          <div key={term} className="border p-3">
            <dt className="text-sm text-muted-foreground">{term}</dt>
            <dd className="font-medium">{value}</dd>
          </div>
        ))}
      </dl>

      {latest ? (
        <section aria-labelledby="latest-heading" className="grid gap-3">
          <h3 id="latest-heading" className="font-medium">
            Latest occurrence
          </h3>
          <p className="text-sm text-muted-foreground">
            {formatTime(latest.timestamp)} · {latest.distinct_id}
            {latest.properties.$lib ? ` · ${formatValue(latest.properties.$lib)}` : ""}
            {latest.properties.$current_url
              ? ` · ${formatValue(latest.properties.$current_url)}`
              : ""}
          </p>
          {exceptions.map((exception, index) => (
            <StackTrace key={index} exception={exception} />
          ))}
        </section>
      ) : null}
    </article>
  );
}

/** One exception, its frames newest first: where it was thrown at the top. */
function StackTrace({ exception }: { exception: ExceptionItem }) {
  const frames = [...(exception.stacktrace?.frames ?? [])].reverse();
  return (
    <div className="grid gap-2 border p-3">
      <p className="font-mono text-sm break-words">
        <span className="font-semibold">{exception.type}</span>
        {exception.value ? `: ${exception.value}` : ""}
      </p>
      {frames.length === 0 ? (
        <p className="text-sm text-muted-foreground">No stack trace.</p>
      ) : (
        <ol
          className="grid gap-1 font-mono text-xs"
          aria-label={`${exception.type ?? "Error"} stack trace`}
        >
          {frames.map((frame, index) => (
            <li
              key={index}
              className={frame.in_app === false ? "text-muted-foreground" : undefined}
            >
              <span className="font-semibold">{frame.function ?? "?"}</span>{" "}
              <span className="break-all">
                {frame.filename || frame.abs_path}
                {frame.lineno ? `:${frame.lineno}` : ""}
                {frame.colno ? `:${frame.colno}` : ""}
              </span>
              {frame.in_app === false ? " (library)" : ""}
            </li>
          ))}
        </ol>
      )}
    </div>
  );
}
