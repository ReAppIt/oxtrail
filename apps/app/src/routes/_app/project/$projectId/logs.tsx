import { Button } from "@oxtrail/ui/components/button";
import { Empty, EmptyDescription, EmptyHeader, EmptyTitle } from "@oxtrail/ui/components/empty";
import { Input } from "@oxtrail/ui/components/input";
import { Label } from "@oxtrail/ui/components/label";
import { NativeSelect, NativeSelectOption } from "@oxtrail/ui/components/native-select";
import { createFileRoute, useNavigate } from "@tanstack/react-router";
import { type FormEvent, useState } from "react";

import { type LogRow, api } from "@/lib/api";
import { formatTime } from "@/lib/format";
import { oneOf } from "@/lib/insights";

const RANGES = [
  ["-15m", "Last 15 minutes"],
  ["-1h", "Last hour"],
  ["-24h", "Last 24 hours"],
  ["-7d", "Last 7 days"],
] as const;

const LEVELS = [
  ["", "Any level"],
  ["error", "Errors and worse"],
  ["warn", "Warnings and worse"],
  ["info", "Info and worse"],
] as const;

/** The levels a minimum level stands for. */
const AT_LEAST: Record<string, string[]> = {
  error: ["error", "fatal"],
  warn: ["warn", "error", "fatal"],
  info: ["info", "warn", "error", "fatal"],
};

type LogsSearch = {
  range: (typeof RANGES)[number][0];
  level: (typeof LEVELS)[number][0];
  service?: string;
  q?: string;
};

export const Route = createFileRoute("/_app/project/$projectId/logs")({
  head: () => ({ meta: [{ title: "Logs · Oxtrail" }] }),
  validateSearch: (search: Record<string, unknown>): LogsSearch => ({
    range: oneOf(RANGES, search.range, "-1h"),
    level: oneOf(LEVELS, search.level, ""),
    service: typeof search.service === "string" && search.service ? search.service : undefined,
    q: typeof search.q === "string" && search.q ? search.q : undefined,
  }),
  loaderDeps: ({ search }) => search,
  loader: async ({ params, deps }) => {
    const [page, services] = await Promise.all([
      api.logs(params.projectId, logsQuery(deps)),
      api.logServices(params.projectId),
    ]);
    return { page, services: services.results.map((item) => item.name) };
  },
  component: Logs,
});

function logsQuery(search: LogsSearch, after?: string) {
  return {
    dateRange: { date_from: search.range },
    limit: 100,
    ...(search.level ? { severityLevels: AT_LEAST[search.level] } : {}),
    ...(search.service ? { serviceNames: [search.service] } : {}),
    ...(search.q ? { searchTerm: search.q } : {}),
    ...(after ? { after } : {}),
  };
}

const LEVEL_STYLES: Record<string, string> = {
  fatal: "border-destructive text-destructive",
  error: "border-destructive text-destructive",
  warn: "border-amber-600 text-amber-700 dark:border-amber-400 dark:text-amber-300",
};

