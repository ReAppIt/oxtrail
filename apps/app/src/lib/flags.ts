import type {
  EvaluationRuntime,
  FeatureFlag,
  FlagCondition,
  FlagFilters,
  FlagProperty,
  FlagVariant,
  GroupType,
} from "@/lib/api";
import { plural } from "@/lib/groups";
import { numberOrText, same } from "@/lib/surveys";

export type FlagKind = "boolean" | "multivariate" | "remote_config";

export const FLAG_KINDS = [
  ["boolean", "Boolean: on or off"],
  ["multivariate", "Multiple variants"],
  ["remote_config", "Remote config: one payload for everyone"],
] as const satisfies readonly (readonly [FlagKind, string])[];

export const RUNTIMES = [
  ["all", "Client and server SDKs"],
  ["client", "Client SDKs only: browsers and apps"],
  ["server", "Server SDKs only"],
] as const satisfies readonly (readonly [EvaluationRuntime, string])[];

/** PostHog's operators, in the portal's words. */
export const OPERATOR_NAMES: Record<string, string> = {
  exact: "equals",
  is_not: "doesn't equal",
  icontains: "contains",
  not_icontains: "doesn't contain",
  icontains_multi: "contains any of",
  not_icontains_multi: "contains none of",
  starts_with: "starts with",
  not_starts_with: "doesn't start with",
  ends_with: "ends with",
  not_ends_with: "doesn't end with",
  regex: "matches regex",
  not_regex: "doesn't match regex",
  gt: "greater than",
  gte: "at least",
  lt: "less than",
  lte: "at most",
  is_set: "is set",
  is_not_set: "is not set",
  is_date_exact: "is on",
  is_date_before: "is before",
  is_date_after: "is after",
  semver_eq: "is version",
  semver_neq: "isn't version",
  semver_gt: "is a version after",
  semver_gte: "is at least version",
  semver_lt: "is a version before",
  semver_lte: "is at most version",
  semver_tilde: "is a patch of version (~)",
  semver_caret: "is compatible with version (^)",
  semver_wildcard: "matches version pattern",
  flag_evaluates_to: "evaluates to",
  in: "is in",
  not_in: "is not in",
};

const SET = ["is_set", "is_not_set"];
const TEXT = [
  "exact",
  "is_not",
  "icontains",
  "not_icontains",
  "starts_with",
  "not_starts_with",
  "ends_with",
  "not_ends_with",
  "regex",
  "not_regex",
  "icontains_multi",
  "not_icontains_multi",
];
const NUMBER = ["gt", "gte", "lt", "lte"];
const DATE = ["is_date_exact", "is_date_before", "is_date_after"];
const SEMVER = [
  "semver_eq",
  "semver_neq",
  "semver_gt",
  "semver_gte",
  "semver_lt",
  "semver_lte",
  "semver_tilde",
  "semver_caret",
  "semver_wildcard",
];

/** The operators offered for a property of `propertyType` (its definition's), the one in use kept. */
export function operatorsFor(propertyType: string | null | undefined, current?: string | null) {
  const offered = (() => {
    switch (propertyType) {
      case "String":
        return [...TEXT, ...SEMVER, ...SET];
      case "Numeric":
        return ["exact", "is_not", ...NUMBER, ...SET];
      case "DateTime":
        return [...DATE, ...SET];
      case "Boolean":
        return ["exact", "is_not", ...SET];
      default:
        return [...TEXT, ...NUMBER, ...DATE, ...SEMVER, ...SET];
    }
  })();
  return current && !offered.includes(current) ? [current, ...offered] : offered;
}

/** How an operator takes its value: none, one a line, or one. */
export function valueShape(operator: string | null | undefined): "none" | "lines" | "one" {
  if (operator && SET.includes(operator)) return "none";
  if (
    operator === "exact" ||
    operator === "is_not" ||
    operator === "icontains_multi" ||
    operator === "not_icontains_multi"
  )
    return "lines";
  return "one";
}

