import type { StickinessRow } from "@/lib/api";
import { type DateRange, RANGES, oneOf } from "@/lib/insights";
import { INTERVALS, type Interval } from "@/lib/trends";

/** `stickinessCriteria.operator`, and none for "at least one event". */
export const OPERATORS = [
  ["", "At least one event"],
  ["gte", "At least"],
  ["lte", "At most"],
  ["exact", "Exactly"],
] as const;

export type Operator = (typeof OPERATORS)[number][0];

/**
 * `count` and `value` are kept as typed: the server's answer is the only check. `event` "" means all events.
 */
export type StickinessSearch = {
  event: string;
  range: DateRange;
  interval: Interval;
  count?: string;
  operator?: Exclude<Operator, "">;
  value?: string;
  compare?: boolean;
  cumulative?: boolean;
};

function text(value: unknown) {
  if (typeof value === "number") return String(value);
  return typeof value === "string" && value.trim() ? value.trim() : undefined;
}

/** The Stickiness page's state from its address; anything unknown falls back to the defaults. */
export function parseStickinessSearch(search: Record<string, unknown>): StickinessSearch {
  const operator = oneOf(OPERATORS, search.operator, "");
  return {
    event: typeof search.event === "string" ? search.event : "$pageview",
    range: oneOf(RANGES, search.range, "-30d"),
    interval: oneOf(INTERVALS, search.interval, "day"),
    count: text(search.count),
    operator: operator || undefined,
    value: operator ? (text(search.value) ?? "1") : undefined,
    compare: search.compare === true ? true : undefined,
    cumulative: search.cumulative === true ? true : undefined,
  };
}

/** A typed number as JSON: the number when it reads as one, else the text for the server to refuse. */
function number(typed: string) {
  const value = Number(typed);
  return Number.isFinite(value) ? value : typed;
}

/** The `StickinessQuery` the page sends. */
export function buildStickinessQuery(search: StickinessSearch) {
  const criteria = search.operator
    ? { stickinessCriteria: { operator: search.operator, value: number(search.value ?? "1") } }
    : {};
  const filter = { ...(search.cumulative ? { computedAs: "cumulative" } : {}), ...criteria };
  return {
    kind: "StickinessQuery",
    series: [{ kind: "EventsNode", event: search.event || null }],
    dateRange: { date_from: search.range },
    interval: search.interval,
    ...(search.count ? { intervalCount: number(search.count) } : {}),
    ...(Object.keys(filter).length > 0 ? { stickinessFilter: filter } : {}),
    ...(search.compare ? { compareFilter: { compare: true } } : {}),
  };
}

/** A stickiness row's name: its series, and the previous period's mark. */
export function stickinessName(row: StickinessRow) {
  const name = row.custom_name ?? row.label;
  return row.compare_label === "previous" ? `${name} (previous period)` : name;
}

/** One point per number of intervals with each row's actors, keyed `s0`, `s1`, … */
export function stickinessPoints(rows: readonly StickinessRow[]) {
  const labels = rows[0]?.labels ?? [];
  return labels.map((label, at) => ({
    label,
    ...Object.fromEntries(rows.map((row, index) => [`s${index}`, row.data[at] ?? 0])),
  }));
}
