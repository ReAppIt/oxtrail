import { Button } from "@oxtrail/ui/components/button";
import { Empty, EmptyDescription, EmptyHeader, EmptyTitle } from "@oxtrail/ui/components/empty";
import { Label } from "@oxtrail/ui/components/label";
import { NativeSelect, NativeSelectOption } from "@oxtrail/ui/components/native-select";
import { Link, createFileRoute, useNavigate } from "@tanstack/react-router";

import { MAX_LINES, TrendsChart } from "@/components/trends-chart";
import { ApiError, type TrendsResponse, type TrendsRow, api } from "@/lib/api";

const MATHS = [
  ["total", "Total count"],
  ["dau", "Unique users"],
  ["weekly_active", "Weekly active users"],
  ["monthly_active", "Monthly active users"],
  ["unique_session", "Unique sessions"],
] as const;

const RANGES = [
  ["-24h", "Last 24 hours"],
  ["-7d", "Last 7 days"],
  ["-14d", "Last 14 days"],
  ["-30d", "Last 30 days"],
  ["-90d", "Last 90 days"],
  ["mStart", "This month"],
  ["all", "All time"],
] as const;

const INTERVALS = [
  ["hour", "Hour"],
  ["day", "Day"],
  ["week", "Week"],
  ["month", "Month"],
] as const;

const MAX_SERIES = 5;

type Math = (typeof MATHS)[number][0];
type Range = (typeof RANGES)[number][0];
type Interval = (typeof INTERVALS)[number][0];
/** `event` "" means all events. */
type Series = { event: string; math: Math };
type TrendsSearch = { series: Series[]; range: Range; interval: Interval; breakdown?: string };

function oneOf<T extends string>(
  options: readonly (readonly [T, string])[],
  value: unknown,
  fallback: T,
) {
  return options.find(([option]) => option === value)?.[0] ?? fallback;
}

function parseSeries(value: unknown): Series[] {
  const items = Array.isArray(value) ? value.slice(0, MAX_SERIES) : [];
  const series = items
    .filter((item): item is Record<string, unknown> => typeof item === "object" && item !== null)
    .map((item) => ({
      event: typeof item.event === "string" ? item.event : "",
      math: oneOf(MATHS, item.math, "total"),
    }));
  return series.length > 0 ? series : [{ event: "$pageview", math: "total" }];
}

export const Route = createFileRoute("/_app/project/$projectId/trends")({
  head: () => ({ meta: [{ title: "Trends · Oxtrail" }] }),
  validateSearch: (search: Record<string, unknown>): TrendsSearch => ({
    series: parseSeries(search.series),
    range: oneOf(RANGES, search.range, "-7d"),
    interval: oneOf(INTERVALS, search.interval, "day"),
    breakdown:
      typeof search.breakdown === "string" && search.breakdown ? search.breakdown : undefined,
  }),
  loaderDeps: ({ search }) => search,
  loader: async ({ params, deps }) => {
    const [events, properties] = await Promise.all([
      api.eventDefinitions(params.projectId),
      api.propertyDefinitions(params.projectId, "event"),
    ]);
    let result: TrendsResponse | null = null;
    let error: string | null = null;
    try {
      result = await api.query<TrendsResponse>(params.projectId, trendsQuery(deps));
    } catch (failure) {
      if (!(failure instanceof ApiError) || failure.status !== 400) throw failure;
      error = failure.message;
    }
    return {
      events: events.results.map((item) => item.name),
      properties: properties.results.map((item) => item.name),
      result,
      error,
    };
  },
  component: Trends,
});

function trendsQuery(search: TrendsSearch) {
  return {
    kind: "TrendsQuery",
    series: search.series.map((series) => ({
      kind: "EventsNode",
      event: series.event || null,
      math: series.math,
    })),
    dateRange: { date_from: search.range },
    interval: search.interval,
    ...(search.breakdown
      ? {
          breakdownFilter: {
            breakdowns: [{ property: search.breakdown, type: "event" }],
            breakdown_limit: MAX_LINES - 1,
          },
        }
      : {}),
  };
}

const BREAKDOWN_NAMES: Record<string, string> = {
  $$_posthog_breakdown_other_$$: "Other",
  $$_posthog_breakdown_null_$$: "None",
};

/** A row's name: its series, then its breakdown value when there is one. */
function rowName(row: TrendsRow, seriesNames: string[]) {
  const series = row.custom_name ?? seriesNames[row.order] ?? row.label;
  if (row.breakdown_value === undefined) return series;
  const parts = Array.isArray(row.breakdown_value) ? row.breakdown_value : [row.breakdown_value];
  const value = parts.map((part) => BREAKDOWN_NAMES[part] ?? part).join(" · ");
  return seriesNames.length > 1 ? `${series} – ${value}` : value;
}

const numberFormat = new Intl.NumberFormat();