/** A filter in the editor; `value` is the text typed, `original` the stored filter it began as. */
export type FilterDraft = {
  key: number;
  filter: FlagProperty;
  value: string;
  original: FlagProperty | null;
};

/** A condition set in the editor; `key` stays with it while it moves. */
export type ConditionDraft = {
  key: number;
  condition: FlagCondition;
  filters: FilterDraft[];
  rollout: string;
};

export type VariantDraft = { key: number; variant: FlagVariant; rollout: string; payload: string };

/** The editor's fields as typed; `bodyOf` turns them into a request. */
export type FlagForm = {
  key: string;
  name: string;
  active: boolean;
  kind: FlagKind;
  /** The payload of `true`: a boolean or remote config flag's. */
  payload: string;
  variants: VariantDraft[];
  /** Who the conditions match: users (`null`) or a group type's index. */
  aggregation: number | null;
  conditions: ConditionDraft[];
  continuity: boolean;
  runtime: EvaluationRuntime;
};

let nextKey = 0;

function draftKey() {
  nextKey += 1;
  return nextKey;
}

/** A stored value as the text the editor shows: a list one a line. */
export function textOf(value: unknown): string {
  if (value === null || value === undefined) return "";
  if (Array.isArray(value)) return value.map(textOf).join("\n");
  return typeof value === "string" ? value : JSON.stringify(value);
}

function rolloutText(rollout: number | null | undefined) {
  return rollout === null || rollout === undefined ? "100" : String(rollout);
}

export function filterDraft(filter: FlagProperty, original: FlagProperty | null = filter) {
  return {
    key: draftKey(),
    filter,
    value: SET.includes(filter.operator ?? "") ? "" : textOf(filter.value),
    original,
  } satisfies FilterDraft;
}

export function conditionDraft(condition: FlagCondition): ConditionDraft {
  return {
    key: draftKey(),
    condition,
    filters: (condition.properties ?? []).map((filter) => filterDraft(filter)),
    rollout: rolloutText(condition.rollout_percentage),
  };
}

export function variantDraft(variant: FlagVariant, payload = ""): VariantDraft {
  return { key: draftKey(), variant, rollout: String(variant.rollout_percentage), payload };
}

/** A new filter on what `aggregation` matches: a person property, or a group type's. */
export function newFilter(aggregation: number | null): FilterDraft {
  const filter: FlagProperty =
    aggregation === null
      ? { key: "", type: "person", operator: "exact", value: [] }
      : { key: "", type: "group", group_type_index: aggregation, operator: "exact", value: [] };
  return filterDraft(filter, null);
}

/** A dependency on another flag: it must answer `true`. */
export function newFlagFilter(): FilterDraft {
  return filterDraft({ key: "", type: "flag", operator: "flag_evaluates_to", value: true }, null);
}

/** A condition set added to the editor: everyone `aggregation` matches, at 100%. */
export function newCondition(aggregation: number | null): ConditionDraft {
  return conditionDraft({
    properties: [],
    rollout_percentage: 100,
    variant: null,
    aggregation_group_type_index: aggregation,
  });
}

/** `control` and `test` at 50% each, as PostHog seeds a new multivariate flag. */
export function seedVariants(): VariantDraft[] {
  return [
    variantDraft({ key: "control", name: "", rollout_percentage: 50 }),
    variantDraft({ key: "test", name: "", rollout_percentage: 50 }),
  ];
}

export function kindOf(flag: Pick<FeatureFlag, "filters" | "is_remote_configuration">): FlagKind {
  if (flag.is_remote_configuration) return "remote_config";
  return (flag.filters.multivariate?.variants.length ?? 0) > 0 ? "multivariate" : "boolean";
}

