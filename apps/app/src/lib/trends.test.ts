import { describe, expect, test } from "vite-plus/test";

import {
  buildTrendsQuery,
  changedFormula,
  filledFormulas,
  parseTrendsSearch,
  sameFormulas,
  seriesLetter,
} from "@/lib/trends";

test("series are lettered from A, as formulas call them", () => {
  expect([0, 1, 4, 25].map(seriesLetter)).toEqual(["A", "B", "E", "Z"]);
});

describe("parseTrendsSearch", () => {
  test("defaults: one $pageview series, no compare, no formulas", () => {
    expect(parseTrendsSearch({})).toEqual({
      series: [{ event: "$pageview", math: "total" }],
      range: "-7d",
      interval: "day",
      breakdown: undefined,
      compare: undefined,
      formulas: undefined,
    });
  });

  test("keeps formulas as typed, drops blank ones and blank names", () => {
    const search = parseTrendsSearch({
      formulas: [
        { formula: " a / b * 100 ", name: "Cart rate" },
        { formula: "   ", name: "Blank" },
        { formula: "A + B", name: "  " },
        "A",
        { name: "No formula" },
      ],
      compare: true,
    });
    expect(search.formulas).toEqual([
      { formula: " a / b * 100 ", name: "Cart rate" },
      { formula: "A + B" },
    ]);
    expect(search.compare).toBe(true);
  });

  test("no formula left, or not a list, is formula mode off", () => {
    expect(parseTrendsSearch({ formulas: [{ formula: "" }] }).formulas).toBeUndefined();
    expect(parseTrendsSearch({ formulas: "A / B" }).formulas).toBeUndefined();
    expect(parseTrendsSearch({ compare: "true" }).compare).toBeUndefined();
  });
});

describe("buildTrendsQuery", () => {
  const search = parseTrendsSearch({
    series: [{ event: "add_to_cart" }, { event: "$pageview", math: "dau" }],
  });

  test("without formulas sends no trendsFilter", () => {
    expect(buildTrendsQuery(search, 7)).toEqual({
      kind: "TrendsQuery",
      series: [
        { kind: "EventsNode", event: "add_to_cart", math: "total" },
        { kind: "EventsNode", event: "$pageview", math: "dau" },
      ],
      dateRange: { date_from: "-7d" },
      interval: "day",
    });
  });

  test("sends the filled formulas as formulaNodes, a name as custom_name", () => {
    const query = buildTrendsQuery(
      {
        ...search,
        breakdown: "$browser",
        compare: true,
        formulas: [{ formula: "A / B * 100" }, { formula: " " }, { formula: "A - B", name: "Gap" }],
      },
      7,
    );
    expect(query.trendsFilter).toEqual({
      formulaNodes: [{ formula: "A / B * 100" }, { formula: "A - B", custom_name: "Gap" }],
    });
    expect(query.compareFilter).toEqual({ compare: true });
    expect(query.breakdownFilter).toEqual({
      breakdowns: [{ property: "$browser", type: "event" }],
      breakdown_limit: 7,
    });
  });

  test("blank formulas alone send none", () => {
    expect(buildTrendsQuery({ ...search, formulas: [{ formula: "" }] }, 7)).not.toHaveProperty(
      "trendsFilter",
    );
  });
});

describe("applying formulas", () => {
  const applied = [{ formula: "A / B" }, { formula: "A + B", name: "Sum" }];

  test("blank rows don't change the query; a name does", () => {
    expect(sameFormulas([...applied, { formula: "" }], applied)).toBe(true);
    expect(sameFormulas([{ formula: "A / B" }, { formula: "A + B" }], applied)).toBe(false);
    expect(
      filledFormulas([
        { formula: "", name: "x" },
        { formula: "A", name: "" },
      ]),
    ).toEqual([{ formula: "A" }]);
  });

  test("the changed formula is the first whose text differs at its place", () => {
    expect(changedFormula([{ formula: "A // B" }, applied[1]!], applied)).toBe("A // B");
    expect(changedFormula([...applied, { formula: "B / A" }], applied)).toBe("B / A");
    expect(changedFormula([applied[0]!, { formula: "A + B" }], applied)).toBeUndefined();
    expect(changedFormula([applied[1]!], applied)).toBe("A + B");
  });
});
