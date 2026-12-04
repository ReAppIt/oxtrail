import { describe, expect, test } from "vite-plus/test";

import type { FeatureFlag, FlagFilters, GroupType } from "@/lib/api";
import {
  bodyOf,
  changesOf,
  distributeEqually,
  filterInWords,
  formOf,
  move,
  newCondition,
  newFilter,
  operatorsFor,
  placeOf,
  rebase,
  rolloutInWords,
  seedVariants,
  snippets,
  valueOf,
  variantDraft,
  variantSum,
} from "@/lib/flags";

function flag(changes: Partial<FeatureFlag> = {}): FeatureFlag {
  return {
    id: 7,
    key: "checkout",
    name: "New checkout",
    filters: {
      groups: [
        {
          properties: [{ key: "plan", type: "person", operator: "exact", value: "pro" }],
          rollout_percentage: null,
          variant: null,
          aggregation_group_type_index: null,
          sort_key: "a1",
        },
      ],
      multivariate: null,
      aggregation_group_type_index: null,
      payloads: { true: '{"limit": 5}' },
    },
    active: true,
    archived: false,
    deleted: false,
    version: 3,
    created_at: "2026-12-04T10:00:00.000Z",
    updated_at: "2026-12-04T10:00:00.000Z",
    created_by: null,
    last_modified_by: null,
    ensure_experience_continuity: false,
    is_remote_configuration: false,
    evaluation_runtime: "all",
    bucketing_identifier: "distinct_id",
    tags: [],
    last_called_at: null,
    ...changes,
  };
}

const variants = {
  multivariate: {
    variants: [
      { key: "control", name: "", rollout_percentage: 50 },
      { key: "test", name: "Blue", rollout_percentage: 50 },
    ],
  },
  payloads: { control: '"red"', test: '"blue"' },
};

const company: GroupType = {
  group_type: "company",
  group_type_index: 0,
  name_singular: null,
  name_plural: "companies",
  created_at: "2026-12-04T10:00:00.000Z",
};

describe("the form and its request", () => {
  test("a new flag starts as PostHog's: one condition set at 0%, on, for every SDK", () => {
    expect(bodyOf(formOf())).toEqual({
      key: "",
      name: "",
      active: true,
      is_remote_configuration: false,
      ensure_experience_continuity: false,
      evaluation_runtime: "all",
      filters: {
        groups: [{ properties: [], rollout_percentage: 0, variant: null }],
        multivariate: null,
        aggregation_group_type_index: null,
        payloads: {},
      },
    });
  });

  test("a stored flag comes back as it was stored, keys the editor doesn't know included", () => {
    const stored = flag({ filters: { ...flag().filters, early_exit: true } });
    expect(bodyOf(formOf(stored), stored).filters).toEqual(stored.filters);
    expect(changesOf(formOf(stored), stored)).toEqual({});
  });

  test("only what changed is sent; a changed filter sends the whole filters", () => {
    const stored = flag();
    const form = formOf(stored);
    expect(changesOf({ ...form, name: "Faster checkout" }, stored)).toEqual({
      name: "Faster checkout",
    });
    const condition = form.conditions[0];
    const typed = {
      ...form,
      conditions: [{ ...condition, rollout: "25" }],
    };
    const changes = changesOf(typed, stored);
    expect(Object.keys(changes)).toEqual(["filters"]);
    expect(changes.filters).toMatchObject({
      groups: [{ rollout_percentage: 25, sort_key: "a1", properties: [{ value: "pro" }] }],
    });
  });

  test("a typed value takes its operator's shape: lines, a number, the operator, or text", () => {
    const draft = newFilter(null);
    expect(valueOf({ ...draft, value: "pro\n team \n\n" })).toEqual(["pro", "team"]);
    expect(valueOf({ ...draft, filter: { ...draft.filter, operator: "gt" }, value: "5" })).toBe(5);
    expect(valueOf({ ...draft, filter: { ...draft.filter, operator: "gt" }, value: "x" })).toBe(
      "x",
    );
    expect(valueOf({ ...draft, filter: { ...draft.filter, operator: "is_set" } })).toBe("is_set");
    expect(
      valueOf({ ...draft, filter: { ...draft.filter, operator: "icontains" }, value: "" }),
    ).toBeNull();
    const dependency = { ...draft, filter: { key: "4", type: "flag" as const } };
    expect(valueOf({ ...dependency, value: "true" })).toBe(true);
    expect(valueOf({ ...dependency, value: "test" })).toBe("test");
  });

  test("a rollout typed as text goes as typed, for the server to refuse in its words", () => {
    const form = formOf(flag());
    const body = bodyOf({ ...form, conditions: [{ ...form.conditions[0], rollout: "lots" }] });
    expect(body.filters).toMatchObject({ groups: [{ rollout_percentage: "lots" }] });
  });

  test("variants carry their payloads by key; a renamed variant takes its payload along", () => {
    const stored = flag({ filters: { ...flag().filters, ...variants } });
    const form = formOf(stored);
    expect(form.kind).toBe("multivariate");
    const [control, test] = form.variants;
    const renamed = {
      ...form,
      variants: [{ ...control, variant: { ...control.variant, key: "red" } }, test],
    };
    expect(bodyOf(renamed).filters).toMatchObject({
      multivariate: { variants: [{ key: "red" }, { key: "test" }] },
      payloads: { red: '"red"', test: '"blue"' },
    });
  });

  test("a boolean flag drops condition variants; remote config serves one payload to everyone", () => {
    const stored = flag({ filters: { ...flag().filters, ...variants } });
    const form = formOf(stored);
    form.conditions[0].condition = { ...form.conditions[0].condition, variant: "test" };
    const boolean = bodyOf({ ...form, kind: "boolean", payload: "1" }).filters as {
      groups: { variant: unknown }[];
      multivariate: unknown;
      payloads: unknown;
    };
    expect(boolean.groups[0].variant).toBeNull();
    expect(boolean.multivariate).toBeNull();
    expect(boolean.payloads).toEqual({ true: "1" });
    expect(bodyOf({ ...form, kind: "remote_config", payload: '{"a": 1}' })).toMatchObject({
      is_remote_configuration: true,
      filters: {
        groups: [{ properties: [], rollout_percentage: 100, variant: null }],
        multivariate: null,
        payloads: { true: '{"a": 1}' },
      },
    });
  });

  test("a new condition set and filter follow what the flag matches", () => {
    expect(newCondition(0).condition).toEqual({
      properties: [],
      rollout_percentage: 100,
      variant: null,
      aggregation_group_type_index: 0,
    });
    expect(newFilter(0).filter).toMatchObject({ type: "group", group_type_index: 0 });
    expect(newFilter(null).filter).toMatchObject({ type: "person" });
  });
});

