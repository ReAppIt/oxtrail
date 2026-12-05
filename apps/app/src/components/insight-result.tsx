import { LifecycleChart } from "@/components/lifecycle-chart";
import { StickinessChart } from "@/components/stickiness-chart";
import { MAX_LINES, TrendsChart } from "@/components/trends-chart";
import { type Interval, intervalOf } from "@/lib/annotations";
import type { FunnelStep, LifecycleRow, RetentionRow, StickinessRow, TrendsRow } from "@/lib/api";
import { breakdownName, formatDuration, rowName, sourceOf, trendsNames } from "@/lib/insights";
import { type Status, statusLabel, toggledStatuses } from "@/lib/lifecycle";
import { stickinessName } from "@/lib/stickiness";

const numberFormat = new Intl.NumberFormat();
const percent = new Intl.NumberFormat(undefined, { style: "percent", maximumFractionDigits: 1 });

/** A query's results, drawn for its kind: trends, funnel, retention, lifecycle or stickiness. */
export function InsightResult({
  query,
  result,
  label,
}: {
  query: Record<string, unknown>;
  result: unknown;
  label: string;
}) {
  const source = sourceOf(query);
  if (result === null || result === undefined) {
    return <p className="text-sm text-muted-foreground">No results.</p>;
  }
  switch (source.kind) {
    case "FunnelsQuery":
      return <FunnelResult steps={result as FunnelStep[] | FunnelStep[][]} label={label} />;
    case "RetentionQuery":
      return <RetentionResult rows={result as RetentionRow[]} label={label} />;
    case "TrendsQuery":
      return (
        <TrendsResult
          rows={result as TrendsRow[]}
          names={trendsNames(source)}
          label={label}
          interval={intervalOf(source)}
        />
      );
    case "LifecycleQuery":
      return (
        <LifecycleResult
          rows={result as LifecycleRow[]}
          shown={toggledStatuses(source)}
          label={label}
        />
      );
    case "StickinessQuery":
      return <StickinessResult rows={result as StickinessRow[]} label={label} />;
    default:
      return (
        <p className="text-sm text-muted-foreground">This kind of insight can't be shown yet.</p>
      );
  }
}

/** A number of an answer; a formula's number that isn't finite is null and shows as a dash. */
function formatNumber(value: number | null | undefined) {
  return value === null || value === undefined ? "—" : numberFormat.format(value);
}

/** A row's total: the sum of its buckets, or the one number of a total display. */
function rowTotal(row: TrendsRow) {
  if (row.labels !== undefined || row.aggregated_value === undefined) return row.count;
  return row.aggregated_value;
}

