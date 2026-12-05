import { Label } from "@oxtrail/ui/components/label";
import { NativeSelect, NativeSelectOption } from "@oxtrail/ui/components/native-select";
import { Link, createFileRoute, useNavigate, useRouter } from "@tanstack/react-router";
import { ArrowDownRight, ArrowUpRight } from "lucide-react";
import { type ReactNode, useEffect } from "react";

import {
  METRICS,
  type Metric,
  PERCENTILES,
  type PathBands,
  type Percentile,
  THRESHOLDS,
  WebVitals,
  vitalsSeries,
} from "@/components/web-vitals";
import { GeoipAttribution } from "@/components/geoip";
import { ApiError, type GeoipDatabase, type TrendsResponse, api } from "@/lib/api";
import { formatDuration, oneOf } from "@/lib/insights";

const RANGES = [
  ["-24h", "Last 24 hours"],
  ["-7d", "Last 7 days"],
  ["-14d", "Last 14 days"],
  ["-30d", "Last 30 days"],
  ["-90d", "Last 90 days"],
] as const;

/** The tables shown, by PostHog's `breakdownBy`. */
const TABLES = [
  ["Page", "Pages", "Page"],
  ["InitialPage", "Entry pages", "Entry page"],
  ["InitialReferringDomain", "Referrers", "Referring domain"],
  ["Browser", "Browsers", "Browser"],
  ["DeviceType", "Devices", "Device"],
  ["Country", "Countries", "Country"],
] as const;

type WebRange = (typeof RANGES)[number][0];

const VIEWS = [
  ["overview", "Overview"],
  ["vitals", "Web vitals"],
] as const;

type WebSearch = {
  range: WebRange;
  view: (typeof VIEWS)[number][0];
  percentile: Percentile;
  metric: Metric;
};

type OverviewItem = {
  key: string;
  kind: "unit" | "duration_s" | "percentage";
  value: number | null;
  previous: number | null;
  changeFromPreviousPct: number | null;
  isIncreaseBad: boolean | null;
};

/** How long the page waits before asking again while web analytics is being rebuilt. */
const REBUILDING_RETRY_MS = 10_000;

/** A stats row: value, then `[current, previous]` pairs per column, then the fill fraction and an empty cell. */
type StatsRow = [string | null, ...unknown[]];

export const Route = createFileRoute("/_app/project/$projectId/web")({
  head: () => ({ meta: [{ title: "Web analytics · Oxtrail" }] }),
  validateSearch: (search: Record<string, unknown>): WebSearch => ({
    range: oneOf(RANGES, search.range, "-7d"),
    view: oneOf(VIEWS, search.view, "overview"),
    percentile: oneOf(PERCENTILES, search.percentile, "p90"),
    metric: oneOf(METRICS, search.metric, "INP"),
  }),
  loaderDeps: ({ search }) => search,
  loader: async ({ params, deps }) => {
    const base = { properties: [], dateRange: { date_from: deps.range } };
    if (deps.view === "vitals") {
      const source = {
        kind: "TrendsQuery",
        dateRange: base.dateRange,
        interval: deps.range === "-24h" ? "hour" : "day",
        series: vitalsSeries(deps.percentile),
        properties: [],
      };
      const [series, totals, paths] = await Promise.all([
        api.query<TrendsResponse>(params.projectId, {
          kind: "WebVitalsQuery",
          ...base,
          source: { ...source, trendsFilter: { display: "ActionsLineGraph" } },
        }),
        api.query<TrendsResponse>(params.projectId, {
          ...source,
          trendsFilter: { display: "BoldNumber" },
        }),
        api.query<{ results: PathBands[] }>(params.projectId, {
          kind: "WebVitalsPathBreakdownQuery",
          ...base,
          percentile: deps.percentile,
          metric: deps.metric,
          thresholds: THRESHOLDS[deps.metric],
        }),
      ]);
      return {
        vitals: {
          series: series.results,
          totals: totals.results,
          paths: paths.results[0] ?? { good: [], needs_improvements: [], poor: [] },
        },
        overview: [],
        tables: [],
        geoip: null,
        rebuilding: null,
      };
    }
    const answers = Promise.all([
      api.geoip().then((answer) => answer.database),
      api.query<{ results: OverviewItem[] }>(params.projectId, {
        kind: "WebOverviewQuery",
        ...base,
        compareFilter: { compare: true },
      }),
      ...TABLES.map(([breakdownBy]) =>
        api.query<{ results: StatsRow[]; columns: string[] }>(params.projectId, {
          kind: "WebStatsTableQuery",
          ...base,
          breakdownBy,
          includeBounceRate: breakdownBy === "Page" || breakdownBy === "InitialPage",
          limit: 10,
        }),
      ),
    ]);
    try {
      const [geoip, overview, ...tables] = await answers;
      return { vitals: null, overview: overview.results, tables, geoip, rebuilding: null };
    } catch (error) {
      if (!(error instanceof ApiError && error.code === "web_analytics_rebuilding")) throw error;
      return { vitals: null, overview: [], tables: [], geoip: null, rebuilding: error.message };
    }
  },
  component: Web,
});