export function formOf(flag?: FeatureFlag): FlagForm {
  const filters: FlagFilters = flag?.filters ?? {
    groups: [{ properties: [], rollout_percentage: 0, variant: null }],
    multivariate: null,
    payloads: {},
  };
  const payloads = filters.payloads ?? {};
  return {
    key: flag?.key ?? "",
    name: flag?.name ?? "",
    active: flag?.active ?? true,
    kind: flag ? kindOf(flag) : "boolean",
    payload: payloads.true ?? "",
    variants: (filters.multivariate?.variants ?? []).map((variant) =>
      variantDraft(variant, payloads[variant.key] ?? ""),
    ),
    aggregation: filters.aggregation_group_type_index ?? null,
    conditions: (filters.groups ?? []).map(conditionDraft),
    continuity: flag?.ensure_experience_continuity ?? false,
    runtime: flag?.evaluation_runtime ?? "all",
  };
}

const LISTED = ["exact", "is_not", "icontains_multi", "not_icontains_multi"];

/** A filter's value as the request sends it: the stored one while its text and operator are unchanged. */
export function valueOf({ filter, value, original }: FilterDraft): unknown {
  if (original && original.operator === filter.operator && textOf(original.value) === value) {
    return original.value;
  }
  const operator = filter.operator ?? "";
  if (filter.type === "flag") return value === "true" ? true : value === "false" ? false : value;
  if (SET.includes(operator)) return operator;
  if (LISTED.includes(operator)) {
    return value
      .split("\n")
      .map((line) => line.trim())
      .filter(Boolean);
  }
  if (NUMBER.includes(operator)) return numberOrText(value);
  return value === "" ? null : value;
}

/** A typed rollout as a number, the stored one while its text is unchanged; else as typed, for the server. */
function rolloutOf(text: string, stored: number | null | undefined) {
  return text === rolloutText(stored) ? stored : numberOrText(text);
}

function conditionOf(draft: ConditionDraft, kind: FlagKind): FlagCondition {
  const condition: FlagCondition = {
    ...draft.condition,
    properties: draft.filters.map((filter) => ({ ...filter.filter, value: valueOf(filter) })),
    rollout_percentage: rolloutOf(draft.rollout, draft.condition.rollout_percentage) as number,
  };
  if (kind !== "multivariate" && condition.variant) condition.variant = null;
  return condition;
}

export function filtersOf(form: FlagForm, base: FlagFilters = {}): FlagFilters {
  if (form.kind === "remote_config") {
    return {
      ...base,
      groups: [{ properties: [], rollout_percentage: 100, variant: null }],
      multivariate: null,
      aggregation_group_type_index: null,
      payloads: form.payload.trim() ? { true: form.payload } : {},
    };
  }
  const multivariate = form.kind === "multivariate";
  return {
    ...base,
    groups: form.conditions.map((draft) => conditionOf(draft, form.kind)),
    multivariate: multivariate
      ? {
          ...base.multivariate,
          variants: form.variants.map((draft) => ({
            ...draft.variant,
            rollout_percentage: rolloutOf(
              draft.rollout,
              draft.variant.rollout_percentage,
            ) as number,
          })),
        }
      : null,
    aggregation_group_type_index: form.aggregation,
    payloads: multivariate
      ? Object.fromEntries(
          form.variants
            .filter((draft) => draft.payload.trim())
            .map((draft) => [draft.variant.key, draft.payload]),
        )
      : form.payload.trim()
        ? { true: form.payload }
        : {},
  };
}

/** Every field the editor sets, as a create request sends them. */
export function bodyOf(form: FlagForm, base?: FeatureFlag): Record<string, unknown> {
  return {
    key: form.key,
    name: form.name,
    active: form.active,
    is_remote_configuration: form.kind === "remote_config",
    ensure_experience_continuity: form.continuity,
    evaluation_runtime: form.runtime,
    filters: filtersOf(form, base?.filters),
  };
}

/** Only the fields `form` changed in `flag`. */
export function changesOf(form: FlagForm, flag: FeatureFlag): Record<string, unknown> {
  const before = bodyOf(formOf(flag), flag);
  const after = bodyOf(form, flag);
  return Object.fromEntries(
    Object.entries(after).filter(([field, value]) => !same(value, before[field])),
  );
}

const FILTER_FIELDS = ["kind", "payload", "variants", "aggregation", "conditions"] as const;

