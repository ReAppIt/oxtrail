import { Button } from "@oxtrail/ui/components/button";
import { Checkbox } from "@oxtrail/ui/components/checkbox";
import { Empty, EmptyDescription, EmptyHeader, EmptyTitle } from "@oxtrail/ui/components/empty";
import { Input } from "@oxtrail/ui/components/input";
import { Label } from "@oxtrail/ui/components/label";
import { NativeSelect, NativeSelectOption } from "@oxtrail/ui/components/native-select";
import { Link, createFileRoute, useNavigate } from "@tanstack/react-router";
import { CircleAlert } from "lucide-react";
import { type KeyboardEvent, useState } from "react";
import { flushSync } from "react-dom";

import { TrendsResult } from "@/components/insight-result";
import { SaveInsight } from "@/components/save-insight";
import { MAX_LINES } from "@/components/trends-chart";
import { ApiError, type TrendsResponse, api } from "@/lib/api";
import { plural } from "@/lib/groups";
import { propertyName } from "@/lib/property-names";
import {
  type DateRange,
  RANGES,
  describeQuery,
  oneOf,
  rangeLabel,
  trendsNames,
} from "@/lib/insights";
import {
  type Formula,
  INTERVALS,
  MATHS,
  MAX_SERIES,
  type Series,
  type TrendsSearch,
  buildTrendsQuery,
  changedFormula,
  filledFormulas,
  parseTrendsSearch,
  sameFormulas,
  seriesLetter,
} from "@/lib/trends";

const GROUP_MATH = "unique_group:";

export const Route = createFileRoute("/_app/project/$projectId/insights/trends")({
  head: () => ({ meta: [{ title: "Trends · Oxtrail" }] }),
  validateSearch: parseTrendsSearch,
  loaderDeps: ({ search }) => search,
  loader: async ({ params, deps }) => {
    const [events, properties, dashboards, groupTypes] = await Promise.all([
      api.eventDefinitions(params.projectId),
      api.propertyDefinitions(params.projectId, "event"),
      api.dashboards(params.projectId),
      api.groupTypes(params.projectId),
    ]);
    let result: TrendsResponse | null = null;
    let error: string | null = null;
    try {
      result = await api.query<TrendsResponse>(params.projectId, trendsQuery(deps));
    } catch (failure) {
      if (!(failure instanceof ApiError) || failure.status !== 400) throw failure;
      error = failure.message;
    }
    return {
      events: events.results.map((item) => item.name),
      properties: properties.results.map((item) => item.name),
      dashboards: dashboards.results,
      groupTypes,
      result,
      error,
    };
  },
  component: Trends,
});

function trendsQuery(search: TrendsSearch) {
  return buildTrendsQuery(search, MAX_LINES - 1);
}

