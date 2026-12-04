// Chart rules adapted from PostHog's annotationsOverlayLogic.ts (MIT), see THIRD_PARTY_NOTICES.md.
import type { UserBasic } from "@/lib/api";

export type AnnotationScope = "dashboard_item" | "dashboard" | "project" | "organization";

/** An annotation as PostHog's annotations API answers it. */
export type Annotation = {
  id: number;
  content: string | null;
  date_marker: string | null;
  creation_type: "USR" | "GIT";
  dashboard_item: number | null;
  dashboard_id: number | null;
  dashboard_name: string | null;
  insight_short_id: string | null;
  insight_name: string | null;
  insight_derived_name: string | null;
  created_by: UserBasic;
  created_at: string;
  updated_at: string;
  deleted: boolean;
  scope: AnnotationScope;
  emoji: string | null;
  hidden_in_user_interface: boolean | null;
};

/** Where a chart stands: the saved insight it draws, the dashboard it is a tile of, the insight's dashboards. */
export type ChartPlace = {
  insightId?: number;
  dashboardId?: number;
  insightDashboards?: readonly number[];
};

export type Interval = "minute" | "hour" | "day" | "week" | "month" | "quarter" | "year";

const MINUTE = 60_000;
const HOUR = 60 * MINUTE;
const DAY = 24 * HOUR;

/** A trends bucket's start (`2026-12-01` or `2026-12-01 14:00:00`, UTC) in milliseconds. */
export function bucketTime(day: string) {
  const iso = day.includes(" ") ? `${day.replace(" ", "T")}Z` : `${day}T00:00:00Z`;
  return Date.parse(iso);
}

export function addInterval(time: number, interval: Interval) {
  const months = (count: number) => {
    const date = new Date(time);
    date.setUTCMonth(date.getUTCMonth() + count);
    return date.getTime();
  };
  switch (interval) {
    case "minute":
      return time + MINUTE;
    case "hour":
      return time + HOUR;
    case "day":
      return time + DAY;
    case "week":
      return time + 7 * DAY;
    case "month":
      return months(1);
    case "quarter":
      return months(3);
    case "year":
      return months(12);
  }
}

/** The times a chart covers, `[from, to)`: its first bucket's start to its last bucket's end. */
export function chartRange(days: readonly string[], interval: Interval) {
  if (days.length === 0) return null;
  return {
    from: bucketTime(days[0]),
    to: addInterval(bucketTime(days[days.length - 1]), interval),
  };
}

/** Whether `annotation` belongs on a chart at `place`, as PostHog decides it (`date_marker` aside). */
export function showsOn(annotation: Annotation, place: ChartPlace) {
  if (annotation.hidden_in_user_interface || annotation.deleted) return false;
  switch (annotation.scope) {
    case "project":
    case "organization":
      return true;
    case "dashboard_item":
      return place.insightId !== undefined && annotation.dashboard_item === place.insightId;
    case "dashboard":
      if (place.insightId !== undefined && annotation.dashboard_item === place.insightId)
        return true;
      if (annotation.dashboard_id === null) return false;
      return place.dashboardId !== undefined
        ? annotation.dashboard_id === place.dashboardId
        : (place.insightDashboards ?? []).includes(annotation.dashboard_id);
    default:
      return false;
  }
}

/** Weeks and longer group annotations by day; shorter intervals by their own unit. */
function groupStart(time: number, interval: Interval) {
  const unit = interval === "minute" ? MINUTE : interval === "hour" ? HOUR : DAY;
  return Math.floor(time / unit) * unit;
}

export type Placement = {
  /** The group's start, in milliseconds. */
  at: number;
  /** Where it stands among the buckets: 2.5 is halfway between the third and the fourth. */
  index: number;
  annotations: Annotation[];
};

/** The annotations of a chart's range that belong at `place`, grouped and placed among its buckets. */
export function placeAnnotations(
  annotations: readonly Annotation[],
  days: readonly string[],
  interval: Interval,
  place: ChartPlace,
): Placement[] {
  const range = chartRange(days, interval);
  if (!range) return [];
  const groups = new Map<number, Annotation[]>();
  for (const annotation of annotations) {
    if (annotation.date_marker === null || !showsOn(annotation, place)) continue;
    const time = Date.parse(annotation.date_marker);
    if (!(time >= range.from && time < range.to)) continue;
    const at = groupStart(time, interval);
    groups.set(at, [...(groups.get(at) ?? []), annotation]);
  }
  const times = days.map(bucketTime);
  return [...groups.entries()]
    .map(([at, members]) => ({
      at,
      index: fractionalIndex(times, at),
      annotations: members.toSorted(
        (a, b) => Date.parse(a.date_marker ?? "") - Date.parse(b.date_marker ?? "") || a.id - b.id,
      ),
    }))
    .filter((placement) => placement.index >= 0)
    .toSorted((a, b) => a.index - b.index);
}

/** The bucket index of `time`, between two buckets' indexes when it falls between their starts. */
function fractionalIndex(times: readonly number[], time: number) {
  let next = times.findIndex((start) => start > time);
  if (next === -1) return times.length - 1;
  if (next === 0) return -1;
  const previous = times[next - 1];
  return next - 1 + (time - previous) / (times[next] - previous);
}