/** A filter field of `form` without the editor's draft keys, to compare two forms by. */
function shapeOf(form: FlagForm, field: (typeof FILTER_FIELDS)[number]): unknown {
  if (field === "variants") {
    return form.variants.map(({ variant, rollout, payload }) => ({ variant, rollout, payload }));
  }
  if (field === "conditions") {
    return form.conditions.map(({ condition, rollout, filters }) => ({
      condition,
      rollout,
      filters: filters.map(({ filter, value }) => ({ filter, value })),
    }));
  }
  return form[field];
}

/**
 * `form` moved onto `latest` after someone else saved: each field, and each part of the filters,
 * changed from `before` stays as typed; the rest take `latest`'s values.
 */
export function rebase(form: FlagForm, before: FeatureFlag, latest: FeatureFlag): FlagForm {
  const fresh = formOf(latest);
  const old = formOf(before);
  const changed = changesOf(form, before);
  const mine = (field: string) => field in changed;
  const filters = (field: (typeof FILTER_FIELDS)[number]) =>
    same(shapeOf(form, field), shapeOf(old, field)) ? fresh[field] : form[field];
  return {
    key: mine("key") ? form.key : fresh.key,
    name: mine("name") ? form.name : fresh.name,
    active: mine("active") ? form.active : fresh.active,
    continuity: mine("ensure_experience_continuity") ? form.continuity : fresh.continuity,
    runtime: mine("evaluation_runtime") ? form.runtime : fresh.runtime,
    ...(Object.fromEntries(FILTER_FIELDS.map((field) => [field, filters(field)])) as Pick<
      FlagForm,
      (typeof FILTER_FIELDS)[number]
    >),
  };
}

/** The variants' percentages added up; `null` while one isn't a number. */
export function variantSum(variants: VariantDraft[]) {
  let sum = 0;
  for (const draft of variants) {
    const share = numberOrText(draft.rollout);
    if (typeof share !== "number") return null;
    sum += share;
  }
  return Math.round(sum * 1e6) / 1e6;
}

/** Whole percentages as even as they go, the rounding on the last, as PostHog's editor does it. */
export function distributeEqually(variants: VariantDraft[]): VariantDraft[] {
  const count = variants.length;
  if (count === 0 || count > 100) return variants;
  const share = Math.round(100 / count);
  return variants.map((draft, index) => ({
    ...draft,
    rollout: String(index === count - 1 ? 100 - share * (count - 1) : share),
  }));
}

/** `items` with the one at `from` moved to `to`. */
export function move<T>(items: T[], from: number, to: number): T[] {
  if (to < 0 || to >= items.length || from === to) return items;
  const next = [...items];
  const [moved] = next.splice(from, 1);
  next.splice(to, 0, moved);
  return next;
}

/** A condition set or variant matches: a group type's plural name, else "users". */
export function who(aggregation: number | null | undefined, types: GroupType[]) {
  if (aggregation === null || aggregation === undefined) return "users";
  const type = types.find((candidate) => candidate.group_type_index === aggregation);
  return type ? plural(type) : `groups of type ${aggregation}`;
}

function percent(rollout: number | null | undefined) {
  return rollout === null || rollout === undefined ? 100 : rollout;
}

/** Who gets the flag, in words: "Off", "Everyone", "50% of users", "2 condition sets · 3 variants". */
export function rolloutInWords(
  flag: Pick<
    FeatureFlag,
    "active" | "archived" | "deleted" | "filters" | "is_remote_configuration"
  >,
  types: GroupType[],
): string {
  if (flag.deleted) return "Deleted";
  if (flag.archived) return "Archived";
  if (!flag.active) return "Off";
  if (flag.is_remote_configuration) return "Everyone · remote config";
  const groups = flag.filters.groups ?? [];
  const variants = flag.filters.multivariate?.variants.length ?? 0;
  const aggregation = flag.filters.aggregation_group_type_index;
  const target = who(aggregation, types);
  const everyone = aggregation === null || aggregation === undefined ? "Everyone" : `All ${target}`;
  const reach = (() => {
    if (!groups.some((group) => percent(group.rollout_percentage) > 0)) return `No ${target}`;
    if (
      groups.some(
        (group) =>
          (group.properties ?? []).length === 0 && percent(group.rollout_percentage) === 100,
      )
    )
      return everyone;
    if (groups.length > 1) return `${groups.length} condition sets`;
    const [group] = groups;
    const filters = (group.properties ?? []).length;
    const share = `${percent(group.rollout_percentage)}% of ${target}`;
    return filters === 0
      ? share
      : `${share} matching ${filters} ${filters === 1 ? "filter" : "filters"}`;
  })();
  return variants > 0 ? `${reach} · ${variants} variants` : reach;
}

