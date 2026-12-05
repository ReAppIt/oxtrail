import type { TrendsRow } from "@/lib/api";

export const RANGES = [
  ["-24h", "Last 24 hours"],
  ["-7d", "Last 7 days"],
  ["-14d", "Last 14 days"],
  ["-30d", "Last 30 days"],
  ["-90d", "Last 90 days"],
  ["mStart", "This month"],
  ["all", "All time"],
] as const;

export type DateRange = (typeof RANGES)[number][0];

/** The option of `options` whose value is `value`, else `fallback`. */
export function oneOf<T extends string>(
  options: readonly (readonly [T, string])[],
  value: unknown,
  fallback: T,
) {
  return options.find(([option]) => option === value)?.[0] ?? fallback;
}

export function rangeLabel(range: string | null | undefined) {
  return RANGES.find(([value]) => value === range)?.[1] ?? range ?? "Last 7 days";
}

const BREAKDOWN_NAMES: Record<string, string> = {
  $$_posthog_breakdown_other_$$: "Other",
  $$_posthog_breakdown_null_$$: "None",
  Other: "Other",
  "": "None",
};

/** A breakdown value as people read it: `Other` and `None` for PostHog's markers. */
export function breakdownName(value: string | string[]) {
  const parts = Array.isArray(value) ? value : [value];
  return parts.map((part) => BREAKDOWN_NAMES[part] ?? part).join(" · ");
}

/** A trends row's name: its series or formula, its breakdown value, and the previous period's mark. */
export function rowName(row: TrendsRow, names: readonly (string | null)[]) {
  const series = row.custom_name ?? names[row.order] ?? row.label;
  const name =
    row.breakdown_value === undefined
      ? series
      : names.length > 1
        ? `${series} – ${breakdownName(row.breakdown_value)}`
        : breakdownName(row.breakdown_value);
  return row.compare_label === "previous" ? `${name} (previous period)` : name;
}

/** The query inside a saved insight's `InsightVizNode`, or the query itself. */
export function sourceOf(query: Record<string, unknown>): Record<string, unknown> {
  const source = query.kind === "InsightVizNode" ? query.source : query;
  return typeof source === "object" && source !== null ? (source as Record<string, unknown>) : {};
}

/** The kind of the query a saved insight holds, such as `TrendsQuery`. */
export function kindOf(query: Record<string, unknown>) {
  const kind = sourceOf(query).kind;
  return typeof kind === "string" ? kind : "";
}

/** The events a query's series or steps count, `All events` for none. */
export function seriesNames(query: Record<string, unknown>) {
  const series = Array.isArray(query.series) ? query.series : [];
  return series.map(
    (item: { event?: string | null; custom_name?: string | null }) =>
      item.custom_name ?? item.event ?? "All events",
  );
}

/** A trends query's formulas as PostHog reads them: `formulaNodes`, else `formulas`, else `formula`. */
export function formulasOf(
  query: Record<string, unknown>,
): { formula: string; custom_name?: string | null }[] {
  const filter = (query.trendsFilter ?? {}) as {
    formula?: string | null;
    formulas?: string[] | null;
    formulaNodes?: { formula?: string | null; custom_name?: string | null }[] | null;
  };
  if (filter.formulaNodes?.length) {
    return filter.formulaNodes.map((node) => ({
      formula: node.formula ?? "",
      custom_name: node.custom_name,
    }));
  }
  if (filter.formulas?.length) return filter.formulas.map((formula) => ({ formula }));
  return filter.formula ? [{ formula: filter.formula }] : [];
}

/** Names for a trends answer's rows by `order`: its events, or null where a formula's own label names it. */
export function trendsNames(query: Record<string, unknown>): (string | null)[] {
  const formulas = formulasOf(query);
  return formulas.length > 0 ? formulas.map(() => null) : seriesNames(query);
}

/** A name for an unnamed insight, from what it counts. */
export function describeQuery(query: Record<string, unknown>) {
  const source = sourceOf(query);
  const names = seriesNames(source);
  const formulas = source.kind === "TrendsQuery" ? formulasOf(source) : [];
  if (formulas.length > 0) {
    const named = formulas.map((node) => node.custom_name?.trim() || node.formula.trim());
    return `${named.filter(Boolean).join(", ")} on ${names.join(", ")}`;
  }
  switch (source.kind) {
    case "FunnelsQuery":
      return names.join(" → ");
    case "RetentionQuery": {
      const filter = (source.retentionFilter ?? {}) as {
        targetEntity?: { id?: string | null };
        returningEntity?: { id?: string | null };
      };
      return `Retention: ${filter.targetEntity?.id ?? "any event"} then ${filter.returningEntity?.id ?? "any event"}`;
    }
    case "LifecycleQuery":
      return `Lifecycle of ${names.join(", ")}`;
    case "StickinessQuery":
      return `Stickiness of ${names.join(", ")}`;
    default:
      return names.join(", ") || "Insight";
  }
}

export const KIND_NAMES: Record<string, string> = {
  TrendsQuery: "Trends",
  FunnelsQuery: "Funnel",
  RetentionQuery: "Retention",
  LifecycleQuery: "Lifecycle",
  StickinessQuery: "Stickiness",
};

const duration = new Intl.NumberFormat(undefined, { maximumFractionDigits: 1 });

/** Seconds as the largest unit that keeps them readable: `42 s`, `3.5 min`, `2 h`, `1.5 d`. */
export function formatDuration(seconds: number | null) {
  if (seconds === null) return "—";
  if (seconds < 1) return "< 1 s";
  if (seconds < 60) return `${duration.format(seconds)} s`;
  if (seconds < 3_600) return `${duration.format(seconds / 60)} min`;
  if (seconds < 86_400) return `${duration.format(seconds / 3_600)} h`;
  return `${duration.format(seconds / 86_400)} d`;
}