/** The scopes a person can give an annotation made from a chart at `place`. */
export function scopeChoices(place: ChartPlace): [AnnotationScope, string][] {
  const choices: [AnnotationScope, string][] = [];
  if (place.insightId !== undefined) choices.push(["dashboard_item", "This insight"]);
  if (place.dashboardId !== undefined) choices.push(["dashboard", "This dashboard"]);
  choices.push(["project", "This project"], ["organization", "Every project"]);
  return choices;
}

/** The scopes an existing annotation can take: an insight or dashboard one only if it has that parent. */
export function editScopes(annotation: Annotation): [AnnotationScope, string][] {
  const choices: [AnnotationScope, string][] = [];
  if (annotation.dashboard_item !== null) {
    choices.push(["dashboard_item", `Insight: ${insightName(annotation)}`]);
  }
  if (annotation.dashboard_id !== null) {
    choices.push([
      "dashboard",
      `Dashboard: ${annotation.dashboard_name ?? annotation.dashboard_id}`,
    ]);
  }
  choices.push(["project", "This project"], ["organization", "Every project"]);
  return choices;
}

function insightName(annotation: Annotation) {
  return (
    annotation.insight_name ??
    annotation.insight_derived_name ??
    annotation.insight_short_id ??
    String(annotation.dashboard_item)
  );
}

/** Where an annotation shows, in words. */
export function scopeInWords(annotation: Annotation) {
  switch (annotation.scope) {
    case "dashboard_item":
      return annotation.dashboard_item === null
        ? "No insight"
        : `Insight: ${insightName(annotation)}`;
    case "dashboard":
      return annotation.dashboard_id === null
        ? "No dashboard"
        : `Dashboard: ${annotation.dashboard_name ?? annotation.dashboard_id}`;
    case "project":
      return "This project";
    case "organization":
      return "Every project";
    default:
      return annotation.scope;
  }
}

/** The body that creates an annotation at `time` from a chart at `place`; the insight is kept as its origin. */
export function chartAnnotationBody(
  content: string,
  time: number,
  scope: AnnotationScope,
  place: ChartPlace,
) {
  return {
    content,
    date_marker: new Date(time).toISOString(),
    scope,
    ...(place.insightId === undefined ? {} : { dashboard_item: place.insightId }),
    ...(scope === "dashboard" && place.dashboardId !== undefined
      ? { dashboard_id: place.dashboardId }
      : {}),
  };
}

export type AnnotationField = "date" | "content" | "scope" | "form";

/** The form field a 400's `attr` is about; the whole form when it names none of them. */
export function fieldOf(attr: string | undefined): AnnotationField {
  switch (attr) {
    case "date_marker":
      return "date";
    case "content":
      return "content";
    case "scope":
    case "dashboard_item":
    case "dashboard_id":
      return "scope";
    default:
      return "form";
  }
}

/** A `datetime-local` input's value for an ISO time, in UTC. */
export function inputValue(iso: string | null) {
  if (iso === null) return "";
  const time = Date.parse(iso);
  return Number.isNaN(time) ? "" : new Date(time).toISOString().slice(0, 16);
}

/** An ISO time in UTC from a `datetime-local` input's value; null when empty. */
export function fromInputValue(value: string) {
  return value ? `${value.length === 16 ? `${value}:00` : value}Z` : null;
}

const utc = new Intl.DateTimeFormat(undefined, {
  dateStyle: "medium",
  timeStyle: "short",
  timeZone: "UTC",
});
const utcDay = new Intl.DateTimeFormat(undefined, { dateStyle: "medium", timeZone: "UTC" });

/** A time as the charts show it, in UTC: the day alone for day-long and longer groups. */
export function formatUtc(time: number, interval: Interval = "hour") {
  const short = interval === "minute" || interval === "hour";
  return short ? `${utc.format(time)} UTC` : utcDay.format(time);
}

/** One line for a marker's label: how many annotations, when, and what they say. */
export function markerLabel(placement: Placement, interval: Interval) {
  const texts = placement.annotations.map(
    (annotation) => annotation.content?.trim() || "(no text)",
  );
  const count = texts.length === 1 ? "Annotation" : `${texts.length} annotations`;
  return `${count} on ${formatUtc(placement.at, interval)}: ${texts.join("; ")}`;
}

const INTERVALS: readonly Interval[] = [
  "minute",
  "hour",
  "day",
  "week",
  "month",
  "quarter",
  "year",
];

/** A trends query's interval; PostHog's default is a day. */
export function intervalOf(source: Record<string, unknown>): Interval {
  return INTERVALS.find((interval) => interval === source.interval) ?? "day";
}

/** What the list page's form holds: the date as a `datetime-local` value in UTC. */
export type AnnotationDraft = { date: string; content: string; scope: AnnotationScope };

export function draftOf(annotation: Annotation): AnnotationDraft {
  return {
    date: inputValue(annotation.date_marker),
    content: annotation.content ?? "",
    scope: annotation.scope,
  };
}

/** The body that creates an annotation from the list page's form. */
export function draftBody(draft: AnnotationDraft) {
  return { content: draft.content, date_marker: fromInputValue(draft.date), scope: draft.scope };
}

/** The fields `draft` changes of `annotation`, as a `PATCH` sends them. */
export function changesOf(annotation: Annotation, draft: AnnotationDraft) {
  const before = draftOf(annotation);
  const body = draftBody(draft);
  return Object.fromEntries(
    (["date", "content", "scope"] as const)
      .filter((field) => before[field] !== draft[field])
      .map((field) =>
        field === "date" ? ["date_marker", body.date_marker] : [field, body[field]],
      ),
  );
}