/** One filter in words, such as "plan equals pro"; a flag filter names the flag by `flagKey`. */
export function filterInWords(filter: FlagProperty, flagKey?: (id: string) => string | undefined) {
  const operator = OPERATOR_NAMES[filter.operator ?? ""] ?? filter.operator ?? "equals";
  if (filter.type === "flag") {
    const value =
      filter.value === true ? "on" : filter.value === false ? "off" : textOf(filter.value);
    return `flag ${flagKey?.(filter.key) ?? filter.key} is ${value}`;
  }
  if (valueShape(filter.operator) === "none") return `${filter.key} ${operator}`;
  const values = Array.isArray(filter.value) ? filter.value.map(textOf) : [textOf(filter.value)];
  return `${filter.key} ${operator} ${values.join(" or ")}`;
}

/** A refusal's place in the editor: the field its `attr`, its path or its code names. */
export type ErrorPlace =
  | {
      field:
        | "key"
        | "name"
        | "active"
        | "kind"
        | "payload"
        | "variants"
        | "aggregation"
        | "conditions"
        | "continuity"
        | "runtime"
        | "form";
    }
  | { field: "variant"; variant: number; part: "key" | "name" | "rollout" | "payload" }
  | { field: "condition"; condition: number; part?: "rollout" | "variant"; filter?: number };

const PATH = /^((?:groups|multivariate|aggregation_group_type_index)(?:\[\d+\]|\.[A-Za-z_]+)*): /;
const SIMPLE: Record<string, ErrorPlace> = {
  key: { field: "key" },
  name: { field: "name" },
  active: { field: "active" },
  is_remote_configuration: { field: "kind" },
  ensure_experience_continuity: { field: "continuity" },
  evaluation_runtime: { field: "runtime" },
};

function payloadPlace(key: string, form: FlagForm): ErrorPlace {
  if (form.kind !== "multivariate") return { field: "payload" };
  const variant = form.variants.findIndex((draft) => draft.variant.key === key);
  return variant < 0 ? { field: "variants" } : { field: "variant", variant, part: "payload" };
}

function pathPlace(path: string): ErrorPlace {
  const condition = /^groups\[(\d+)\](.*)$/.exec(path);
  if (condition) {
    const [, index, rest] = condition;
    const filter = /^\.properties\[(\d+)\]/.exec(rest);
    if (filter) return { field: "condition", condition: Number(index), filter: Number(filter[1]) };
    if (rest === ".rollout_percentage")
      return { field: "condition", condition: Number(index), part: "rollout" };
    if (rest === ".variant")
      return { field: "condition", condition: Number(index), part: "variant" };
    return { field: "condition", condition: Number(index) };
  }
  const variant = /^multivariate\.variants\[(\d+)\]\.?(\w*)/.exec(path);
  if (variant) {
    const part = { name: "name", rollout_percentage: "rollout" }[variant[2]] ?? "key";
    return { field: "variant", variant: Number(variant[1]), part } as ErrorPlace;
  }
  if (path.startsWith("multivariate")) return { field: "variants" };
  if (path.startsWith("aggregation_group_type_index")) return { field: "aggregation" };
  return { field: "conditions" };
}

