import { type DateRange, RANGES, oneOf } from "@/lib/insights";

export const MATHS = [
  ["total", "Total count"],
  ["dau", "Unique users"],
  ["weekly_active", "Weekly active users"],
  ["monthly_active", "Monthly active users"],
  ["unique_session", "Unique sessions"],
  ["unique_group", "Unique groups"],
] as const;

export const INTERVALS = [
  ["hour", "Hour"],
  ["day", "Day"],
  ["week", "Week"],
  ["month", "Month"],
] as const;

export const MAX_SERIES = 5;

export type Math = (typeof MATHS)[number][0];
export type Interval = (typeof INTERVALS)[number][0];
/** `event` "" means all events; `group` is the group type index `unique_group` counts. */
export type Series = { event: string; math: Math; group?: number };
/** A formula as typed, over the series' letters; `name` is its optional custom name. */
export type Formula = { formula: string; name?: string };
export type TrendsSearch = {
  series: Series[];
  range: DateRange;
  interval: Interval;
  breakdown?: string;
  compare?: boolean;
  formulas?: Formula[];
};

function isRecord(item: unknown): item is Record<string, unknown> {
  return typeof item === "object" && item !== null;
}

function parseSeries(value: unknown): Series[] {
  const items = Array.isArray(value) ? value.slice(0, MAX_SERIES) : [];
  const series = items.filter(isRecord).map((item): Series => {
    const event = typeof item.event === "string" ? item.event : "";
    const math = oneOf(MATHS, item.math, "total");
    if (math !== "unique_group") return { event, math };
    return typeof item.group === "number" && Number.isInteger(item.group)
      ? { event, math, group: item.group }
      : { event, math: "total" };
  });
  return series.length > 0 ? series : [{ event: "$pageview", math: "total" }];
}

/** The formulas worth sending: blank ones dropped, a blank name left out; the rest as typed. */
export function filledFormulas(formulas: readonly Formula[]): Formula[] {
  return formulas.flatMap(({ formula, name }) =>
    formula.trim() ? [name?.trim() ? { formula, name } : { formula }] : [],
  );
}

function parseFormulas(value: unknown): Formula[] | undefined {
  if (!Array.isArray(value)) return undefined;
  const formulas = filledFormulas(
    value.filter(isRecord).map((item) => ({
      formula: typeof item.formula === "string" ? item.formula : "",
      name: typeof item.name === "string" ? item.name : undefined,
    })),
  );
  return formulas.length > 0 ? formulas : undefined;
}

/** The Trends page's state from its address; anything unknown falls back to the defaults. */
export function parseTrendsSearch(search: Record<string, unknown>): TrendsSearch {
  return {
    series: parseSeries(search.series),
    range: oneOf(RANGES, search.range, "-7d"),
    interval: oneOf(INTERVALS, search.interval, "day"),
    breakdown:
      typeof search.breakdown === "string" && search.breakdown ? search.breakdown : undefined,
    compare: search.compare === true ? true : undefined,
    formulas: parseFormulas(search.formulas),
  };
}

/** The letter a formula calls series `index` by: `A` for the first. */
export function seriesLetter(index: number) {
  return String.fromCharCode(65 + index);
}

/** The `TrendsQuery` the page sends; formulas go as `trendsFilter.formulaNodes`. */
export function buildTrendsQuery(search: TrendsSearch, breakdownLimit: number) {
  const formulas = filledFormulas(search.formulas ?? []);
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
            breakdown_limit: breakdownLimit,
          },
        }
      : {}),
    ...(search.compare ? { compareFilter: { compare: true } } : {}),
    ...(formulas.length > 0
      ? {
          trendsFilter: {
            formulaNodes: formulas.map(({ formula, name }) =>
              name ? { formula, custom_name: name } : { formula },
            ),
          },
        }
      : {}),
  };
}

/** Whether two lists of formulas send the same query. */
export function sameFormulas(left: readonly Formula[], right: readonly Formula[]) {
  const a = filledFormulas(left);
  const b = filledFormulas(right);
  return (
    a.length === b.length &&
    a.every((item, at) => item.formula === b[at]?.formula && item.name === b[at]?.name)
  );
}

/** The first formula of `next` whose text differs from the one at its place in `current`. */
export function changedFormula(next: readonly Formula[], current: readonly Formula[]) {
  const a = filledFormulas(next);
  const b = filledFormulas(current);
  return a.find((item, at) => item.formula !== b[at]?.formula)?.formula;
}
