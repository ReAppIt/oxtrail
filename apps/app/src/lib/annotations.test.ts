import { describe, expect, test } from "vite-plus/test";

import {
  type Annotation,
  addInterval,
  bucketTime,
  changesOf,
  chartAnnotationBody,
  chartRange,
  draftBody,
  draftOf,
  editScopes,
  fieldOf,
  fromInputValue,
  inputValue,
  intervalOf,
  markerLabel,
  placeAnnotations,
  scopeChoices,
  scopeInWords,
  showsOn,
} from "@/lib/annotations";

function annotation(changes: Partial<Annotation> = {}): Annotation {
  return {
    id: 1,
    content: "Deploy",
    date_marker: "2026-12-02T10:00:00Z",
    creation_type: "USR",
    dashboard_item: null,
    dashboard_id: null,
    dashboard_name: null,
    insight_short_id: null,
    insight_name: null,
    insight_derived_name: null,
    created_by: null,
    created_at: "2026-12-02T10:00:00Z",
    updated_at: "2026-12-02T10:00:00Z",
    deleted: false,
    scope: "project",
    emoji: null,
    hidden_in_user_interface: null,
    ...changes,
  };
}

const DAYS = ["2026-12-01", "2026-12-02", "2026-12-03"];

describe("a chart's range", () => {
  test("reads day and hour buckets as UTC", () => {
    expect(bucketTime("2026-12-01")).toBe(Date.UTC(2026, 11, 1));
    expect(bucketTime("2026-12-01 14:00:00")).toBe(Date.UTC(2026, 11, 1, 14));
  });

  test("ends one interval after its last bucket, months by the calendar", () => {
    expect(chartRange(DAYS, "day")).toEqual({
      from: Date.UTC(2026, 11, 1),
      to: Date.UTC(2026, 11, 4),
    });
    expect(addInterval(Date.UTC(2026, 11, 1), "month")).toBe(Date.UTC(2027, 0, 1));
    expect(addInterval(Date.UTC(2026, 11, 1), "week")).toBe(Date.UTC(2026, 11, 8));
    expect(addInterval(Date.UTC(2026, 11, 1, 23), "hour")).toBe(Date.UTC(2026, 11, 2));
    expect(chartRange([], "day")).toBeNull();
  });
});

describe("which annotations a chart shows", () => {
  const insightPage = { insightId: 7, insightDashboards: [3] };
  const tile = { insightId: 7, dashboardId: 3 };
  const otherTile = { insightId: 8, dashboardId: 3 };
  const trends = {};

  test("project and organization ones everywhere", () => {
    for (const scope of ["project", "organization"] as const) {
      for (const place of [insightPage, tile, otherTile, trends]) {
        expect(showsOn(annotation({ scope }), place)).toBe(true);
      }
    }
  });

  test("an insight one only on that insight's charts", () => {
    const own = annotation({ scope: "dashboard_item", dashboard_item: 7 });
    expect([insightPage, tile, otherTile, trends].map((place) => showsOn(own, place))).toEqual([
      true,
      true,
      false,
      false,
    ]);
  });

  test("a dashboard one on that dashboard's tiles, on its insights' pages and on its own insight", () => {
    const board = annotation({ scope: "dashboard", dashboard_id: 3 });
    expect([insightPage, tile, otherTile, trends].map((place) => showsOn(board, place))).toEqual([
      true,
      true,
      true,
      false,
    ]);
    expect(showsOn(board, { insightId: 9, dashboardId: 4, insightDashboards: [3] })).toBe(false);
    expect(showsOn(board, { insightId: 9, insightDashboards: [4] })).toBe(false);
    const fromInsight = annotation({ scope: "dashboard", dashboard_id: 4, dashboard_item: 7 });
    expect(showsOn(fromInsight, tile)).toBe(true);
  });

  test("never one hidden from the interface or deleted", () => {
    expect(showsOn(annotation({ hidden_in_user_interface: true }), trends)).toBe(false);
    expect(showsOn(annotation({ hidden_in_user_interface: false }), trends)).toBe(true);
    expect(showsOn(annotation({ deleted: true }), trends)).toBe(false);
  });
});

describe("placing annotations among buckets", () => {
  test("groups a day's annotations on that day's bucket, in time order", () => {
    const later = annotation({ id: 2, content: "Fix", date_marker: "2026-12-02T18:00:00Z" });
    const earlier = annotation({ id: 3, content: "Deploy" });
    const placed = placeAnnotations([later, earlier], DAYS, "day", {});
    expect(placed).toEqual([
      { at: Date.UTC(2026, 11, 2), index: 1, annotations: [earlier, later] },
    ]);
    expect(placed[0] && markerLabel(placed[0], "day")).toMatch(
      /^2 annotations on .*2026: Deploy; Fix$/,
    );
  });

  test("leaves out what falls outside the range or has no date", () => {
    const outside = [
      annotation({ date_marker: "2026-11-30T23:59:59Z" }),
      annotation({ date_marker: "2026-12-04T00:00:00Z" }),
      annotation({ date_marker: null }),
    ];
    expect(placeAnnotations(outside, DAYS, "day", {})).toEqual([]);
    const lastMoment = annotation({ date_marker: "2026-12-03T23:59:59Z" });
    expect(placeAnnotations([lastMoment], DAYS, "day", {})[0]?.index).toBe(2);
  });

  test("stands between weekly buckets by day, and snaps to the last one past its start", () => {
    const weeks = ["2026-11-29", "2026-12-06", "2026-12-13"];
    const wednesday = annotation({ date_marker: "2026-12-02T15:00:00Z" });
    expect(placeAnnotations([wednesday], weeks, "week", {})[0]?.index).toBeCloseTo(3 / 7);
    const lastWeek = annotation({ date_marker: "2026-12-15T00:00:00Z" });
    expect(placeAnnotations([lastWeek], weeks, "week", {})[0]?.index).toBe(2);
  });

  test("groups by the hour on an hourly chart", () => {
    const hours = ["2026-12-01 13:00:00", "2026-12-01 14:00:00"];
    const two = [
      annotation({ id: 1, date_marker: "2026-12-01T14:05:00Z" }),
      annotation({ id: 2, date_marker: "2026-12-01T14:55:00Z" }),
      annotation({ id: 3, date_marker: "2026-12-01T13:10:00Z" }),
    ];
    const placed = placeAnnotations(two, hours, "hour", {});
    expect(placed.map((placement) => [placement.index, placement.annotations.length])).toEqual([
      [0, 1],
      [1, 2],
    ]);
  });

  test("keeps insight annotations of another insight off the chart", () => {
    const other = annotation({ scope: "dashboard_item", dashboard_item: 8 });
    expect(placeAnnotations([other], DAYS, "day", { insightId: 7 })).toEqual([]);
  });
});