function Trends() {
  const { events, properties, result, error } = Route.useLoaderData();
  const search = Route.useSearch();
  const { projectId } = Route.useParams();
  const navigate = useNavigate({ from: Route.fullPath });

  function update(change: Partial<TrendsSearch>) {
    void navigate({ search: { ...search, ...change } });
  }

  function updateSeries(index: number, change: Partial<Series>) {
    update({
      series: search.series.map((series, at) => (at === index ? { ...series, ...change } : series)),
    });
  }

  function changeRange(range: Range) {
    const interval =
      range === "-24h" ? "hour" : search.interval === "hour" ? "day" : search.interval;
    update({ range, interval });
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

  const rows = result?.results ?? [];
  const eventNames = search.series.map((series) => series.event || "All events");
  const names = rows.map((row) => rowName(row, eventNames));
  const range = RANGES.find(([value]) => value === search.range)?.[1];

  return (
    <div className="grid gap-6">
      <section aria-labelledby="series-heading" className="grid gap-3">
        <h2 id="series-heading" className="text-sm font-medium">
          Series
        </h2>
        {search.series.map((series, index) => (
          <div key={index} className="flex flex-wrap items-end gap-3">
            <div className="grid gap-1">
              <Label htmlFor={`event-${index}`}>Event {index + 1}</Label>
              <NativeSelect
                id={`event-${index}`}
                value={series.event}
                onChange={(change) => updateSeries(index, { event: change.target.value })}
                className="w-56"
              >
                <NativeSelectOption value="">All events</NativeSelectOption>
                {[...new Set([...events, series.event].filter(Boolean))].map((name) => (
                  <NativeSelectOption key={name} value={name}>
                    {name}
                  </NativeSelectOption>
                ))}
              </NativeSelect>
            </div>
            <div className="grid gap-1">
              <Label htmlFor={`math-${index}`}>Measure {index + 1}</Label>
              <NativeSelect
                id={`math-${index}`}
                value={series.math}
                onChange={(change) =>
                  updateSeries(index, { math: oneOf(MATHS, change.target.value, "total") })
                }
                className="w-48"
              >
                {MATHS.map(([value, label]) => (
                  <NativeSelectOption key={value} value={value}>
                    {label}
                  </NativeSelectOption>
                ))}
              </NativeSelect>
            </div>
            {search.series.length > 1 ? (
              <Button
                variant="outline"
                onClick={() => update({ series: search.series.filter((_, at) => at !== index) })}
              >
                Remove series {index + 1}
              </Button>
            ) : null}
          </div>
        ))}
        {search.series.length < MAX_SERIES ? (
          <div>
            <Button
              variant="outline"
              onClick={() => update({ series: [...search.series, { event: "", math: "total" }] })}
            >
              Add series
            </Button>
          </div>
        ) : null}
      </section>

      <div className="flex flex-wrap items-end gap-3">
        <div className="grid gap-1">
          <Label htmlFor="range">Date range</Label>
          <NativeSelect
            id="range"
            value={search.range}
            onChange={(change) => changeRange(oneOf(RANGES, change.target.value, "-7d"))}
            className="w-40"
          >
            {RANGES.map(([value, label]) => (
              <NativeSelectOption key={value} value={value}>
                {label}
              </NativeSelectOption>
            ))}
          </NativeSelect>
        </div>
        <div className="grid gap-1">
          <Label htmlFor="interval">Interval</Label>
          <NativeSelect
            id="interval"
            value={search.interval}
            onChange={(change) =>
              update({ interval: oneOf(INTERVALS, change.target.value, "day") })
            }
            className="w-32"
          >
            {INTERVALS.map(([value, label]) => (
              <NativeSelectOption key={value} value={value}>
                {label}
              </NativeSelectOption>
            ))}
          </NativeSelect>
        </div>
        <div className="grid gap-1">
          <Label htmlFor="breakdown">Break down by</Label>
          <NativeSelect
            id="breakdown"
            value={search.breakdown ?? ""}
            onChange={(change) => update({ breakdown: change.target.value || undefined })}
            className="w-48"
          >
            <NativeSelectOption value="">Nothing</NativeSelectOption>
            {[...new Set([...properties, search.breakdown ?? ""].filter(Boolean))].map((name) => (
              <NativeSelectOption key={name} value={name}>
                {name}
              </NativeSelectOption>
            ))}
          </NativeSelect>
        </div>
      </div>

      {error ? (
        <p role="alert" className="border border-destructive p-3 text-sm text-destructive">
          {error}
        </p>
      ) : null}

      {result ? (
        <section aria-labelledby="chart-heading" className="grid gap-3 border p-4">
          <div>
            <h2 id="chart-heading" className="font-medium">
              {eventNames.join(", ")}
            </h2>
            <p className="text-sm text-muted-foreground">
              {range}, by {search.interval}
              {search.breakdown ? `, by ${search.breakdown}` : ""}
            </p>
          </div>
          {rows.length === 0 ? (
            <p className="text-sm text-muted-foreground">No matching events in this range.</p>
          ) : (
            <>
              <TrendsChart rows={rows} names={names} />
              {rows.length > MAX_LINES ? (
                <p className="text-sm text-muted-foreground">
                  The chart shows the first {MAX_LINES} of {rows.length} rows; the table has them
                  all.
                </p>
              ) : null}
              <TrendsTable rows={rows} names={names} />
            </>
          )}
        </section>
      ) : null}
    </div>
  );
}

function TrendsTable({ rows, names }: { rows: TrendsRow[]; names: string[] }) {
  const labels = rows[0]?.labels ?? [];
  return (
    <div className="overflow-x-auto" tabIndex={0} role="region" aria-label="Trends as a table">
      <table className="w-full text-sm">
        <thead>
          <tr className="border-b text-left">
            <th scope="col" className="py-2 pr-4 font-medium">
              Series
            </th>
            <th scope="col" className="py-2 pr-4 text-right font-medium">
              Total
            </th>
            {labels.map((label) => (
              <th
                key={label}
                scope="col"
                className="py-2 pr-4 text-right font-normal whitespace-nowrap text-muted-foreground"
              >
                {label}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {rows.map((row, index) => (
            <tr key={index} className="border-b last:border-0">
              <th scope="row" className="py-2 pr-4 text-left font-normal">
                {names[index]}
              </th>
              <td className="py-2 pr-4 text-right tabular-nums">
                {numberFormat.format(row.count)}
              </td>
              {row.data.map((value, at) => (
                <td key={at} className="py-2 pr-4 text-right tabular-nums">
                  {numberFormat.format(value)}
                </td>
              ))}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}
