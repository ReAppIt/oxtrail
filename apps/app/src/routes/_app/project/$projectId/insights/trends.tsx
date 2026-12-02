import { Button } from "@oxtrail/ui/components/button";
import { Empty, EmptyDescription, EmptyHeader, EmptyTitle } from "@oxtrail/ui/components/empty";
import { Label } from "@oxtrail/ui/components/label";
import { NativeSelect, NativeSelectOption } from "@oxtrail/ui/components/native-select";
import { Link, createFileRoute, useNavigate } from "@tanstack/react-router";

import { TrendsResult } from "@/components/insight-result";
import { SaveInsight } from "@/components/save-insight";
import { MAX_LINES } from "@/components/trends-chart";
import { ApiError, type TrendsResponse, api } from "@/lib/api";
import { plural } from "@/lib/groups";
import { type DateRange, RANGES, oneOf, rangeLabel } from "@/lib/insights";

const MATHS = [
  ["total", "Total count"],
  ["dau", "Unique users"],
  ["weekly_active", "Weekly active users"],
  ["monthly_active", "Monthly active users"],
  ["unique_session", "Unique sessions"],
  ["unique_group", "Unique groups"],
] as const;
const GROUP_MATH = "unique_group:";

const INTERVALS = [
  ["hour", "Hour"],
  ["day", "Day"],
  ["week", "Week"],
  ["month", "Month"],
] as const;

const MAX_SERIES = 5;

type Math = (typeof MATHS)[number][0];
type Interval = (typeof INTERVALS)[number][0];
/** `event` "" means all events; `group` is the group type index `unique_group` counts. */
type Series = { event: string; math: Math; group?: number };
type TrendsSearch = {
  series: Series[];
  range: DateRange;
  interval: Interval;
  breakdown?: string;
};

function parseSeries(value: unknown): Series[] {
  const items = Array.isArray(value) ? value.slice(0, MAX_SERIES) : [];
  const series = items
    .filter((item): item is Record<string, unknown> => typeof item === "object" && item !== null)
    .map((item): Series => {
      const event = typeof item.event === "string" ? item.event : "";
      const math = oneOf(MATHS, item.math, "total");
      if (math !== "unique_group") return { event, math };
      return typeof item.group === "number" && Number.isInteger(item.group)
        ? { event, math, group: item.group }
        : { event, math: "total" };
    });
  return series.length > 0 ? series : [{ event: "$pageview", math: "total" }];
}

export const Route = createFileRoute("/_app/project/$projectId/insights/trends")({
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
    const [events, properties, dashboards, groupTypes] = await Promise.all([
      api.eventDefinitions(params.projectId),
      api.propertyDefinitions(params.projectId, "event"),
      api.dashboards(params.projectId),
      api.groupTypes(params.projectId),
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
      dashboards: dashboards.results,
      groupTypes,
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
      ...(series.math === "unique_group" ? { math_group_type_index: series.group } : {}),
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

function Trends() {
  const { events, properties, dashboards, groupTypes, result, error } = Route.useLoaderData();
  const search = Route.useSearch();
  const { projectId } = Route.useParams();
  const navigate = useNavigate({ from: Route.fullPath });

  /** Applies `change` to the latest search, so quick successive changes all count. */
  function update(
    change: Partial<TrendsSearch> | ((previous: TrendsSearch) => Partial<TrendsSearch>),
  ) {
    void navigate({
      search: (previous: TrendsSearch) => ({
        ...previous,
        ...(typeof change === "function" ? change(previous) : change),
      }),
    });
  }

  function updateSeries(index: number, change: Partial<Series>) {
    update((previous) => ({
      series: previous.series.map((series, at) =>
        at === index ? { ...series, ...change } : series,
      ),
    }));
  }

  function changeRange(range: DateRange) {
    update((previous) => ({
      range,
      interval:
        range === "-24h" ? "hour" : previous.interval === "hour" ? "day" : previous.interval,
    }));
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

  const eventNames = search.series.map((series) => series.event || "All events");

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
                value={
                  series.math === "unique_group" ? `${GROUP_MATH}${series.group}` : series.math
                }
                onChange={(change) => {
                  const value = change.target.value;
                  updateSeries(
                    index,
                    value.startsWith(GROUP_MATH)
                      ? { math: "unique_group", group: Number(value.slice(GROUP_MATH.length)) }
                      : { math: oneOf(MATHS, value, "total"), group: undefined },
                  );
                }}
                className="w-48"
              >
                {MATHS.filter(([value]) => value !== "unique_group").map(([value, label]) => (
                  <NativeSelectOption key={value} value={value}>
                    {label}
                  </NativeSelectOption>
                ))}
                {groupTypes.map((type) => (
                  <NativeSelectOption
                    key={type.group_type_index}
                    value={`${GROUP_MATH}${type.group_type_index}`}
                  >
                    Unique {plural(type)}
                  </NativeSelectOption>
                ))}
                {series.math === "unique_group" &&
                !groupTypes.some((type) => type.group_type_index === series.group) ? (
                  <NativeSelectOption value={`${GROUP_MATH}${series.group}`}>
                    Unique groups
                  </NativeSelectOption>
                ) : null}
              </NativeSelect>
            </div>
            {search.series.length > 1 ? (
              <Button
                variant="outline"
                onClick={() =>
                  update((previous) => ({
                    series: previous.series.filter((_, at) => at !== index),
                  }))
                }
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
              onClick={() =>
                update((previous) => ({
                  series: [...previous.series, { event: "", math: "total" }],
                }))
              }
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
        <p
          role="alert"
          className="rounded-lg border border-destructive p-3 text-sm text-destructive"
        >
          {error}
        </p>
      ) : null}

      {result ? (
        <section aria-labelledby="chart-heading" className="grid gap-3 rounded-lg border p-4">
          <div>
            <h2 id="chart-heading" className="font-medium">
              {eventNames.join(", ")}
            </h2>
            <p className="text-sm text-muted-foreground">
              {rangeLabel(search.range)}, by {search.interval}
              {search.breakdown ? `, by ${search.breakdown}` : ""}
            </p>
          </div>
          <TrendsResult rows={result.results} names={eventNames} label="Trends" />
        </section>
      ) : null}

      {result ? (
        <SaveInsight projectId={projectId} query={trendsQuery(search)} dashboards={dashboards} />
      ) : null}
    </div>
  );
}