const numberFormat = new Intl.NumberFormat();
const percentFormat = new Intl.NumberFormat(undefined, {
  style: "percent",
  maximumFractionDigits: 1,
});

const NAMES: Record<string, string> = {
  visitors: "Visitors",
  views: "Page views",
  sessions: "Sessions",
  "session duration": "Session duration",
  "bounce rate": "Bounce rate",
};

function formatItem(item: OverviewItem) {
  if (item.value === null) return "—";
  if (item.kind === "duration_s") return formatDuration(item.value);
  if (item.kind === "percentage") return percentFormat.format(item.value / 100);
  return numberFormat.format(item.value);
}

function Web() {
  const { vitals, overview, tables, geoip, rebuilding } = Route.useLoaderData();
  const search = Route.useSearch();
  const navigate = useNavigate({ from: Route.fullPath });
  const router = useRouter();

  const waiting = rebuilding !== null;
  useEffect(() => {
    if (!waiting) return;
    const retry = window.setInterval(() => void router.invalidate(), REBUILDING_RETRY_MS);
    return () => window.clearInterval(retry);
  }, [waiting, router]);

  return (
    <div className="grid gap-6">
      <nav aria-label="Web analytics" className="flex gap-4 border-b text-sm">
        {VIEWS.map(([view, label]) => (
          <Link
            key={view}
            from={Route.fullPath}
            search={(previous) => ({ ...previous, view })}
            className={`-mb-px border-b-2 pb-2 whitespace-nowrap ${
              search.view === view
                ? "border-primary text-foreground"
                : "border-transparent text-muted-foreground"
            }`}
            aria-current={search.view === view ? "page" : undefined}
          >
            {label}
          </Link>
        ))}
      </nav>
      <div className="grid w-44 gap-1">
        <Label htmlFor="web-range">Date range</Label>
        <NativeSelect
          id="web-range"
          value={search.range}
          onChange={(change) =>
            void navigate({
              search: (previous) => ({
                ...previous,
                range: oneOf(RANGES, change.target.value, "-7d"),
              }),
            })
          }
        >
          {RANGES.map(([value, label]) => (
            <NativeSelectOption key={value} value={value}>
              {label}
            </NativeSelectOption>
          ))}
        </NativeSelect>
      </div>

      {vitals ? (
        <WebVitals
          percentile={search.percentile}
          metric={search.metric}
          totals={vitals.totals}
          series={vitals.series}
          paths={vitals.paths}
          onPercentile={(percentile) =>
            void navigate({ search: (previous) => ({ ...previous, percentile }) })
          }
          onMetric={(metric) => void navigate({ search: (previous) => ({ ...previous, metric }) })}
        />
      ) : rebuilding === null ? (
        <Overview overview={overview} tables={tables} geoip={geoip} />
      ) : (
        <p role="status" className="rounded-lg border p-4 text-sm text-muted-foreground">
          {rebuilding}
        </p>
      )}
    </div>
  );
}

