import { Checkbox } from "@oxtrail/ui/components/checkbox";
import { Empty, EmptyDescription, EmptyHeader, EmptyTitle } from "@oxtrail/ui/components/empty";
import { Label } from "@oxtrail/ui/components/label";
import { NativeSelect, NativeSelectOption } from "@oxtrail/ui/components/native-select";
import { Link, createFileRoute, useNavigate } from "@tanstack/react-router";
import { useState } from "react";

import { LifecycleResult } from "@/components/insight-result";
import { Refusal } from "@/components/refusal";
import { SaveInsight } from "@/components/save-insight";
import { ApiError, type LifecycleRow, api } from "@/lib/api";
import { type DateRange, RANGES, describeQuery, oneOf, rangeLabel } from "@/lib/insights";
import {
  type LifecycleSearch,
  STATUSES,
  buildLifecycleQuery,
  parseLifecycleSearch,
  refusedField,
  shownStatuses,
} from "@/lib/lifecycle";
import { INTERVALS } from "@/lib/trends";

export const Route = createFileRoute("/_app/project/$projectId/insights/lifecycle")({
  head: () => ({ meta: [{ title: "Lifecycle · Oxtrail" }] }),
  validateSearch: parseLifecycleSearch,
  loaderDeps: ({ search }) => search,
  loader: async ({ params, deps }) => {
    const [events, dashboards] = await Promise.all([
      api.eventDefinitions(params.projectId),
      api.dashboards(params.projectId),
    ]);
    let rows: LifecycleRow[] | null = null;
    let error: string | null = null;
    try {
      rows = (
        await api.query<{ results: LifecycleRow[] }>(params.projectId, buildLifecycleQuery(deps))
      ).results;
    } catch (failure) {
      if (!(failure instanceof ApiError) || failure.status !== 400) throw failure;
      error = failure.message;
    }
    return {
      events: events.results.map((item) => item.name),
      dashboards: dashboards.results,
      rows,
      error,
    };
  },
  component: Lifecycle,
});

type Field = "event" | "range" | "interval";

