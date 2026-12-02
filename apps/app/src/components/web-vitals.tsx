import { Label } from "@oxtrail/ui/components/label";
import { NativeSelect, NativeSelectOption } from "@oxtrail/ui/components/native-select";

import type { TrendsRow } from "@/lib/api";

import { TrendsChart } from "./trends-chart";

export const PERCENTILES = [
  ["p75", "75th percentile"],
  ["p90", "90th percentile"],
  ["p99", "99th percentile"],
] as const;

export const METRICS = [
  ["INP", "Interaction to Next Paint"],
  ["LCP", "Largest Contentful Paint"],
  ["CLS", "Cumulative Layout Shift"],
  ["FCP", "First Contentful Paint"],
] as const;

export type Percentile = (typeof PERCENTILES)[number][0];
export type Metric = (typeof METRICS)[number][0];

/** `[good, poor]` bounds per metric, as PostHog's web vitals tab sets them. */
export const THRESHOLDS: Record<Metric, [number, number]> = {
  INP: [200, 500],
  LCP: [2500, 4000],
  CLS: [0.1, 0.25],
  FCP: [1800, 3000],
};

export type PathItem = { path: string; value: number; count: number };
export type PathBands = { good: PathItem[]; needs_improvements: PathItem[]; poor: PathItem[] };

/** The four metrics' series at `percentile`, in `METRICS` order. */
export function vitalsSeries(percentile: Percentile) {
  return METRICS.map(([metric]) => ({
    kind: "EventsNode",
    event: "$web_vitals",
    name: "$web_vitals",
    custom_name: metric,
    math: percentile,
    math_property: `$web_vitals_${metric}_value`,
  }));
}

const BANDS = [
  ["good", "Good"],
  ["needs_improvements", "Needs improvement"],
  ["poor", "Poor"],
] as const;

function band(metric: Metric, value: number) {
  const [good, poor] = THRESHOLDS[metric];
  return value <= good ? "Good" : value <= poor ? "Needs improvement" : "Poor";
}

/** Milliseconds as `350 ms` or `2.5 s`; CLS as a plain score. */
export function formatVital(metric: Metric, value: number) {
  if (metric === "CLS") return value.toFixed(3);
  return value < 1000 ? `${Math.round(value)} ms` : `${(value / 1000).toFixed(2)} s`;
}

export function WebVitals({
  percentile,
  metric,
  totals,
  series,
  paths,
  onPercentile,
  onMetric,
}: {
  percentile: Percentile;
  metric: Metric;
  /** BoldNumber rows: one `aggregated_value` per metric, in `METRICS` order. */
  totals: TrendsRow[];
  series: TrendsRow[];
  paths: PathBands;
  onPercentile: (percentile: Percentile) => void;
  onMetric: (metric: Metric) => void;
}) {
  const at = METRICS.findIndex(([name]) => name === metric);
  const row = series[at];
  return (
    <div className="grid gap-6">
      <div className="grid w-44 gap-1">
        <Label htmlFor="vitals-percentile">Percentile</Label>
        <NativeSelect
          id="vitals-percentile"
          value={percentile}
          onChange={(change) => onPercentile(change.target.value as Percentile)}
        >
          {PERCENTILES.map(([value, label]) => (
            <NativeSelectOption key={value} value={value}>
              {label}
            </NativeSelectOption>
          ))}
        </NativeSelect>
      </div>

      <section aria-label="Web vitals" className="grid grid-cols-2 gap-3 lg:grid-cols-4">
        {METRICS.map(([name, title], index) => {
          const value = totals[index]?.aggregated_value ?? 0;
          const samples = (series[index]?.data ?? []).some((point) => point !== 0);
          return (
            <button
              key={name}
              type="button"
              aria-pressed={name === metric}
              onClick={() => onMetric(name)}
              className="grid gap-1 rounded-lg border p-3 text-left aria-pressed:border-primary"
            >
              <span className="text-sm text-muted-foreground">
                {name} <span className="sr-only">({title})</span>
              </span>
              <span className="text-2xl font-semibold">
                {samples ? formatVital(name, value) : "—"}
              </span>
              <span className="text-xs text-muted-foreground">
                {samples ? band(name, value) : "No data in this range"}
              </span>
            </button>
          );
        })}
      </section>

      <section aria-labelledby="vitals-chart" className="grid gap-2 rounded-lg border p-4">
        <h2 id="vitals-chart" className="font-medium">
          {METRICS[at]?.[1]}, {percentile}
        </h2>
        {row ? <TrendsChart rows={[row]} names={[metric]} /> : null}
      </section>

      <section aria-labelledby="vitals-paths" className="grid gap-4 rounded-lg border p-4">
        <h2 id="vitals-paths" className="font-medium">
          {metric} by path
        </h2>
        <div className="grid gap-4 lg:grid-cols-3">
          {BANDS.map(([key, title]) => (
            <div key={key} className="grid content-start gap-2">
              <h3 className="text-sm text-muted-foreground">{title}</h3>
              {paths[key].length === 0 ? (
                <p className="text-sm text-muted-foreground">No paths.</p>
              ) : (
                <table className="w-full text-sm" aria-label={`${title} paths`}>
                  <tbody>
                    {paths[key].map((item) => (
                      <tr key={item.path} className="border-b last:border-0">
                        <th
                          scope="row"
                          className="max-w-0 truncate py-2 pr-4 text-left font-normal"
                        >
                          {item.path}
                        </th>
                        <td className="py-2 text-right whitespace-nowrap tabular-nums">
                          {formatVital(metric, item.value)}
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              )}
            </div>
          ))}
        </div>
      </section>
    </div>
  );
}
