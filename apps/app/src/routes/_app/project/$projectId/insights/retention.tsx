import { Label } from "@oxtrail/ui/components/label";
import { NativeSelect, NativeSelectOption } from "@oxtrail/ui/components/native-select";
import { createFileRoute, useNavigate } from "@tanstack/react-router";

import { RetentionResult } from "@/components/insight-result";
import { SaveInsight } from "@/components/save-insight";
import { ApiError, type RetentionRow, api } from "@/lib/api";
import { oneOf } from "@/lib/insights";

const PERIODS = [
  ["Day", "Day"],
  ["Week", "Week"],
  ["Month", "Month"],
] as const;

const KINDS = [
  ["retention_recurring", "Every time they did it"],
  ["retention_first_time", "The first time they did it"],
] as const;

const SPANS = [
  ["4", "4"],
  ["8", "8"],
  ["12", "12"],
] as const;

type Period = (typeof PERIODS)[number][0];
type Kind = (typeof KINDS)[number][0];
type Span = (typeof SPANS)[number][0];
type RetentionSearch = { start: string; back: string; period: Period; kind: Kind; span: Span };

export const Route = createFileRoute("/_app/project/$projectId/insights/retention")({
  head: () => ({ meta: [{ title: "Retention · Oxtrail" }] }),
  validateSearch: (search: Record<string, unknown>): RetentionSearch => ({
    start: typeof search.start === "string" ? search.start : "$pageview",
    back: typeof search.back === "string" ? search.back : "$pageview",
    period: oneOf(PERIODS, search.period, "Day"),
    kind: oneOf(KINDS, search.kind, "retention_recurring"),
    span: oneOf(SPANS, search.span, "8"),
  }),
  loaderDeps: ({ search }) => search,
  loader: async ({ params, deps }) => {
    const [events, dashboards] = await Promise.all([
      api.eventDefinitions(params.projectId),
      api.dashboards(params.projectId),
    ]);
    let rows: RetentionRow[] | null = null;
    let error: string | null = null;
    try {
      rows = (await api.query<{ results: RetentionRow[] }>(params.projectId, retentionQuery(deps)))
        .results;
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
  component: Retention,
});

function retentionQuery(search: RetentionSearch) {
  return {
    kind: "RetentionQuery",
    retentionFilter: {
      targetEntity: { id: search.start || null, type: "events" },
      returningEntity: { id: search.back || null, type: "events" },
      retentionType: search.kind,
      period: search.period,
      totalIntervals: Number(search.span),
    },
  };
}

function Retention() {
  const { events, dashboards, rows, error } = Route.useLoaderData();
  const search = Route.useSearch();
  const { projectId } = Route.useParams();
  const navigate = useNavigate({ from: Route.fullPath });

  /** Applies `change` to the latest search, so quick successive changes all count. */
  function update(
    change: Partial<RetentionSearch> | ((previous: RetentionSearch) => Partial<RetentionSearch>),
  ) {
    void navigate({
      search: (previous: RetentionSearch) => ({
        ...previous,
        ...(typeof change === "function" ? change(previous) : change),
      }),
    });
  }

  const eventOptions = (current: string) =>
    [...new Set([...events, current].filter(Boolean))].map((name) => (
      <NativeSelectOption key={name} value={name}>
        {name}
      </NativeSelectOption>
    ));
  const unit = search.period.toLowerCase();

  return (
    <div className="grid gap-6">
      <div className="flex flex-wrap items-end gap-3">
        <div className="grid gap-1">
          <Label htmlFor="start">Who did</Label>
          <NativeSelect
            id="start"
            value={search.start}
            onChange={(change) => update({ start: change.target.value })}
            className="w-56"
          >
            <NativeSelectOption value="">Any event</NativeSelectOption>
            {eventOptions(search.start)}
          </NativeSelect>
        </div>
        <div className="grid gap-1">
          <Label htmlFor="kind">Counting</Label>
          <NativeSelect
            id="kind"
            value={search.kind}
            onChange={(change) =>
              update({ kind: oneOf(KINDS, change.target.value, "retention_recurring") })
            }
            className="w-56"
          >
            {KINDS.map(([value, name]) => (
              <NativeSelectOption key={value} value={value}>
                {name}
              </NativeSelectOption>
            ))}
          </NativeSelect>
        </div>
        <div className="grid gap-1">
          <Label htmlFor="back">Came back to do</Label>
          <NativeSelect
            id="back"
            value={search.back}
            onChange={(change) => update({ back: change.target.value })}
            className="w-56"
          >
            <NativeSelectOption value="">Any event</NativeSelectOption>
            {eventOptions(search.back)}
          </NativeSelect>
        </div>
        <div className="grid gap-1">
          <Label htmlFor="period">Period</Label>
          <NativeSelect
            id="period"
            value={search.period}
            onChange={(change) => update({ period: oneOf(PERIODS, change.target.value, "Day") })}
            className="w-28"
          >
            {PERIODS.map(([value, name]) => (
              <NativeSelectOption key={value} value={value}>
                {name}
              </NativeSelectOption>
            ))}
          </NativeSelect>
        </div>
        <div className="grid gap-1">
          <Label htmlFor="span">Periods</Label>
          <NativeSelect
            id="span"
            value={search.span}
            onChange={(change) => update({ span: oneOf(SPANS, change.target.value, "8") })}
            className="w-24"
          >
            {SPANS.map(([value, name]) => (
              <NativeSelectOption key={value} value={value}>
                {name}
              </NativeSelectOption>
            ))}
          </NativeSelect>
        </div>
      </div>

      {error ? (
        <p
          role="alert"
          className="rounded-lg border border-destructive p-3 text-sm text-destructive"
        >
          {error}
        </p>
      ) : null}

      {rows ? (
        <section aria-labelledby="retention-heading" className="grid gap-3 rounded-lg border p-4">
          <div>
            <h2 id="retention-heading" className="font-medium">
              {search.start || "Any event"}, then {search.back || "any event"}
            </h2>
            <p className="text-sm text-muted-foreground">
              The share of each {unit}'s cohort that came back in each later {unit}.
            </p>
          </div>
          <RetentionResult rows={rows} label="Retention" />
        </section>
      ) : null}

      {rows ? (
        <SaveInsight projectId={projectId} query={retentionQuery(search)} dashboards={dashboards} />
      ) : null}
    </div>
  );
}
