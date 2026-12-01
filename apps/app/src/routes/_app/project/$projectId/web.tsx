import { Label } from "@oxtrail/ui/components/label";
import { NativeSelect, NativeSelectOption } from "@oxtrail/ui/components/native-select";
import { createFileRoute, useNavigate } from "@tanstack/react-router";
import { ArrowDownRight, ArrowUpRight } from "lucide-react";

import { api } from "@/lib/api";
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

type OverviewItem = {
  key: string;
  kind: "unit" | "duration_s" | "percentage";
  value: number | null;
  previous: number | null;
  changeFromPreviousPct: number | null;
  isIncreaseBad: boolean | null;
};

/** A stats row: value, then `[current, previous]` pairs per column, then the fill fraction and an empty cell. */
type StatsRow = [string | null, ...unknown[]];

export const Route = createFileRoute("/_app/project/$projectId/web")({
  head: () => ({ meta: [{ title: "Web analytics · Oxtrail" }] }),
  validateSearch: (search: Record<string, unknown>): { range: WebRange } => ({
    range: oneOf(RANGES, search.range, "-7d"),
  }),
  loaderDeps: ({ search }) => search,
  loader: async ({ params, deps }) => {
    const base = { properties: [], dateRange: { date_from: deps.range } };
    const [overview, ...tables] = await Promise.all([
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
    return { overview: overview.results, tables };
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
  const { overview, tables } = Route.useLoaderData();
  const search = Route.useSearch();
  const navigate = useNavigate({ from: Route.fullPath });

  return (
    <div className="grid gap-6">
      <div className="grid w-44 gap-1">
        <Label htmlFor="web-range">Date range</Label>
        <NativeSelect
          id="web-range"
          value={search.range}
          onChange={(change) =>
            void navigate({ search: { range: oneOf(RANGES, change.target.value, "-7d") } })
          }
        >
          {RANGES.map(([value, label]) => (
            <NativeSelectOption key={value} value={value}>
              {label}
            </NativeSelectOption>
          ))}
        </NativeSelect>
      </div>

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
          />
        ))}
      </div>
    </div>
  );
}

function StatTile({ item }: { item: OverviewItem }) {
  const change = item.changeFromPreviousPct;
  const name = NAMES[item.key] ?? item.key;
  return (
    <div className="grid gap-1 border p-3">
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
}: {
  title: string;
  column: string;
  rows: StatsRow[];
  columns: string[];
}) {
  const bounceAt = columns.indexOf("context.columns.bounce_rate");
  const cell = (row: StatsRow, at: number) => {
    const pair = row[at];
    return Array.isArray(pair) && typeof pair[0] === "number" ? pair[0] : null;
  };
  return (
    <section aria-labelledby={`${title}-heading`} className="grid content-start gap-2 border p-4">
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
    </section>
  );
}
