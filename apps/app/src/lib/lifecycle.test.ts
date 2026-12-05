import { describe, expect, test } from "vite-plus/test";

import type { LifecycleRow } from "@/lib/api";
import {
  buildLifecycleQuery,
  lifecyclePoints,
  parseLifecycleSearch,
  refusedField,
  shownStatuses,
  statusLabel,
  toggledStatuses,
} from "@/lib/lifecycle";

describe("parseLifecycleSearch", () => {
  test("defaults: $pageview over the last 30 days by day, every status shown", () => {
    expect(parseLifecycleSearch({})).toEqual({
      event: "$pageview",
      range: "-30d",
      interval: "day",
      hidden: undefined,
    });
  });

  test("keeps known hidden statuses in PostHog's order and drops the rest", () => {
    const search = parseLifecycleSearch({
      event: "",
      range: "-90d",
      interval: "week",
      hidden: ["dormant", "zombie", "new"],
    });
    expect(search).toEqual({
      event: "",
      range: "-90d",
      interval: "week",
      hidden: ["new", "dormant"],
    });
    expect(parseLifecycleSearch({ range: "-3y", interval: "year" })).toMatchObject({
      range: "-30d",
      interval: "day",
    });
  });
});

describe("buildLifecycleQuery", () => {
  test("one series, all events as null, no filter while every status shows", () => {
    expect(buildLifecycleQuery({ event: "", range: "-7d", interval: "day" })).toEqual({
      kind: "LifecycleQuery",
      series: [{ kind: "EventsNode", event: null }],
      dateRange: { date_from: "-7d" },
      interval: "day",
    });
  });

  test("hidden statuses become the shown ones in toggledLifecycles, read back the same", () => {
    const query = buildLifecycleQuery({
      event: "$pageview",
      range: "-30d",
      interval: "week",
      hidden: ["dormant"],
    });
    expect(query.lifecycleFilter).toEqual({
      toggledLifecycles: ["new", "returning", "resurrecting"],
    });
    expect(toggledStatuses(query)).toEqual(["new", "returning", "resurrecting"]);
    expect(toggledStatuses({ kind: "LifecycleQuery" })).toEqual(shownStatuses(undefined));
  });
});

test("points per period carry each shown status, dormant below zero", () => {
  const row = (status: LifecycleRow["status"], data: number[]): LifecycleRow => ({
    status,
    data,
    count: data.reduce((sum, value) => sum + value, 0),
    labels: ["1-Jan-2026", "2-Jan-2026"],
    days: ["2026-01-01", "2026-01-02"],
    label: `$pageview - ${status}`,
    custom_name: null,
  });
  const rows = [
    row("new", [2, 0]),
    row("returning", [0, 1]),
    row("resurrecting", [0, 0]),
    row("dormant", [0, -1]),
  ];
  expect(lifecyclePoints(rows, ["new", "dormant"])).toEqual([
    { label: "1-Jan-2026", new: 2, dormant: 0 },
    { label: "2-Jan-2026", new: 0, dormant: -1 },
  ]);
  expect(statusLabel("resurrecting")).toBe("Resurrecting");
});

test("a refusal goes beside the control it names", () => {
  expect(
    refusedField(
      "This range has more than 50000 hours: pick a longer interval or a shorter range.",
    ),
  ).toBe("range");
  expect(refusedField("`intervalCount` is 366; it can be 1 to 365.")).toBe("count");
  expect(refusedField("The stickiness criteria's value is 0; it can be 1 to 1000000.")).toBe(
    "criteria",
  );
  expect(refusedField("Lifecycle insights require at least one series.")).toBe("event");
  expect(refusedField("The StickinessQuery isn't valid: invalid type: floating point `1.5`")).toBe(
    undefined,
  );
});