describe("variants", () => {
  test("the sum adds what's typed and is null while one isn't a number", () => {
    const [control, test] = seedVariants();
    expect(variantSum([control, test])).toBe(100);
    expect(variantSum([{ ...control, rollout: "45" }, test])).toBe(95);
    expect(
      variantSum([
        { ...control, rollout: "33.3" },
        { ...test, rollout: "66.7" },
      ]),
    ).toBe(100);
    expect(variantSum([{ ...control, rollout: "half" }, test])).toBeNull();
  });

  test("distribute equally gives whole shares and the rounding to the last", () => {
    const three = [0, 1, 2].map((at) => variantDraft({ key: `v${at}`, rollout_percentage: 0 }));
    expect(distributeEqually(three).map((draft) => draft.rollout)).toEqual(["33", "33", "34"]);
    const six = [0, 1, 2, 3, 4, 5].map((at) =>
      variantDraft({ key: `v${at}`, rollout_percentage: 0 }),
    );
    expect(distributeEqually(six).map((draft) => draft.rollout)).toEqual([
      "17",
      "17",
      "17",
      "17",
      "17",
      "15",
    ]);
    expect(variantSum(distributeEqually(six))).toBe(100);
  });
});

describe("reorder", () => {
  test("moves one item and leaves the rest in order; out of range is no move", () => {
    expect(move(["a", "b", "c"], 2, 0)).toEqual(["c", "a", "b"]);
    expect(move(["a", "b", "c"], 0, 1)).toEqual(["b", "a", "c"]);
    const same = ["a", "b"];
    expect(move(same, 1, 2)).toBe(same);
    expect(move(same, 0, -1)).toBe(same);
  });

  test("a moved condition set keeps its filters, so the request lists them in the new order", () => {
    const stored = flag();
    const form = formOf(stored);
    const second = newCondition(null);
    const moved = { ...form, conditions: move([...form.conditions, second], 1, 0) };
    const groups = (bodyOf(moved).filters as { groups: { properties: unknown[] }[] }).groups;
    expect(groups.map((group) => group.properties.length)).toEqual([0, 1]);
  });
});