export function TrendsResult({
  rows,
  names,
  label,
  interval,
}: {
  rows: TrendsRow[];
  names: readonly (string | null)[];
  label: string;
  /** The query's interval, which also puts the annotations of the range on the chart. */
  interval?: Interval;
}) {
  if (rows.length === 0) {
    return <p className="text-sm text-muted-foreground">No matching events in this range.</p>;
  }
  const rowNames = rows.map((row) => rowName(row, names));
  const buckets = rows[0]?.labels ?? [];
  return (
    <div className="grid gap-3">
      {buckets.length > 0 ? (
        <TrendsChart rows={rows} names={rowNames} interval={interval} />
      ) : (
        <p className="text-3xl font-semibold tabular-nums">
          {rows[0] ? formatNumber(rowTotal(rows[0])) : null}
        </p>
      )}
      {rows.length > MAX_LINES ? (
        <p className="text-sm text-muted-foreground">
          The chart shows the first {MAX_LINES} of {rows.length} rows; the table has them all.
        </p>
      ) : null}
      <div
        className="overflow-x-auto"
        tabIndex={0}
        role="region"
        aria-label={`${label} as a table`}
      >
        <table className="w-full text-sm">
          <thead>
            <tr className="border-b text-left">
              <th scope="col" className="py-2 pr-4 font-medium">
                Series
              </th>
              <th scope="col" className="py-2 pr-4 text-right font-medium">
                Total
              </th>
              {buckets.map((bucket) => (
                <th
                  key={bucket}
                  scope="col"
                  className="py-2 pr-4 text-right font-normal whitespace-nowrap text-muted-foreground"
                >
                  {bucket}
                </th>
              ))}
            </tr>
          </thead>
          <tbody>
            {rows.map((row, index) => (
              <tr key={index} className="border-b last:border-0">
                <th scope="row" className="py-2 pr-4 text-left font-normal">
                  {rowNames[index]}
                </th>
                <td className="py-2 pr-4 text-right tabular-nums">{formatNumber(rowTotal(row))}</td>
                {(row.data ?? []).map((value, at) => (
                  <td key={at} className="py-2 pr-4 text-right tabular-nums">
                    {formatNumber(value)}
                  </td>
                ))}
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </div>
  );
}

/** Funnel steps as bars of the share that reached each step, with counts and times. */
export function FunnelResult({
  steps,
  label,
}: {
  steps: FunnelStep[] | FunnelStep[][];
  label: string;
}) {
  if (steps.length === 0) {
    return (
      <p className="text-sm text-muted-foreground">Nobody entered this funnel in this range.</p>
    );
  }
  const groups: FunnelStep[][] = Array.isArray(steps[0])
    ? (steps as FunnelStep[][])
    : [steps as FunnelStep[]];
  return (
    <div className="grid gap-6">
      {groups.map((group, index) => (
        <FunnelGroup key={index} steps={group} label={label} />
      ))}
    </div>
  );
}

function FunnelGroup({ steps, label }: { steps: FunnelStep[]; label: string }) {
  const entered = steps[0]?.count ?? 0;
  const breakdown = steps[0]?.breakdown_value;
  const title = breakdown === undefined ? label : `${label}: ${breakdownName(breakdown)}`;
  return (
    <div className="overflow-x-auto" tabIndex={0} role="region" aria-label={title}>
      {breakdown === undefined ? null : (
        <p className="mb-2 text-sm font-medium">{breakdownName(breakdown)}</p>
      )}
      <table className="w-full text-sm">
        <thead>
          <tr className="border-b text-left">
            <th scope="col" className="py-2 pr-4 font-medium">
              Step
            </th>
            <th scope="col" className="w-1/3 py-2 pr-4 font-medium">
              <span className="sr-only">Share</span>
            </th>
            <th scope="col" className="py-2 pr-4 text-right font-medium">
              Reached
            </th>
            <th scope="col" className="py-2 pr-4 text-right font-medium">
              Conversion
            </th>
            <th scope="col" className="py-2 pr-4 text-right font-medium">
              Median time
            </th>
          </tr>
        </thead>
        <tbody>
          {steps.map((step) => {
            const share = entered > 0 ? step.count / entered : 0;
            return (
              <tr key={step.order} className="border-b last:border-0">
                <th scope="row" className="py-2 pr-4 text-left font-normal">
                  {step.order + 1}. {step.custom_name ?? step.name ?? "Any event"}
                </th>
                <td className="py-2 pr-4">
                  <div className="h-3 w-full bg-muted" aria-hidden="true">
                    <div
                      className="h-3 rounded-r-[4px] bg-[#257de0] dark:bg-[#338ced]"
                      style={{ width: `${share * 100}%` }}
                    />
                  </div>
                </td>
                <td className="py-2 pr-4 text-right tabular-nums">
                  {numberFormat.format(step.count)}
                </td>
                <td className="py-2 pr-4 text-right tabular-nums">{percent.format(share)}</td>
                <td className="py-2 pr-4 text-right tabular-nums">
                  {step.order === 0 ? "—" : formatDuration(step.median_conversion_time)}
                </td>
              </tr>
            );
          })}
        </tbody>
      </table>
    </div>
  );
}

/** A sequential blue step for a share of the cohort, light to dark (dataviz reference ramp). */
const RAMP = ["#cce3fd", "#9dc8f7", "#6aabf1", "#338ced", "#2370cd", "#1757ac", "#0e3d7e"];

function shade(share: number) {
  const index = Math.min(RAMP.length - 1, Math.floor(share * RAMP.length));
  return { background: RAMP[index], color: index >= 4 ? "#ffffff" : "#191919" };
}

/** Retention cohorts as a grid: the share of each cohort that came back in each later period. */
export function RetentionResult({ rows, label }: { rows: RetentionRow[]; label: string }) {
  if (rows.length === 0) {
    return <p className="text-sm text-muted-foreground">No cohorts in this range.</p>;
  }
  const periods = rows[0]?.values.map((value) => value.label) ?? [];
  const dates = new Intl.DateTimeFormat(undefined, { dateStyle: "medium", timeZone: "UTC" });
  return (
    <div className="overflow-x-auto" tabIndex={0} role="region" aria-label={`${label} as a table`}>
      <table className="w-full text-sm">
        <thead>
          <tr className="border-b text-left">
            <th scope="col" className="py-2 pr-4 font-medium">
              Cohort
            </th>
            <th scope="col" className="py-2 pr-4 text-right font-medium">
              Size
            </th>
            {periods.map((period) => (
              <th
                key={period}
                scope="col"
                className="py-2 pr-2 text-right font-normal whitespace-nowrap text-muted-foreground"
              >
                {period}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {rows.map((row, index) => {
            const size = row.values[0]?.count ?? 0;
            return (
              <tr key={index} className="border-b last:border-0">
                <th scope="row" className="py-2 pr-4 text-left font-normal whitespace-nowrap">
                  {row.breakdown_value === null ? "" : `${breakdownName(row.breakdown_value)} · `}
                  {dates.format(new Date(row.date))}
                </th>
                <td className="py-2 pr-4 text-right tabular-nums">{numberFormat.format(size)}</td>
                {row.values.map((value, at) => {
                  const share = size > 0 ? value.count / size : 0;
                  return (
                    <td
                      key={at}
                      className="px-2 py-2 text-right tabular-nums"
                      style={size > 0 ? shade(share) : undefined}
                      title={`${numberFormat.format(value.count)} of ${numberFormat.format(size)}`}
                    >
                      {size > 0 ? percent.format(share) : "—"}
                    </td>
                  );
                })}
              </tr>
            );
          })}
        </tbody>
      </table>
    </div>
  );
}

/** Lifecycle statuses as stacked bars and as a table of actors per period; dormant ones count below zero. */
export function LifecycleResult({
  rows,
  shown,
  label,
}: {
  rows: LifecycleRow[];
  shown: Status[];
  label: string;
}) {
  const periods = rows[0]?.labels ?? [];
  const kept = rows.filter((row) => shown.includes(row.status));
  if (periods.length === 0) {
    return <p className="text-sm text-muted-foreground">No periods in this range.</p>;
  }
  return (
    <div className="grid gap-3">
      {kept.length > 0 ? <LifecycleChart rows={rows} shown={shown} /> : null}
      <div
        className="overflow-x-auto"
        tabIndex={0}
        role="region"
        aria-label={`${label} as a table`}
      >
        <table className="w-full text-sm">
          <thead>
            <tr className="border-b text-left">
              <th scope="col" className="py-2 pr-4 font-medium">
                Status
              </th>
              <th scope="col" className="py-2 pr-4 text-right font-medium">
                Total
              </th>
              {periods.map((period) => (
                <th
                  key={period}
                  scope="col"
                  className="py-2 pr-4 text-right font-normal whitespace-nowrap text-muted-foreground"
                >
                  {period}
                </th>
              ))}
            </tr>
          </thead>
          <tbody>
            {kept.map((row) => (
              <tr key={row.status} className="border-b last:border-0">
                <th scope="row" className="py-2 pr-4 text-left font-normal">
                  {statusLabel(row.status)}
                </th>
                <td className="py-2 pr-4 text-right tabular-nums">{formatNumber(row.count)}</td>
                {row.data.map((value, at) => (
                  <td key={at} className="py-2 pr-4 text-right tabular-nums">
                    {formatNumber(value)}
                  </td>
                ))}
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </div>
  );
}

/** Stickiness as bars and as a table: how many actors were active in exactly (or at least) n intervals. */
export function StickinessResult({ rows, label }: { rows: StickinessRow[]; label: string }) {
  const buckets = rows[0]?.labels ?? [];
  if (rows.length === 0 || buckets.length === 0) {
    return <p className="text-sm text-muted-foreground">No intervals in this range.</p>;
  }
  const names = rows.map(stickinessName);
  return (
    <div className="grid gap-3">
      <StickinessChart rows={rows} names={names} />
      {rows.length > MAX_LINES ? (
        <p className="text-sm text-muted-foreground">
          The chart shows the first {MAX_LINES} of {rows.length} rows; the table has them all.
        </p>
      ) : null}
      <div
        className="overflow-x-auto"
        tabIndex={0}
        role="region"
        aria-label={`${label} as a table`}
      >
        <table className="w-full text-sm">
          <thead>
            <tr className="border-b text-left">
              <th scope="col" className="py-2 pr-4 font-medium">
                Series
              </th>
              <th scope="col" className="py-2 pr-4 text-right font-medium">
                Actors
              </th>
              {buckets.map((bucket) => (
                <th
                  key={bucket}
                  scope="col"
                  className="py-2 pr-4 text-right font-normal whitespace-nowrap text-muted-foreground"
                >
                  {bucket}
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
                <td className="py-2 pr-4 text-right tabular-nums">{formatNumber(row.count)}</td>
                {row.data.map((value, at) => (
                  <td key={at} className="py-2 pr-4 text-right tabular-nums">
                    {formatNumber(value)}
                  </td>
                ))}
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </div>
  );
}
