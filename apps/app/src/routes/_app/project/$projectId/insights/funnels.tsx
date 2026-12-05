import { Button } from "@oxtrail/ui/components/button";
import { Label } from "@oxtrail/ui/components/label";
import { NativeSelect, NativeSelectOption } from "@oxtrail/ui/components/native-select";
import { createFileRoute, useNavigate } from "@tanstack/react-router";

import { FunnelResult } from "@/components/insight-result";
import { SaveInsight } from "@/components/save-insight";
import { ApiError, type FunnelStep, api } from "@/lib/api";
import { type DateRange, RANGES, oneOf, rangeLabel } from "@/lib/insights";
import { propertyName } from "@/lib/property-names";

const ORDERS = [
  ["ordered", "In order"],
  ["strict", "In order, nothing between"],
  ["unordered", "Any order"],
] as const;

const WINDOWS = [
  ["1 hour", "1 hour"],
  ["1 day", "1 day"],
  ["7 day", "7 days"],
  ["14 day", "14 days"],
  ["30 day", "30 days"],
] as const;

const MAX_STEPS = 10;

type Order = (typeof ORDERS)[number][0];
type Window = (typeof WINDOWS)[number][0];
type FunnelSearch = {
  steps: string[];
  range: DateRange;
  window: Window;
  order: Order;
  breakdown?: string;
};

function parseSteps(value: unknown) {
  const steps = Array.isArray(value)
    ? value.filter((step): step is string => typeof step === "string").slice(0, MAX_STEPS)
    : [];
  return steps.length > 0 ? steps : ["$pageview"];
}

export const Route = createFileRoute("/_app/project/$projectId/insights/funnels")({
  head: () => ({ meta: [{ title: "Funnels · Oxtrail" }] }),
  validateSearch: (search: Record<string, unknown>): FunnelSearch => ({
    steps: parseSteps(search.steps),
    range: oneOf(RANGES, search.range, "-7d"),
    window: oneOf(WINDOWS, search.window, "14 day"),
    order: oneOf(ORDERS, search.order, "ordered"),
    breakdown:
      typeof search.breakdown === "string" && search.breakdown ? search.breakdown : undefined,
  }),
  loaderDeps: ({ search }) => search,
  loader: async ({ params, deps }) => {
    const [events, properties, dashboards] = await Promise.all([
      api.eventDefinitions(params.projectId),
      api.propertyDefinitions(params.projectId, "event"),
      api.dashboards(params.projectId),
    ]);
    let steps: FunnelStep[] | FunnelStep[][] | null = null;
    let error: string | null = null;
    try {
      const answer = await api.query<{ results: FunnelStep[] | FunnelStep[][] }>(
        params.projectId,
        funnelQuery(deps),
      );
      steps = answer.results;
    } catch (failure) {
      if (!(failure instanceof ApiError) || failure.status !== 400) throw failure;
      error = failure.message;
    }
    return {
      events: events.results.map((item) => item.name),
      properties: properties.results.map((item) => item.name),
      dashboards: dashboards.results,
      steps,
      error,
    };
  },
  component: Funnels,
});

function funnelQuery(search: FunnelSearch) {
  const [count, unit] = search.window.split(" ");
  return {
    kind: "FunnelsQuery",
    series: search.steps.map((event) => ({ kind: "EventsNode", event: event || null })),
    dateRange: { date_from: search.range },
    funnelsFilter: {
      funnelOrderType: search.order,
      funnelWindowInterval: Number(count),
      funnelWindowIntervalUnit: unit,
    },
    ...(search.breakdown
      ? {
          breakdownFilter: {
            breakdown: search.breakdown,
            breakdown_type: "event",
            breakdown_limit: 5,
          },
        }
      : {}),
  };
}