describe("the rollout in words", () => {
  test("off, everyone, a share, filters, several sets, variants", () => {
    const base = flag();
    expect(rolloutInWords({ ...base, active: false }, [])).toBe("Off");
    expect(rolloutInWords({ ...base, archived: true }, [])).toBe("Archived");
    expect(rolloutInWords(base, [])).toBe("100% of users matching 1 filter");
    const everyone = { groups: [{ properties: [], rollout_percentage: 100 }] };
    expect(rolloutInWords({ ...base, filters: everyone }, [])).toBe("Everyone");
    const half = { groups: [{ properties: [], rollout_percentage: 50 }] };
    expect(rolloutInWords({ ...base, filters: half }, [])).toBe("50% of users");
    const none = { groups: [{ properties: [], rollout_percentage: 0 }] };
    expect(rolloutInWords({ ...base, filters: none }, [])).toBe("No users");
    const two = { groups: [...half.groups, ...base.filters.groups!] };
    expect(rolloutInWords({ ...base, filters: two }, [])).toBe("2 condition sets");
    expect(rolloutInWords({ ...base, filters: { ...everyone, ...variants } }, [])).toBe(
      "Everyone · 2 variants",
    );
    expect(rolloutInWords({ ...base, is_remote_configuration: true }, [])).toBe(
      "Everyone · remote config",
    );
  });

  test("a group flag names its group type", () => {
    const filters = {
      groups: [{ properties: [], rollout_percentage: 30, aggregation_group_type_index: 0 }],
      aggregation_group_type_index: 0,
    };
    expect(rolloutInWords({ ...flag(), filters }, [company])).toBe("30% of companies");
    expect(rolloutInWords({ ...flag(), filters }, [])).toBe("30% of groups of type 0");
  });

  test("a filter in words", () => {
    expect(
      filterInWords({ key: "plan", type: "person", operator: "exact", value: ["pro", "team"] }),
    ).toBe("plan equals pro or team");
    expect(
      filterInWords({ key: "email", type: "person", operator: "is_set", value: "is_set" }),
    ).toBe("email is set");
    expect(
      filterInWords(
        { key: "4", type: "flag", operator: "flag_evaluates_to", value: true },
        () => "beta",
      ),
    ).toBe("flag beta is on");
  });

  test("operators follow the property's type and keep the one in use", () => {
    expect(operatorsFor("DateTime")).toEqual([
      "is_date_exact",
      "is_date_before",
      "is_date_after",
      "is_set",
      "is_not_set",
    ]);
    expect(operatorsFor("Numeric")).toContain("gt");
    expect(operatorsFor("Numeric")).not.toContain("regex");
    expect(operatorsFor("Boolean", "icontains")[0]).toBe("icontains");
  });
});

describe("where a refusal shows", () => {
  const form = formOf(flag({ filters: { ...flag().filters, ...variants } }));
  const at = (attr: string | undefined, code: string, message: string) =>
    placeOf({ attr, code, message }, form);

  test("a field the attr names", () => {
    expect(at("key", "unique", "There is already a feature flag with this key.")).toEqual({
      place: { field: "key" },
      message: "There is already a feature flag with this key.",
    });
    expect(at(undefined, "invalid", "Cannot enable an archived feature flag.").place).toEqual({
      field: "form",
    });
  });

  test("the variants table, a variant, a payload, by the path or the code", () => {
    expect(
      at(
        "filters",
        "cross_field.variant_rollout_sum_not_100",
        "multivariate.variants: Variant rollout percentages must sum to 100, got 90.",
      ),
    ).toEqual({
      place: { field: "variants" },
      message: "Variant rollout percentages must sum to 100, got 90.",
    });
    expect(
      at(
        "filters",
        "structural.multivariate.variants[].rollout_percentage.max_value",
        "multivariate.variants[1].rollout_percentage: Ensure this value is less than or equal to 100.",
      ).place,
    ).toEqual({ field: "variant", variant: 1, part: "rollout" });
    expect(
      at(
        "filters",
        "reserved_variant_key",
        'The variant key "test" is reserved. Choose another key.',
      ).place,
    ).toEqual({ field: "variant", variant: 1, part: "key" });
    expect(
      at(
        "filters",
        "structural.payloads.invalid_payload_json",
        "payloads: Payload for key 'control' is not valid JSON.",
      ),
    ).toEqual({
      place: { field: "variant", variant: 0, part: "payload" },
      message: "Payload for key 'control' is not valid JSON.",
    });
  });

  test("a condition set, its rollout, its variant, one of its filters", () => {
    expect(
      at(
        "filters",
        "structural.groups[].rollout_percentage.max_value",
        "groups[0].rollout_percentage: Ensure this value is less than or equal to 100.",
      ),
    ).toEqual({
      place: { field: "condition", condition: 0, part: "rollout" },
      message: "Ensure this value is less than or equal to 100.",
    });
    expect(
      at(
        "filters",
        "cross_field.group_variant_not_a_variant",
        "groups[0].variant: Variant override 'x' does not match any variant key.",
      ).place,
    ).toEqual({ field: "condition", condition: 0, part: "variant" });
    expect(
      at(
        "filters",
        "cross_field.date_value_not_parseable",
        "groups[0].properties[2].value: Invalid date value: soon.",
      ),
    ).toEqual({
      place: { field: "condition", condition: 0, filter: 2 },
      message: "Invalid date value: soon.",
    });
    expect(
      at("groups[1].properties[0]", "invalid_input", "Oxtrail doesn't support cohorts yet.").place,
    ).toEqual({ field: "condition", condition: 1, filter: 0 });
    expect(
      at("filters", "invalid_input", "Feature flags must have at least one condition set (group).")
        .place,
    ).toEqual({ field: "conditions" });
  });
});

