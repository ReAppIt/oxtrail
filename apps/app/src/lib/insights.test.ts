import { describe, expect, test } from "vite-plus/test";

import type { TrendsRow } from "@/lib/api";
import { describeQuery, formulasOf, rowName, trendsNames } from "@/lib/insights";

const series = [
  { kind: "EventsNode", event: "add_to_cart" },
  { kind: "EventsNode", event: "$pageview" },
];

function row(change: Partial<TrendsRow>): TrendsRow {
  return {
    data: [1],
    labels: ["1-Dec-2026"],
    days: ["2026-12-01"],
    count: 1,
    label: "add_to_cart",
    order: 0,
    custom_name: null,
    ...change,
  };
}

test("formulasOf reads formulaNodes, else formulas, else formula", () => {
  expect(
    formulasOf({
      trendsFilter: { formulaNodes: [{ formula: "A", custom_name: "a" }], formula: "B" },
    }),
  ).toEqual([{ formula: "A", custom_name: "a" }]);
  expect(formulasOf({ trendsFilter: { formulaNodes: [], formulas: ["A", "B"] } })).toEqual([
    { formula: "A" },
    { formula: "B" },
  ]);
  expect(formulasOf({ trendsFilter: { formulas: [], formula: "A * 2" } })).toEqual([
    { formula: "A * 2" },
  ]);
  expect(formulasOf({ series })).toEqual([]);
});

describe("rows of a formula", () => {
  const query = {
    kind: "TrendsQuery",
    series,
    trendsFilter: { formulaNodes: [{ formula: "A / B * 100" }] },
  };

  test("take the label the answer gives them", () => {
    const names = trendsNames(query);
    expect(names).toEqual([null]);
    expect(rowName(row({ label: "Formula (A / B * 100)" }), names)).toBe("Formula (A / B * 100)");
    expect(rowName(row({ label: "Cart rate", custom_name: "Cart rate" }), names)).toBe("Cart rate");
  });

  test("by breakdown: the value alone for one formula, both for several", () => {
    const one = row({ label: "Formula (A / B * 100)", breakdown_value: "Chrome" });
    expect(rowName(one, [null])).toBe("Chrome");
    expect(rowName({ ...one, order: 1, label: "Formula (A - B)" }, [null, null])).toBe(
      "Formula (A - B) – Chrome",
    );
  });

  test("the previous period's rows say so", () => {
    expect(
      rowName(row({ label: "Formula (A / B * 100)", compare_label: "previous" }), [null]),
    ).toBe("Formula (A / B * 100) (previous period)");
    expect(rowName(row({ compare_label: "current" }), ["add_to_cart"])).toBe("add_to_cart");
  });

  test("an unnamed insight is named after its formulas, then its series", () => {
    expect(describeQuery(query)).toBe("A / B * 100 on add_to_cart, $pageview");
    expect(
      describeQuery({
        kind: "InsightVizNode",
        source: {
          ...query,
          trendsFilter: { formulaNodes: [{ formula: "A / B", custom_name: "Rate" }] },
        },
      }),
    ).toBe("Rate on add_to_cart, $pageview");
    expect(describeQuery({ kind: "TrendsQuery", series })).toBe("add_to_cart, $pageview");
  });
});
