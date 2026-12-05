import { Checkbox } from "@oxtrail/ui/components/checkbox";
import { Empty, EmptyDescription, EmptyHeader, EmptyTitle } from "@oxtrail/ui/components/empty";
import { Input } from "@oxtrail/ui/components/input";
import { Label } from "@oxtrail/ui/components/label";
import { NativeSelect, NativeSelectOption } from "@oxtrail/ui/components/native-select";
import { Link, createFileRoute, useNavigate } from "@tanstack/react-router";
import { type KeyboardEvent, useState } from "react";

import { StickinessResult } from "@/components/insight-result";
import { Refusal } from "@/components/refusal";
import { SaveInsight } from "@/components/save-insight";
import { ApiError, type StickinessRow, api } from "@/lib/api";
import { RANGES, describeQuery, oneOf, rangeLabel } from "@/lib/insights";
import { refusedField } from "@/lib/lifecycle";
import {
  OPERATORS,
  type StickinessSearch,
  buildStickinessQuery,
  parseStickinessSearch,
} from "@/lib/stickiness";
import { INTERVALS } from "@/lib/trends";

export const Route = createFileRoute("/_app/project/$projectId/insights/stickiness")({
  head: () => ({ meta: [{ title: "Stickiness · Oxtrail" }] }),
  validateSearch: parseStickinessSearch,
  loaderDeps: ({ search }) => search,
  loader: async ({ params, deps }) => {
    const [events, dashboards] = await Promise.all([
      api.eventDefinitions(params.projectId),
      api.dashboards(params.projectId),
    ]);
    let rows: StickinessRow[] | null = null;
    let error: string | null = null;
    try {
      rows = (
        await api.query<{ results: StickinessRow[] }>(params.projectId, buildStickinessQuery(deps))
      ).results;
    } catch (failure) {
      if (!(failure instanceof ApiError) || failure.status !== 400) throw failure;
      error = failure.message;
    }
    return {
      events: events.results.map((item) => item.name),
      dashboards: dashboards.results,
      rows,
      error,
    };
  },
  component: Stickiness,
});

type Field = "event" | "range" | "interval" | "count" | "criteria";

/** A number typed as text, applied to the address on Enter or when the field is left. */
function NumberField({
  id,
  label,
  value,
  placeholder,
  refused,
  onApply,
}: {
  id: string;
  label: string;
  value: string | undefined;
  placeholder?: string;
  refused: boolean;
  onApply: (typed: string | undefined) => void;
}) {
  const [draft, setDraft] = useState(value ?? "");
  const [synced, setSynced] = useState(value);
  if (synced !== value) {
    setSynced(value);
    setDraft(value ?? "");
  }
  const apply = () => {
    const typed = draft.trim() || undefined;
    if (typed !== value) onApply(typed);
  };
  return (
    <div className="grid gap-1">
      <Label htmlFor={id}>{label}</Label>
      <Input
        id={id}
        type="number"
        inputMode="numeric"
        value={draft}
        placeholder={placeholder}
        autoComplete="off"
        aria-invalid={refused ? true : undefined}
        aria-describedby={refused ? `${id}-error` : undefined}
        onChange={(change) => setDraft(change.target.value)}
        onBlur={apply}
        onKeyDown={(event: KeyboardEvent<HTMLInputElement>) => {
          if (event.key !== "Enter" || event.nativeEvent.isComposing) return;
          event.preventDefault();
          apply();
        }}
        className="w-28"
      />
    </div>
  );
}