function Overview({
  overview,
  tables,
  geoip,
}: {
  overview: OverviewItem[];
  tables: { results: StatsRow[]; columns: string[] }[];
  geoip: GeoipDatabase | null;
}) {
  return (
    <>
      <section
        aria-label="Overview"
        className="grid grid-cols-2 gap-3 sm:grid-cols-3 lg:grid-cols-5"
      >
        {overview.map((item) => (
          <StatTile key={item.key} item={item} />
        ))}
      </section>

      <div className="grid gap-6 lg:grid-cols-2">
        {TABLES.map(([breakdownBy, title, column], index) => (
          <StatsTable
            key={breakdownBy}
            title={title}
            column={column}
            rows={tables[index]?.results ?? []}
            columns={tables[index]?.columns ?? []}
            footer={breakdownBy === "Country" ? <GeoipAttribution database={geoip} /> : null}
          />
        ))}
      </div>
    </>
  );
}

function StatTile({ item }: { item: OverviewItem }) {
  const change = item.changeFromPreviousPct;
  const name = NAMES[item.key] ?? item.key;
  return (
    <div className="grid gap-1 rounded-lg border p-3">
      <p className="text-sm text-muted-foreground">{name}</p>
      <p className="text-2xl font-semibold">{formatItem(item)}</p>
      {change === null ? (
        <p className="text-xs text-muted-foreground">No earlier period to compare</p>
      ) : (
        <p className="flex items-center gap-1 text-xs text-muted-foreground">
          {change >= 0 ? (
            <ArrowUpRight aria-hidden className="size-3.5" />
          ) : (
            <ArrowDownRight aria-hidden className="size-3.5" />
          )}
          {change >= 0 ? "Up" : "Down"} {Math.abs(change)}% on the period before
        </p>
      )}
    </div>
  );
}

function StatsTable({
  title,
  column,
  rows,
  columns,
  footer,
}: {
  title: string;
  column: string;
  rows: StatsRow[];
  columns: string[];
  footer?: ReactNode;
}) {
  const bounceAt = columns.indexOf("context.columns.bounce_rate");
  const cell = (row: StatsRow, at: number) => {
    const pair = row[at];
    return Array.isArray(pair) && typeof pair[0] === "number" ? pair[0] : null;
  };
  return (
    <section
      aria-labelledby={`${title}-heading`}
      className="grid content-start gap-2 rounded-lg border p-4"
    >
      <h2 id={`${title}-heading`} className="font-medium">
        {title}
      </h2>
      {rows.length === 0 ? (
        <p className="text-sm text-muted-foreground">Nothing in this range.</p>
      ) : (
        <table className="w-full text-sm">
          <thead>
            <tr className="border-b text-left">
              <th scope="col" className="py-2 pr-4 font-medium">
                {column}
              </th>
              <th scope="col" className="py-2 pr-4 text-right font-medium">
                Visitors
              </th>
              <th scope="col" className="py-2 pr-4 text-right font-medium">
                Views
              </th>
              {bounceAt >= 0 ? (
                <th scope="col" className="py-2 text-right font-medium">
                  Bounce
                </th>
              ) : null}
            </tr>
          </thead>
          <tbody>
            {rows.map((row, index) => {
              const bounce = bounceAt >= 0 ? cell(row, bounceAt) : null;
              return (
                <tr key={index} className="border-b last:border-0">
                  <th scope="row" className="max-w-0 truncate py-2 pr-4 text-left font-normal">
                    {row[0] ?? "None"}
                  </th>
                  <td className="py-2 pr-4 text-right tabular-nums">
                    {numberFormat.format(cell(row, 1) ?? 0)}
                  </td>
                  <td className="py-2 pr-4 text-right tabular-nums">
                    {numberFormat.format(cell(row, 2) ?? 0)}
                  </td>
                  {bounceAt >= 0 ? (
                    <td className="py-2 text-right tabular-nums">
                      {bounce === null ? "—" : percentFormat.format(bounce)}
                    </td>
                  ) : null}
                </tr>
              );
            })}
          </tbody>
        </table>
      )}
      {footer}
    </section>
  );
}