function Lifecycle() {
  const { events, dashboards, rows, error } = Route.useLoaderData();
  const search = Route.useSearch();
  const answeredSearch = Route.useLoaderDeps();
  const { projectId } = Route.useParams();
  const navigate = useNavigate({ from: Route.fullPath });

  // The last answer and what it answered, kept on screen while a later query is refused.
  const [shown, setShown] = useState(rows ? { rows, search: answeredSearch } : null);
  if (rows && rows !== shown?.rows) setShown({ rows, search: answeredSearch });
  // The control last changed: a refusal that names none is shown beside it.
  const [changed, setChanged] = useState<Field>();

  /** Applies `change` to the latest search, so quick successive changes all count. */
  function update(field: Field | undefined, change: Partial<LifecycleSearch>) {
    if (field) setChanged(field);
    void navigate({ search: (previous: LifecycleSearch) => ({ ...previous, ...change }) });
  }

  function toggle(status: (typeof STATUSES)[number][0], visible: boolean) {
    void navigate({
      search: (previous: LifecycleSearch) => {
        const hidden = (previous.hidden ?? []).filter((item) => item !== status);
        return { ...previous, hidden: visible ? hidden : [...hidden, status] };
      },
    });
  }

  if (events.length === 0) {
    return (
      <Empty className="border">
        <EmptyHeader>
          <EmptyTitle>No events yet</EmptyTitle>
          <EmptyDescription>
            Point any PostHog SDK at this server with the project's token, from{" "}
            <Link to="/project/$projectId/settings" params={{ projectId }}>
              Settings
            </Link>
            , and its events show here.
          </EmptyDescription>
        </EmptyHeader>
      </Empty>
    );
  }

  const refused: Field | undefined = error
    ? ((refusedField(error) as Field | undefined) ?? changed ?? "event")
    : undefined;
  const invalid = (field: Field) =>
    refused === field ? { "aria-invalid": true, "aria-describedby": `${field}-error` } : {};
  const visible = shownStatuses(search.hidden);
  const shownQuery = shown ? buildLifecycleQuery(shown.search) : null;

  return (
    <div className="grid gap-6">
      <div className="flex flex-wrap items-start gap-3">
        <div className="grid gap-1">
          <Label htmlFor="event">Event</Label>
          <NativeSelect
            id="event"
            value={search.event}
            onChange={(change) => update("event", { event: change.target.value })}
            className="w-56"
            {...invalid("event")}
          >
            <NativeSelectOption value="">All events</NativeSelectOption>
            {[...new Set([...events, search.event].filter(Boolean))].map((name) => (
              <NativeSelectOption key={name} value={name}>
                {name}
              </NativeSelectOption>
            ))}
          </NativeSelect>
          {refused === "event" && error ? <Refusal id="event-error" message={error} /> : null}
        </div>
        <div className="grid gap-1">
          <Label htmlFor="range">Date range</Label>
          <NativeSelect
            id="range"
            value={search.range}
            onChange={(change) =>
              update("range", { range: oneOf(RANGES, change.target.value, "-30d") as DateRange })
            }
            className="w-40"
            {...invalid("range")}
          >
            {RANGES.map(([value, label]) => (
              <NativeSelectOption key={value} value={value}>
                {label}
              </NativeSelectOption>
            ))}
          </NativeSelect>
          {refused === "range" && error ? <Refusal id="range-error" message={error} /> : null}
        </div>
        <div className="grid gap-1">
          <Label htmlFor="interval">Interval</Label>
          <NativeSelect
            id="interval"
            value={search.interval}
            onChange={(change) =>
              update("interval", { interval: oneOf(INTERVALS, change.target.value, "day") })
            }
            className="w-32"
            {...invalid("interval")}
          >
            {INTERVALS.map(([value, label]) => (
              <NativeSelectOption key={value} value={value}>
                {label}
              </NativeSelectOption>
            ))}
          </NativeSelect>
          {refused === "interval" && error ? <Refusal id="interval-error" message={error} /> : null}
        </div>
        <fieldset className="grid gap-1">
          <legend className="mb-1 text-sm font-medium">Statuses shown</legend>
          <div className="flex h-8 flex-wrap items-center gap-4">
            {STATUSES.map(([status, label, meaning]) => (
              <div key={status} className="flex items-center gap-2" title={meaning}>
                <Checkbox
                  id={`status-${status}`}
                  checked={visible.includes(status)}
                  onCheckedChange={(checked) => toggle(status, checked)}
                />
                <Label htmlFor={`status-${status}`}>{label}</Label>
              </div>
            ))}
          </div>
        </fieldset>
      </div>

      {shown && shownQuery ? (
        <section aria-labelledby="chart-heading" className="grid gap-3 rounded-lg border p-4">
          <div>
            <h2 id="chart-heading" className="font-medium">
              {describeQuery(shownQuery)}
            </h2>
            <p className="text-sm text-muted-foreground">
              {rangeLabel(shown.search.range)}, by {shown.search.interval}. Each{" "}
              {shown.search.interval}'s users: new, returning after the {shown.search.interval}{" "}
              before, resurrecting after a gap, and dormant (below zero) after a{" "}
              {shown.search.interval} away.
            </p>
            {rows ? null : (
              <p className="text-sm text-muted-foreground">
                The last answer, until the query above is fixed.
              </p>
            )}
          </div>
          <LifecycleResult
            rows={shown.rows}
            shown={shownStatuses(shown.search.hidden)}
            label="Lifecycle"
          />
        </section>
      ) : null}

      {rows ? (
        <SaveInsight
          projectId={projectId}
          query={buildLifecycleQuery(search)}
          dashboards={dashboards}
        />
      ) : null}
    </div>
  );
}