function Stickiness() {
  const { events, dashboards, rows, error } = Route.useLoaderData();
  const search = Route.useSearch();
  const answeredSearch = Route.useLoaderDeps();
  const { projectId } = Route.useParams();
  const navigate = useNavigate({ from: Route.fullPath });

  // The last answer and what it answered, kept on screen while a later query is refused.
  const [shown, setShown] = useState(rows ? { rows, search: answeredSearch } : null);
  if (rows && rows !== shown?.rows) setShown({ rows, search: answeredSearch });
  // The control last changed: a refusal that names none is shown beside it.
  const [changed, setChanged] = useState<Field>();

  /** Applies `change` to the latest search, so quick successive changes all count. */
  function update(field: Field | undefined, change: Partial<StickinessSearch>) {
    if (field) setChanged(field);
    void navigate({ search: (previous: StickinessSearch) => ({ ...previous, ...change }) });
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

  const refused: Field | undefined = error
    ? ((refusedField(error) as Field | undefined) ?? changed ?? "event")
    : undefined;
  const invalid = (field: Field) =>
    refused === field ? { "aria-invalid": true, "aria-describedby": `${field}-error` } : {};
  const refusal = (field: Field, id: string = field) =>
    refused === field && error ? <Refusal id={`${id}-error`} message={error} /> : null;
  const shownQuery = shown ? buildStickinessQuery(shown.search) : null;
  const unit = search.interval;

  return (
    <div className="grid gap-6">
      <div className="flex flex-wrap items-start gap-3">
        <div className="grid gap-1">
          <Label htmlFor="event">Event</Label>
          <NativeSelect
            id="event"
            value={search.event}
            onChange={(change) => update("event", { event: change.target.value })}
            className="w-56"
            {...invalid("event")}
          >
            <NativeSelectOption value="">All events</NativeSelectOption>
            {[...new Set([...events, search.event].filter(Boolean))].map((name) => (
              <NativeSelectOption key={name} value={name}>
                {name}
              </NativeSelectOption>
            ))}
          </NativeSelect>
          {refusal("event")}
        </div>
        <div className="grid gap-1">
          <Label htmlFor="range">Date range</Label>
          <NativeSelect
            id="range"
            value={search.range}
            onChange={(change) =>
              update("range", { range: oneOf(RANGES, change.target.value, "-30d") })
            }
            className="w-40"
            {...invalid("range")}
          >
            {RANGES.map(([value, label]) => (
              <NativeSelectOption key={value} value={value}>
                {label}
              </NativeSelectOption>
            ))}
          </NativeSelect>
          {refusal("range")}
        </div>
        <div className="grid gap-1">
          <Label htmlFor="interval">Interval</Label>
          <NativeSelect
            id="interval"
            value={search.interval}
            onChange={(change) =>
              update("interval", { interval: oneOf(INTERVALS, change.target.value, "day") })
            }
            className="w-32"
            {...invalid("interval")}
          >
            {INTERVALS.map(([value, label]) => (
              <NativeSelectOption key={value} value={value}>
                {label}
              </NativeSelectOption>
            ))}
          </NativeSelect>
          {refusal("interval")}
        </div>
        <div className="grid gap-1">
          <NumberField
            id="count"
            label={`${INTERVALS.find(([value]) => value === unit)?.[1] ?? unit}s per interval`}
            value={search.count}
            placeholder="1"
            refused={refused === "count"}
            onApply={(count) => update("count", { count })}
          />
          {refusal("count")}
        </div>
      </div>

      <fieldset className="grid gap-1">
        <legend className="mb-1 text-sm font-medium">An interval counts when it has</legend>
        <div className="flex flex-wrap items-start gap-3">
          <div className="grid gap-1">
            <Label htmlFor="operator">Events in it</Label>
            <NativeSelect
              id="operator"
              value={search.operator ?? ""}
              onChange={(change) => {
                const operator = oneOf(OPERATORS, change.target.value, "");
                update("criteria", {
                  operator: operator || undefined,
                  value: operator ? (search.value ?? "1") : undefined,
                });
              }}
              className="w-48"
              {...(refused === "criteria" && !search.operator ? invalid("criteria") : {})}
            >
              {OPERATORS.map(([value, label]) => (
                <NativeSelectOption key={value} value={value}>
                  {label}
                </NativeSelectOption>
              ))}
            </NativeSelect>
          </div>
          {search.operator ? (
            <NumberField
              id="criteria"
              label="Number of events"
              value={search.value}
              refused={refused === "criteria"}
              onApply={(value) => update("criteria", { value: value ?? "1" })}
            />
          ) : null}
        </div>
        {refusal("criteria")}
      </fieldset>

      <div className="flex flex-wrap items-center gap-6">
        <div className="flex h-8 items-center gap-2">
          <Checkbox
            id="cumulative"
            checked={search.cumulative ?? false}
            onCheckedChange={(checked) => update(undefined, { cumulative: checked || undefined })}
          />
          <Label htmlFor="cumulative">Count each number of {unit}s or more</Label>
        </div>
        <div className="flex h-8 items-center gap-2">
          <Checkbox
            id="compare"
            checked={search.compare ?? false}
            onCheckedChange={(checked) => update(undefined, { compare: checked || undefined })}
          />
          <Label htmlFor="compare">Compare to the previous period</Label>
        </div>
      </div>

      {shown && shownQuery ? (
        <section aria-labelledby="chart-heading" className="grid gap-3 rounded-lg border p-4">
          <div>
            <h2 id="chart-heading" className="font-medium">
              {describeQuery(shownQuery)}
            </h2>
            <p className="text-sm text-muted-foreground">
              {rangeLabel(shown.search.range)}: how many users did it in exactly
              {shown.search.cumulative ? " (or at least)" : ""} 1, 2, 3, … {shown.search.interval}s
              {shown.search.compare ? ", against the previous period" : ""}.
            </p>
            {rows ? null : (
              <p className="text-sm text-muted-foreground">
                The last answer, until the query above is fixed.
              </p>
            )}
          </div>
          <StickinessResult rows={shown.rows} label="Stickiness" />
        </section>
      ) : null}

      {rows ? (
        <SaveInsight
          projectId={projectId}
          query={buildStickinessQuery(search)}
          dashboards={dashboards}
        />
      ) : null}
    </div>
  );
}