function Funnels() {
  const { events, properties, dashboards, steps, error } = Route.useLoaderData();
  const search = Route.useSearch();
  const { projectId } = Route.useParams();
  const navigate = useNavigate({ from: Route.fullPath });

  /** Applies `change` to the latest search, so quick successive changes all count. */
  function update(
    change: Partial<FunnelSearch> | ((previous: FunnelSearch) => Partial<FunnelSearch>),
  ) {
    void navigate({
      search: (previous: FunnelSearch) => ({
        ...previous,
        ...(typeof change === "function" ? change(previous) : change),
      }),
    });
  }

  function setStep(index: number, event: string) {
    update((previous) => ({
      steps: previous.steps.map((step, at) => (at === index ? event : step)),
    }));
  }

  const label = search.steps.map((step) => step || "Any event").join(" → ");

  return (
    <div className="grid gap-6">
      <section aria-labelledby="steps-heading" className="grid gap-3">
        <h2 id="steps-heading" className="text-sm font-medium">
          Steps
        </h2>
        {search.steps.map((step, index) => (
          <div key={index} className="flex flex-wrap items-end gap-3">
            <div className="grid gap-1">
              <Label htmlFor={`step-${index}`}>Step {index + 1}</Label>
              <NativeSelect
                id={`step-${index}`}
                value={step}
                onChange={(change) => setStep(index, change.target.value)}
                className="w-56"
              >
                <NativeSelectOption value="">Any event</NativeSelectOption>
                {[...new Set([...events, step].filter(Boolean))].map((name) => (
                  <NativeSelectOption key={name} value={name}>
                    {name}
                  </NativeSelectOption>
                ))}
              </NativeSelect>
            </div>
            {search.steps.length > 1 ? (
              <Button
                variant="outline"
                onClick={() =>
                  update((previous) => ({ steps: previous.steps.filter((_, at) => at !== index) }))
                }
              >
                Remove step {index + 1}
              </Button>
            ) : null}
          </div>
        ))}
        {search.steps.length < MAX_STEPS ? (
          <div>
            <Button
              variant="outline"
              onClick={() => update((previous) => ({ steps: [...previous.steps, "$pageview"] }))}
            >
              Add step
            </Button>
          </div>
        ) : null}
      </section>

      <div className="flex flex-wrap items-end gap-3">
        <div className="grid gap-1">
          <Label htmlFor="range">Date range</Label>
          <NativeSelect
            id="range"
            value={search.range}
            onChange={(change) => update({ range: oneOf(RANGES, change.target.value, "-7d") })}
            className="w-40"
          >
            {RANGES.map(([value, name]) => (
              <NativeSelectOption key={value} value={value}>
                {name}
              </NativeSelectOption>
            ))}
          </NativeSelect>
        </div>
        <div className="grid gap-1">
          <Label htmlFor="window">Conversion window</Label>
          <NativeSelect
            id="window"
            value={search.window}
            onChange={(change) => update({ window: oneOf(WINDOWS, change.target.value, "14 day") })}
            className="w-32"
          >
            {WINDOWS.map(([value, name]) => (
              <NativeSelectOption key={value} value={value}>
                {name}
              </NativeSelectOption>
            ))}
          </NativeSelect>
        </div>
        <div className="grid gap-1">
          <Label htmlFor="order">Step order</Label>
          <NativeSelect
            id="order"
            value={search.order}
            onChange={(change) => update({ order: oneOf(ORDERS, change.target.value, "ordered") })}
            className="w-56"
          >
            {ORDERS.map(([value, name]) => (
              <NativeSelectOption key={value} value={value}>
                {name}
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
      </div>

      {error ? (
        <p
          role="alert"
          className="rounded-lg border border-destructive p-3 text-sm text-destructive"
        >
          {error}
        </p>
      ) : null}

      {steps ? (
        <section aria-labelledby="funnel-heading" className="grid gap-3 rounded-lg border p-4">
          <div>
            <h2 id="funnel-heading" className="font-medium">
              {label}
            </h2>
            <p className="text-sm text-muted-foreground">
              {rangeLabel(search.range)}, within{" "}
              {WINDOWS.find(([value]) => value === search.window)?.[1]}
              {search.breakdown ? `, by ${propertyName(search.breakdown)}` : ""}
            </p>
          </div>
          <FunnelResult steps={steps} label="Funnel" />
        </section>
      ) : null}

      {steps ? (
        <SaveInsight projectId={projectId} query={funnelQuery(search)} dashboards={dashboards} />
      ) : null}
    </div>
  );
}
