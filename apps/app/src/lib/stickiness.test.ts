import { describe, expect, test } from "vite-plus/test";

import type { StickinessRow } from "@/lib/api";
import {
  buildStickinessQuery,
  parseStickinessSearch,
  stickinessName,
  stickinessPoints,
} from "@/lib/stickiness";

describe("parseStickinessSearch", () => {
  test("defaults: $pageview over the last 30 days by day, no criteria", () => {
    expect(parseStickinessSearch({})).toEqual({
      event: "$pageview",
      range: "-30d",
      interval: "day",
      count: undefined,
      operator: undefined,
      value: undefined,
      compare: undefined,
      cumulative: undefined,
    });
  });

  test("keeps numbers as typed, and a value only with an operator", () => {
    expect(parseStickinessSearch({ count: 2, operator: "gte", value: " 0 " })).toMatchObject({
      count: "2",
      operator: "gte",
      value: "0",
    });
    expect(parseStickinessSearch({ operator: "lte" }).value).toBe("1");
    expect(parseStickinessSearch({ operator: "gt", value: "3" })).toMatchObject({
      operator: undefined,
      value: undefined,
    });
  });
});

describe("buildStickinessQuery", () => {
  test("the plain query", () => {
    expect(buildStickinessQuery(parseStickinessSearch({ event: "" }))).toEqual({
      kind: "StickinessQuery",
      series: [{ kind: "EventsNode", event: null }],
      dateRange: { date_from: "-30d" },
      interval: "day",
    });
  });

  test("interval count, criteria, cumulative and compare as PostHog names them", () => {
    const query = buildStickinessQuery({
      event: "signed_up",
      range: "-90d",
      interval: "week",
      count: "2",
      operator: "exact",
      value: "3",
      compare: true,
      cumulative: true,
    });
    expect(query).toEqual({
      kind: "StickinessQuery",
      series: [{ kind: "EventsNode", event: "signed_up" }],
      dateRange: { date_from: "-90d" },
      interval: "week",
      intervalCount: 2,
      stickinessFilter: {
        computedAs: "cumulative",
        stickinessCriteria: { operator: "exact", value: 3 },
      },
      compareFilter: { compare: true },
    });
  });

  test("a number the server will refuse is sent as typed", () => {
    const query = buildStickinessQuery({
      event: "$pageview",
      range: "-7d",
      interval: "day",
      count: "0",
      operator: "gte",
      value: "1.5",
    });
    expect(query.intervalCount).toBe(0);
    expect(query.stickinessFilter).toEqual({ stickinessCriteria: { operator: "gte", value: 1.5 } });
  });
});

test("rows are named by series and period, and pointed by number of intervals", () => {
  const row = (data: number[], compare_label?: "current" | "previous"): StickinessRow => ({
    data,
    count: data.reduce((sum, value) => sum + value, 0),
    labels: ["1 day", "2 days"],
    days: [1, 2],
    label: "$pageview",
    order: 0,
    custom_name: null,
    compare_label,
  });
  const rows = [row([3, 1], "current"), row([2, 0], "previous")];
  expect(rows.map(stickinessName)).toEqual(["$pageview", "$pageview (previous period)"]);
  expect(stickinessPoints(rows)).toEqual([
    { label: "1 day", s0: 3, s1: 2 },
    { label: "2 days", s0: 1, s1: 0 },
  ]);
});