/** Where a refusal shows, and its message there: a path the place says is left out. */
export function placeOf(
  error: { attr?: string; code: string; message: string },
  form: FlagForm,
): { place: ErrorPlace; message: string } {
  const { attr, code, message } = error;
  if (attr && SIMPLE[attr]) return { place: SIMPLE[attr], message };
  const cohort = attr ? /^groups\[(\d+)\]\.properties\[(\d+)\]/.exec(attr) : null;
  if (cohort) {
    return {
      place: { field: "condition", condition: Number(cohort[1]), filter: Number(cohort[2]) },
      message,
    };
  }
  if (attr !== "filters") return { place: { field: "form" }, message };
  if (message.startsWith("payloads.")) {
    const keys = [
      "true",
      ...form.variants.map((draft) => draft.variant.key).sort((a, b) => b.length - a.length),
    ];
    const key = keys.find((candidate) => message.startsWith(`payloads.${candidate}: `));
    if (key !== undefined) {
      return {
        place: payloadPlace(key, form),
        message: message.slice(`payloads.${key}: `.length),
      };
    }
  }
  if (message.startsWith("payloads: ")) {
    const key = /Payload for key '(.*)' is/.exec(message)?.[1] ?? "true";
    return { place: payloadPlace(key, form), message: message.slice("payloads: ".length) };
  }
  if (code === "reserved_variant_key") {
    const key = /^The variant key "(.*)" is reserved/.exec(message)?.[1] ?? "";
    const variant = form.variants.findIndex((draft) => draft.variant.key === key);
    return {
      place: variant < 0 ? { field: "variants" } : { field: "variant", variant, part: "key" },
      message,
    };
  }
  const path = PATH.exec(message);
  if (path) return { place: pathPlace(path[1]), message: message.slice(path[0].length) };
  if (code.startsWith("cross_field.variant")) return { place: { field: "variants" }, message };
  if (/condition set|depend/i.test(message)) return { place: { field: "conditions" }, message };
  return { place: { field: "form" }, message };
}

/** How an app reads the flag: posthog-js in the browser, posthog-node on a server. */
export function snippets(
  flag: Pick<FeatureFlag, "key" | "filters" | "is_remote_configuration" | "evaluation_runtime">,
  project: { token: string; host: string },
  types: GroupType[],
) {
  const key = JSON.stringify(flag.key);
  const variants = (flag.filters.multivariate?.variants ?? []).map((variant) =>
    JSON.stringify(variant.key),
  );
  const aggregation = flag.filters.aggregation_group_type_index;
  const type = types.find((candidate) => candidate.group_type_index === aggregation);
  const groupName = JSON.stringify(type?.group_type ?? "company");
  const grouped = aggregation !== null && aggregation !== undefined;
  const meaning = flag.is_remote_configuration
    ? "// flag?.payload is the configuration"
    : variants.length > 0
      ? `// flag?.variant is ${variants.join(" or ")}; flag?.payload is that variant's payload`
      : "// flag?.enabled is true while it's on; flag?.payload is its payload, if any";
  const js = [
    'import posthog from "posthog-js";',
    "",
    `posthog.init(${JSON.stringify(project.token)}, { api_host: ${JSON.stringify(project.host)} });`,
    ...(grouped ? [`posthog.group(${groupName}, "<group key>");`] : []),
    "posthog.onFeatureFlags(() => {",
    `  const flag = posthog.getFeatureFlagResult(${key});`,
    `  ${meaning}`,
    "});",
  ].join("\n");
  const node = [
    'import { PostHog } from "posthog-node";',
    "",
    `const posthog = new PostHog(${JSON.stringify(project.token)}, { host: ${JSON.stringify(project.host)} });`,
    `const flag = await posthog.getFeatureFlagResult(${key}, "<distinct id>"${grouped ? `, {\n  groups: { ${groupName}: "<group key>" },\n}` : ""});`,
    meaning,
    "await posthog.shutdown();",
  ].join("\n");
  return {
    js: flag.evaluation_runtime === "server" ? null : js,
    node: flag.evaluation_runtime === "client" ? null : node,
  };
}
