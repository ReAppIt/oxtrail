import type { LifecycleRow } from "@/lib/api";
import { type DateRange, RANGES, oneOf } from "@/lib/insights";
import { INTERVALS, type Interval } from "@/lib/trends";

/** PostHog's statuses in its answer's order, with what they mean. */
export const STATUSES = [
  ["new", "New", "First active in the period they were first seen"],
  ["returning", "Returning", "Active in this period and the one before"],
  ["resurrecting", "Resurrecting", "Active again after at least one period away"],
  ["dormant", "Dormant", "Active in the period before, not in this one"],
] as const;

export type Status = (typeof STATUSES)[number][0];

/** `event` "" means all events; `hidden` lists the statuses the chart leaves out. */
export type LifecycleSearch = {
  event: string;
  range: DateRange;
  interval: Interval;
  hidden?: Status[];
};

/** The Lifecycle page's state from its address; anything unknown falls back to the defaults. */
export function parseLifecycleSearch(search: Record<string, unknown>): LifecycleSearch {
  const hidden = Array.isArray(search.hidden)
    ? STATUSES.map(([value]) => value).filter((status) =>
        (search.hidden as unknown[]).includes(status),
      )
    : [];
  return {
    event: typeof search.event === "string" ? search.event : "$pageview",
    range: oneOf(RANGES, search.range, "-30d"),
    interval: oneOf(INTERVALS, search.interval, "day"),
    hidden: hidden.length > 0 ? hidden : undefined,
  };
}

/** The statuses shown, in PostHog's order. */
export function shownStatuses(hidden: readonly Status[] | undefined): Status[] {
  return STATUSES.map(([value]) => value).filter((status) => !hidden?.includes(status));
}

/** The `LifecycleQuery` the page sends; hidden statuses go as `lifecycleFilter.toggledLifecycles`. */
export function buildLifecycleQuery(search: LifecycleSearch) {
  return {
    kind: "LifecycleQuery",
    series: [{ kind: "EventsNode", event: search.event || null }],
    dateRange: { date_from: search.range },
    interval: search.interval,
    ...(search.hidden?.length
      ? { lifecycleFilter: { toggledLifecycles: shownStatuses(search.hidden) } }
      : {}),
  };
}

/** The statuses a saved query shows: its `toggledLifecycles`, else all four. */
export function toggledStatuses(query: Record<string, unknown>): Status[] {
  const filter = (query.lifecycleFilter ?? {}) as { toggledLifecycles?: unknown };
  if (!Array.isArray(filter.toggledLifecycles)) return shownStatuses(undefined);
  const toggled = filter.toggledLifecycles;
  return STATUSES.map(([value]) => value).filter((status) => toggled.includes(status));
}

export function statusLabel(status: string) {
  return STATUSES.find(([value]) => value === status)?.[1] ?? status;
}

/** One point per period with each shown status' number; dormant stays below zero. */
export function lifecyclePoints(rows: readonly LifecycleRow[], shown: readonly Status[]) {
  const labels = rows[0]?.labels ?? [];
  return labels.map((label, at) => ({
    label,
    ...Object.fromEntries(
      shown.map((status) => [status, rows.find((row) => row.status === status)?.data[at] ?? 0]),
    ),
  }));
}

/** The control a lifecycle or stickiness refusal names, if any. */
export function refusedField(detail: string) {
  if (/`intervalCount`/.test(detail)) return "count";
  if (/stickiness criteria/.test(detail)) return "criteria";
  if (/range|interval/i.test(detail)) return "range";
  if (/series/.test(detail)) return "event";
  return undefined;
}