describe("a conflict", () => {
  test("keeps what was typed where it was changed and takes the saved flag elsewhere", () => {
    const before = flag();
    const latest = flag({ version: 4, name: "Renamed by Ben", ensure_experience_continuity: true });
    const form = formOf(before);
    const typed = { ...form, conditions: [{ ...form.conditions[0], rollout: "40" }] };
    const merged = rebase(typed, before, latest);
    expect(merged.name).toBe("Renamed by Ben");
    expect(merged.continuity).toBe(true);
    expect(merged.conditions[0].rollout).toBe("40");
    expect(changesOf(merged, latest)).toEqual({
      filters: expect.objectContaining({
        groups: [expect.objectContaining({ rollout_percentage: 40 })],
      }),
    });
  });

  test("keeps the variants typed and takes a condition someone else changed", () => {
    const variants = {
      variants: [
        { key: "control", rollout_percentage: 50 },
        { key: "test", rollout_percentage: 50 },
      ],
    };
    const before = flag({ filters: { ...flag().filters, multivariate: variants } });
    const latest = flag({
      version: 4,
      filters: {
        ...before.filters,
        groups: [{ ...before.filters.groups![0], rollout_percentage: 50 }],
      },
    });
    const form = formOf(before);
    const typed = {
      ...form,
      variants: [
        { ...form.variants[0], rollout: "60" },
        { ...form.variants[1], rollout: "40" },
      ],
    };
    const merged = rebase(typed, before, latest);
    expect(merged.conditions[0].rollout).toBe("50");
    expect(merged.variants.map((draft) => draft.rollout)).toEqual(["60", "40"]);
    const { filters } = changesOf(merged, latest) as { filters: FlagFilters };
    expect(filters.groups?.[0].rollout_percentage).toBe(50);
    expect(filters.multivariate?.variants.map((variant) => variant.rollout_percentage)).toEqual([
      60, 40,
    ]);
  });
});

describe("snippets", () => {
  test("posthog-js and posthog-node read the real key; a runtime leaves out the other SDK", () => {
    const project = { token: "phc_x", host: "https://oxtrail.example" };
    const both = snippets(flag(), project, []);
    expect(both.js).toContain('posthog.getFeatureFlagResult("checkout")');
    expect(both.js).toContain('api_host: "https://oxtrail.example"');
    expect(both.node).toContain('posthog.getFeatureFlagResult("checkout", "<distinct id>")');
    expect(snippets({ ...flag(), evaluation_runtime: "client" }, project, []).node).toBeNull();
    expect(snippets({ ...flag(), evaluation_runtime: "server" }, project, []).js).toBeNull();
    const grouped = snippets(
      { ...flag(), filters: { groups: [], aggregation_group_type_index: 0 } },
      project,
      [company],
    );
    expect(grouped.js).toContain('posthog.group("company", "<group key>")');
    expect(grouped.node).toContain('groups: { "company": "<group key>" }');
  });
});