function Trends() {
  const { events, properties, dashboards, groupTypes, result, error } = Route.useLoaderData();
  const search = Route.useSearch();
  const answeredSearch = Route.useLoaderDeps();
  const { projectId } = Route.useParams();
  const navigate = useNavigate({ from: Route.fullPath });

  // The last answer and what it answered, kept on screen while a later query is refused.
  const [shown, setShown] = useState(result ? { result, search: answeredSearch } : null);
  // The formula row a refusal belongs beside: the formula last changed, until an answer comes.
  const [blamed, setBlamed] = useState<{ index: number; formula: string }>();
  if (result && result !== shown?.result) {
    setShown({ result, search: answeredSearch });
    setBlamed(undefined);
  }

  // Formulas as typed, blank rows included; the address holds the applied ones.
  const applied = search.formulas ?? [];
  const [drafts, setDrafts] = useState<Formula[]>(applied);
  const [synced, setSynced] = useState(applied);
  // What this page put in the address and the address doesn't show yet; anything else came from outside.
  const [sent, setSent] = useState<Formula[][]>([]);
  if (!sameFormulas(synced, applied)) {
    setSynced(applied);
    const reached = sent.findLastIndex((formulas) => sameFormulas(formulas, applied));
    if (reached >= 0) {
      setSent(sent.slice(reached + 1));
    } else {
      setSent([]);
      if (!sameFormulas(drafts, applied)) {
        setDrafts(applied);
        setBlamed(undefined);
      }
    }
  }

  /** Applies `change` to the latest search, so quick successive changes all count. */
  function update(
    change: Partial<TrendsSearch> | ((previous: TrendsSearch) => Partial<TrendsSearch>),
  ) {
    void navigate({
      search: (previous: TrendsSearch) => ({
        ...previous,
        ...(typeof change === "function" ? change(previous) : change),
      }),
    });
  }

  function updateSeries(index: number, change: Partial<Series>) {
    update((previous) => ({
      series: previous.series.map((series, at) =>
        at === index ? { ...series, ...change } : series,
      ),
    }));
  }

  function changeRange(range: DateRange) {
    update((previous) => ({
      range,
      interval:
        range === "-24h" ? "hour" : previous.interval === "hour" ? "day" : previous.interval,
    }));
  }

  /** Puts the filled formulas of `next` in the address, which runs the query, if they changed. */
  function applyFormulas(next: readonly Formula[]) {
    if (sameFormulas(next, applied)) return;
    const changed = changedFormula(next, applied);
    if (changed !== undefined) {
      setBlamed({ index: next.findIndex((draft) => draft.formula === changed), formula: changed });
    }
    const formulas = filledFormulas(next);
    setSent([...sent, formulas]);
    update({ formulas: formulas.length > 0 ? formulas : undefined });
  }

  function editFormula(index: number, change: Partial<Formula>) {
    setDrafts(drafts.map((draft, at) => (at === index ? { ...draft, ...change } : draft)));
  }

  function applyOnEnter(event: KeyboardEvent<HTMLInputElement>) {
    if (event.key !== "Enter" || event.nativeEvent.isComposing) return;
    event.preventDefault();
    applyFormulas(drafts);
  }

  function addFormula() {
    flushSync(() => setDrafts([...drafts, { formula: "" }]));
    document.getElementById(`formula-${drafts.length}`)?.focus();
  }

  function removeFormula(index: number) {
    const next = drafts.filter((_, at) => at !== index);
    flushSync(() => {
      setDrafts(next);
      if (blamed && blamed.index >= index) {
        setBlamed(blamed.index === index ? undefined : { ...blamed, index: blamed.index - 1 });
      }
    });
    applyFormulas(next);
    document.getElementById("add-formula")?.focus();
  }

  if (events.length === 0) {
    return (
      <Empty className="border">
        <EmptyHeader>
          <EmptyTitle>No events yet</EmptyTitle>
          <EmptyDescription>
            Point any PostHog SDK at this server with the project's token, from{" "}
            <Link to="/project/$projectId/settings" params={{ projectId }}>
              Settings
            </Link>
            , and its events show here.
          </EmptyDescription>
        </EmptyHeader>
      </Empty>
    );
  }

  const refused =
    error &&
    blamed &&
    drafts[blamed.index] !== undefined &&
    applied.some((formula) => formula.formula === blamed.formula)
      ? blamed.index
      : -1;
  const addFormulaButton = (
    <Button id="add-formula" variant="outline" onClick={addFormula}>
      Add formula
    </Button>
  );
  const shownQuery = shown ? trendsQuery(shown.search) : null;

  return (
    <div className="grid gap-6">
      <section aria-labelledby="series-heading" className="grid gap-3">
        <h2 id="series-heading" className="text-sm font-medium">
          Series
        </h2>
        {search.series.map((series, index) => (
          <div
            key={index}
            role="group"
            aria-labelledby={`series-${index}`}
            className="flex flex-wrap items-end gap-3"
          >
            <span
              id={`series-${index}`}
              className="grid size-8 place-items-center rounded-lg bg-muted text-sm font-medium"
            >
              <span className="sr-only">Series </span>
              {seriesLetter(index)}
            </span>
            <div className="grid gap-1">
              <Label htmlFor={`event-${index}`}>Event {index + 1}</Label>
              <NativeSelect
                id={`event-${index}`}
                value={series.event}
                onChange={(change) => updateSeries(index, { event: change.target.value })}
                className="w-56"
              >
                <NativeSelectOption value="">All events</NativeSelectOption>
                {[...new Set([...events, series.event].filter(Boolean))].map((name) => (
                  <NativeSelectOption key={name} value={name}>
                    {name}
                  </NativeSelectOption>
                ))}
              </NativeSelect>
            </div>
            <div className="grid gap-1">
              <Label htmlFor={`math-${index}`}>Measure {index + 1}</Label>
              <NativeSelect
                id={`math-${index}`}
                value={
                  series.math === "unique_group" ? `${GROUP_MATH}${series.group}` : series.math
                }
                onChange={(change) => {
                  const value = change.target.value;
                  updateSeries(
                    index,
                    value.startsWith(GROUP_MATH)
                      ? { math: "unique_group", group: Number(value.slice(GROUP_MATH.length)) }
                      : { math: oneOf(MATHS, value, "total"), group: undefined },
                  );
                }}
                className="w-48"
              >
                {MATHS.filter(([value]) => value !== "unique_group").map(([value, label]) => (
                  <NativeSelectOption key={value} value={value}>
                    {label}
                  </NativeSelectOption>
                ))}
                {groupTypes.map((type) => (
                  <NativeSelectOption
                    key={type.group_type_index}
                    value={`${GROUP_MATH}${type.group_type_index}`}
                  >
                    Unique {plural(type)}
                  </NativeSelectOption>
                ))}
                {series.math === "unique_group" &&
                !groupTypes.some((type) => type.group_type_index === series.group) ? (
                  <NativeSelectOption value={`${GROUP_MATH}${series.group}`}>
                    Unique groups
                  </NativeSelectOption>
                ) : null}
              </NativeSelect>
            </div>
            {search.series.length > 1 ? (
              <Button
                variant="outline"
                onClick={() =>
                  update((previous) => ({
                    series: previous.series.filter((_, at) => at !== index),
                  }))
                }
              >
                Remove series {index + 1}
              </Button>
            ) : null}
          </div>
        ))}
        <div className="flex flex-wrap gap-3">
          {search.series.length < MAX_SERIES ? (
            <Button
              variant="outline"
              onClick={() =>
                update((previous) => ({
                  series: [...previous.series, { event: "", math: "total" }],
                }))
              }
            >
              Add series
            </Button>
          ) : null}
          {drafts.length === 0 ? addFormulaButton : null}
        </div>
      </section>

      {drafts.length > 0 ? (
        <section aria-labelledby="formulas-heading" className="grid gap-3">
          <div className="grid gap-1">
            <h2 id="formulas-heading" className="text-sm font-medium">
              Formulas
            </h2>
            <p id="formulas-hint" className="text-sm text-muted-foreground">
              Arithmetic on the series' letters, such as (A + B) / 2. Each formula's rows replace
              the series' rows. Press Enter or leave the field to apply.
            </p>
          </div>
          {drafts.map((draft, index) => (
            <div key={index} className="grid gap-1">
              <div className="flex flex-wrap items-end gap-3">
                <div className="grid gap-1">
                  <Label htmlFor={`formula-${index}`}>Formula {index + 1}</Label>
                  <Input
                    id={`formula-${index}`}
                    value={draft.formula}
                    placeholder="A / B * 100"
                    autoComplete="off"
                    spellCheck={false}
                    aria-invalid={index === refused ? true : undefined}
                    aria-describedby={
                      index === refused ? `formula-${index}-error formulas-hint` : "formulas-hint"
                    }
                    onChange={(change) => editFormula(index, { formula: change.target.value })}
                    onBlur={() => applyFormulas(drafts)}
                    onKeyDown={applyOnEnter}
                    className="w-72"
                  />
                </div>
                <div className="grid gap-1">
                  <Label htmlFor={`formula-name-${index}`}>Name of formula {index + 1}</Label>
                  <Input
                    id={`formula-name-${index}`}
                    value={draft.name ?? ""}
                    placeholder="Optional"
                    autoComplete="off"
                    onChange={(change) => editFormula(index, { name: change.target.value })}
                    onBlur={() => applyFormulas(drafts)}
                    onKeyDown={applyOnEnter}
                    className="w-56"
                  />
                </div>
                <Button variant="outline" onClick={() => removeFormula(index)}>
                  Remove formula {index + 1}
                </Button>
              </div>
              {index === refused ? (
                <p
                  id={`formula-${index}-error`}
                  role="alert"
                  className="flex items-center gap-1 text-sm text-destructive"
                >
                  <CircleAlert aria-hidden className="size-4 shrink-0" />
                  {error}
                </p>
              ) : null}
            </div>
          ))}
          <div>{addFormulaButton}</div>
        </section>
      ) : null}

      <div className="flex flex-wrap items-end gap-3">
        <div className="grid gap-1">
          <Label htmlFor="range">Date range</Label>
          <NativeSelect
            id="range"
            value={search.range}
            onChange={(change) => changeRange(oneOf(RANGES, change.target.value, "-7d"))}
            className="w-40"
          >
            {RANGES.map(([value, label]) => (
              <NativeSelectOption key={value} value={value}>
                {label}
              </NativeSelectOption>
            ))}
          </NativeSelect>
        </div>
        <div className="grid gap-1">
          <Label htmlFor="interval">Interval</Label>
          <NativeSelect
            id="interval"
            value={search.interval}
            onChange={(change) =>
              update({ interval: oneOf(INTERVALS, change.target.value, "day") })
            }
            className="w-32"
          >
            {INTERVALS.map(([value, label]) => (
              <NativeSelectOption key={value} value={value}>
                {label}
              </NativeSelectOption>
            ))}
          </NativeSelect>
        </div>
        <div className="grid gap-1">
          <Label htmlFor="breakdown">Break down by</Label>
          <NativeSelect
            id="breakdown"
            value={search.breakdown ?? ""}
            onChange={(change) => update({ breakdown: change.target.value || undefined })}
            className="w-48"
          >
            <NativeSelectOption value="">Nothing</NativeSelectOption>
            {[...new Set([...properties, search.breakdown ?? ""].filter(Boolean))].map((name) => (
              <NativeSelectOption key={name} value={name}>
                {propertyName(name)}
              </NativeSelectOption>
            ))}
          </NativeSelect>
        </div>
        <div className="flex h-8 items-center gap-2">
          <Checkbox
            id="compare"
            checked={search.compare ?? false}
            onCheckedChange={(checked) => update({ compare: checked || undefined })}
          />
          <Label htmlFor="compare">Compare to the previous period</Label>
        </div>
      </div>

      {error && refused < 0 ? (
        <p
          role="alert"
          className="rounded-lg border border-destructive p-3 text-sm text-destructive"
        >
          {error}
        </p>
      ) : null}

      {shown && shownQuery ? (
        <section aria-labelledby="chart-heading" className="grid gap-3 rounded-lg border p-4">
          <div>
            <h2 id="chart-heading" className="font-medium">
              {describeQuery(shownQuery)}
            </h2>
            <p className="text-sm text-muted-foreground">
              {rangeLabel(shown.search.range)}, by {shown.search.interval}
              {shown.search.breakdown ? `, by ${propertyName(shown.search.breakdown)}` : ""}
              {shown.search.compare ? ", against the previous period" : ""}
            </p>
            {result ? null : (
              <p className="text-sm text-muted-foreground">
                The last answer, until the query above is fixed.
              </p>
            )}
          </div>
          <TrendsResult
            rows={shown.result.results}
            names={trendsNames(shownQuery)}
            label="Trends"
            interval={shown.search.interval}
          />
        </section>
      ) : null}

      {result ? (
        <SaveInsight projectId={projectId} query={trendsQuery(search)} dashboards={dashboards} />
      ) : null}
    </div>
  );
}