describe("making and editing annotations", () => {
  test("offers the scopes the chart's place allows", () => {
    expect(scopeChoices({}).map(([scope]) => scope)).toEqual(["project", "organization"]);
    expect(scopeChoices({ insightId: 7, insightDashboards: [3] }).map(([scope]) => scope)).toEqual([
      "dashboard_item",
      "project",
      "organization",
    ]);
    expect(scopeChoices({ insightId: 7, dashboardId: 3 }).map(([scope]) => scope)).toEqual([
      "dashboard_item",
      "dashboard",
      "project",
      "organization",
    ]);
  });

  test("keeps the insight a chart annotation was made on, and its dashboard when scoped to it", () => {
    const at = Date.UTC(2026, 11, 2);
    expect(chartAnnotationBody("Deploy", at, "project", {})).toEqual({
      content: "Deploy",
      date_marker: "2026-12-02T00:00:00.000Z",
      scope: "project",
    });
    expect(
      chartAnnotationBody("Deploy", at, "dashboard", { insightId: 7, dashboardId: 3 }),
    ).toEqual({
      content: "Deploy",
      date_marker: "2026-12-02T00:00:00.000Z",
      scope: "dashboard",
      dashboard_item: 7,
      dashboard_id: 3,
    });
    expect(chartAnnotationBody("x", at, "project", { insightId: 7, dashboardId: 3 })).toEqual({
      content: "x",
      date_marker: "2026-12-02T00:00:00.000Z",
      scope: "project",
      dashboard_item: 7,
    });
  });

  test("an existing annotation may take an insight or dashboard scope only with that parent", () => {
    expect(editScopes(annotation()).map(([scope]) => scope)).toEqual(["project", "organization"]);
    const both = annotation({
      dashboard_item: 7,
      insight_name: "Signups",
      dashboard_id: 3,
      dashboard_name: "Launch",
    });
    expect(editScopes(both)).toEqual([
      ["dashboard_item", "Insight: Signups"],
      ["dashboard", "Dashboard: Launch"],
      ["project", "This project"],
      ["organization", "Every project"],
    ]);
    expect(scopeInWords({ ...both, scope: "dashboard" })).toBe("Dashboard: Launch");
    expect(scopeInWords(annotation({ scope: "dashboard_item" }))).toBe("No insight");
  });

  test("places a 400 at the field its attr names", () => {
    expect(fieldOf("date_marker")).toBe("date");
    expect(fieldOf("content")).toBe("content");
    expect(["scope", "dashboard_item", "dashboard_id"].map(fieldOf)).toEqual([
      "scope",
      "scope",
      "scope",
    ]);
    expect(fieldOf(undefined)).toBe("form");
    expect(fieldOf("emoji")).toBe("form");
  });

  test("reads and writes the date input in UTC", () => {
    expect(inputValue("2026-12-02T10:30:45Z")).toBe("2026-12-02T10:30");
    expect(inputValue(null)).toBe("");
    expect(fromInputValue("2026-12-02T10:30")).toBe("2026-12-02T10:30:00Z");
    expect(fromInputValue("")).toBeNull();
  });
});

describe("the list page's form", () => {
  test("sends only what changed, the date in UTC", () => {
    const stored = annotation({ content: "Deploy", date_marker: "2026-12-02T10:00:00Z" });
    expect(changesOf(stored, draftOf(stored))).toEqual({});
    expect(changesOf(stored, { ...draftOf(stored), content: "Deploy v2" })).toEqual({
      content: "Deploy v2",
    });
    expect(
      changesOf(stored, { date: "2026-12-03T09:15", content: "Deploy", scope: "organization" }),
    ).toEqual({ date_marker: "2026-12-03T09:15:00Z", scope: "organization" });
    expect(changesOf(stored, { ...draftOf(stored), date: "" })).toEqual({ date_marker: null });
  });

  test("creates with every field", () => {
    expect(draftBody({ date: "2026-12-03T09:15", content: "Launch", scope: "project" })).toEqual({
      content: "Launch",
      date_marker: "2026-12-03T09:15:00Z",
      scope: "project",
    });
  });

  test("reads a query's interval, a day by default", () => {
    expect(intervalOf({ interval: "week" })).toBe("week");
    expect(intervalOf({ interval: "fortnight" })).toBe("day");
    expect(intervalOf({})).toBe("day");
  });
});