function Logs() {
  const { page, services } = Route.useLoaderData();
  const search = Route.useSearch();
  const { projectId } = Route.useParams();
  const navigate = useNavigate({ from: Route.fullPath });
  const [more, setMore] = useState<{ rows: LogRow[]; cursor: string | null; key: string }>();
  const key = JSON.stringify(search);
  const extra = more?.key === key ? more : undefined;
  const rows = [...page.results, ...(extra?.rows ?? [])];
  const cursor = extra ? extra.cursor : page.hasMore ? page.nextCursor : null;

  function update(change: Partial<LogsSearch>) {
    void navigate({ search: (previous: LogsSearch) => ({ ...previous, ...change }) });
  }

  function searchFor(form: FormEvent<HTMLFormElement>) {
    form.preventDefault();
    const value = new FormData(form.currentTarget).get("q");
    update({ q: typeof value === "string" && value ? value : undefined });
  }

  async function loadMore() {
    if (!cursor) return;
    const next = await api.logs(projectId, logsQuery(search, cursor));
    setMore({
      rows: [...(extra?.rows ?? []), ...next.results],
      cursor: next.hasMore ? next.nextCursor : null,
      key,
    });
  }

  return (
    <div className="grid gap-6">
      <div className="flex flex-wrap items-end gap-3">
        <div className="grid gap-1">
          <Label htmlFor="logs-range">Time</Label>
          <NativeSelect
            id="logs-range"
            value={search.range}
            onChange={(change) => update({ range: oneOf(RANGES, change.target.value, "-1h") })}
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
          <Label htmlFor="logs-level">Level</Label>
          <NativeSelect
            id="logs-level"
            value={search.level}
            onChange={(change) => update({ level: oneOf(LEVELS, change.target.value, "") })}
            className="w-44"
          >
            {LEVELS.map(([value, label]) => (
              <NativeSelectOption key={value} value={value}>
                {label}
              </NativeSelectOption>
            ))}
          </NativeSelect>
        </div>
        <div className="grid gap-1">
          <Label htmlFor="logs-service">Service</Label>
          <NativeSelect
            id="logs-service"
            value={search.service ?? ""}
            onChange={(change) => update({ service: change.target.value || undefined })}
            className="w-44"
          >
            <NativeSelectOption value="">Any service</NativeSelectOption>
            {[...new Set([...services, search.service ?? ""].filter(Boolean))].map((name) => (
              <NativeSelectOption key={name} value={name}>
                {name}
              </NativeSelectOption>
            ))}
          </NativeSelect>
        </div>
        <form className="flex items-end gap-2" onSubmit={searchFor}>
          <div className="grid gap-1">
            <Label htmlFor="q">Text</Label>
            <Input id="q" name="q" defaultValue={search.q} className="w-56" />
          </div>
          <Button type="submit" variant="outline">
            Search
          </Button>
        </form>
      </div>

      {rows.length === 0 ? (
        <Empty className="border">
          <EmptyHeader>
            <EmptyTitle>No logs here</EmptyTitle>
            <EmptyDescription>
              Logs arrive over OpenTelemetry at /i/v1/logs with this project's token: from PostHog's
              SDKs' captureLog, Convex's PostHog log stream, or any OTLP exporter.
            </EmptyDescription>
          </EmptyHeader>
        </Empty>
      ) : (
        <ol className="grid gap-1" aria-label="Logs">
          {rows.map((row) => (
            <li key={row.uuid} className="border-b pb-1 last:border-0">
              <details>
                <summary className="flex cursor-pointer flex-wrap items-baseline gap-x-3 gap-y-1 text-sm">
                  <time
                    dateTime={row.timestamp}
                    className="whitespace-nowrap text-muted-foreground tabular-nums"
                  >
                    {formatTime(row.timestamp)}
                  </time>
                  <span
                    className={`rounded-sm border px-1 text-xs uppercase ${LEVEL_STYLES[row.severity_text] ?? "text-muted-foreground"}`}
                  >
                    {row.severity_text}
                  </span>
                  <span className="text-muted-foreground">
                    {row.resource_attributes["service.name"] || "—"}
                  </span>
                  <span className="min-w-0 flex-1 font-mono break-words">{row.body}</span>
                </summary>
                <dl className="mt-2 grid gap-x-4 gap-y-1 text-xs sm:grid-cols-[max-content_1fr]">
                  {Object.entries({ ...row.resource_attributes, ...row.attributes }).map(
                    ([name, value]) => (
                      <div key={name} className="contents">
                        <dt className="font-mono text-muted-foreground">{name}</dt>
                        <dd className="font-mono break-all">{value}</dd>
                      </div>
                    ),
                  )}
                </dl>
              </details>
            </li>
          ))}
        </ol>
      )}
      {cursor ? (
        <div>
          <Button variant="outline" onClick={() => void loadMore()}>
            Load more
          </Button>
        </div>
      ) : null}
    </div>
  );
}
