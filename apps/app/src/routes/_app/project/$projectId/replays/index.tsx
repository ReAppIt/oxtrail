import { Button } from "@oxtrail/ui/components/button";
import { Empty, EmptyDescription, EmptyHeader, EmptyTitle } from "@oxtrail/ui/components/empty";
import { Input } from "@oxtrail/ui/components/input";
import { Label } from "@oxtrail/ui/components/label";
import { NativeSelect, NativeSelectOption } from "@oxtrail/ui/components/native-select";
import { Link, createFileRoute, useNavigate, useRouterState } from "@tanstack/react-router";
import { useState } from "react";

import { clock } from "@/components/replay-player";
import { type Recording, api } from "@/lib/api";
import { formatTime } from "@/lib/format";
import { oneOf } from "@/lib/insights";

const RANGES = [
  ["-24h", "Last 24 hours"],
  ["-3d", "Last 3 days"],
  ["-7d", "Last 7 days"],
  ["-30d", "Last 30 days"],
] as const;

const LEVELS = [
  ["", "Any level"],
  ["info", "Info"],
  ["warn", "Warning"],
  ["error", "Error"],
] as const;

const MATCHES = [
  ["all", "All filters"],
  ["any", "Any filter"],
] as const;

type ReplaysSearch = {
  range: (typeof RANGES)[number][0];
  /** A recording's session had this event. */
  event?: string;
  /** Its console logged a line of this level… */
  level?: (typeof LEVELS)[number][0];
  /** …and containing this text. */
  text?: string;
  match?: (typeof MATCHES)[number][0];
};

const PAGE = "50";

function text(value: unknown) {
  return typeof value === "string" && value.trim() ? value.trim() : undefined;
}

/** The list's filters as PostHog's recordings API takes them. */
function filters(search: ReplaysSearch) {
  const console = [
    search.level
      ? { type: "log_entry", key: "level", operator: "exact", value: [search.level] }
      : null,
    search.text
      ? { type: "log_entry", key: "message", operator: "icontains", value: search.text }
      : null,
  ].filter(Boolean);
  return {
    date_from: search.range,
    limit: PAGE,
    events: search.event
      ? JSON.stringify([{ id: search.event, name: search.event, type: "events" }])
      : undefined,
    console_log_filters: console.length > 0 ? JSON.stringify(console) : undefined,
    operand: search.match === "any" ? ("OR" as const) : undefined,
  };
}

export const Route = createFileRoute("/_app/project/$projectId/replays/")({
  head: () => ({ meta: [{ title: "Replays · Oxtrail" }] }),
  validateSearch: (search: Record<string, unknown>): ReplaysSearch => ({
    range: oneOf(RANGES, search.range, "-3d"),
    event: text(search.event),
    level: oneOf(LEVELS, search.level, "") || undefined,
    text: text(search.text),
    match: oneOf(MATCHES, search.match, "all") === "any" ? "any" : undefined,
  }),
  loaderDeps: ({ search }) => search,
  loader: ({ params, deps }) => api.recordings(params.projectId, filters(deps)),
  component: Replays,
});

const numberFormat = new Intl.NumberFormat();

function Replays() {
  const page = Route.useLoaderData();
  const search = Route.useSearch();
  const { projectId } = Route.useParams();
  const navigate = useNavigate({ from: Route.fullPath });
  // The form is rebuilt from the address once the list loads: no typing into it until then.
  const loading = useRouterState({ select: (state) => state.isLoading });
  const [more, setMore] = useState<{ rows: Recording[]; cursor?: string; key: string }>();
  const key = JSON.stringify(search);
  const extra = more?.key === key ? more : undefined;
  const rows = [...page.results, ...(extra?.rows ?? [])];
  const cursor = extra ? extra.cursor : page.has_next ? page.next_cursor : undefined;

  async function loadMore() {
    if (!cursor) return;
    const next = await api.recordings(projectId, { ...filters(search), after: cursor });
    setMore({
      rows: [...(extra?.rows ?? []), ...next.results],
      cursor: next.has_next ? next.next_cursor : undefined,
      key,
    });
  }

  return (
    <div className="grid gap-6">
      <div className="flex flex-wrap items-end gap-3">
        <div className="grid gap-1">
          <Label htmlFor="replays-range">Recorded</Label>
          <NativeSelect
            id="replays-range"
            value={search.range}
            onChange={(change) =>
              void navigate({
                search: (previous: ReplaysSearch) => ({
                  ...previous,
                  range: oneOf(RANGES, change.target.value, "-3d"),
                }),
              })
            }
            className="w-40"
          >
            {RANGES.map(([value, label]) => (
              <NativeSelectOption key={value} value={value}>
                {label}
              </NativeSelectOption>
            ))}
          </NativeSelect>
        </div>
        <form
          key={key}
          aria-label="Filters"
          className="flex flex-wrap items-end gap-3"
          onSubmit={(event) => {
            event.preventDefault();
            const form = new FormData(event.currentTarget);
            void navigate({
              search: (previous: ReplaysSearch) => ({
                range: previous.range,
                event: text(form.get("event")),
                level: oneOf(LEVELS, form.get("level"), "") || undefined,
                text: text(form.get("text")),
                match: form.get("match") === "any" ? "any" : undefined,
              }),
            });
          }}
        >
          <div className="grid gap-1">
            <Label htmlFor="replays-event">Performed event</Label>
            <Input
              id="replays-event"
              name="event"
              defaultValue={search.event ?? ""}
              placeholder="add_to_cart"
              disabled={loading}
              className="w-44"
            />
          </div>
          <div className="grid gap-1">
            <Label htmlFor="replays-level">Console level</Label>
            <NativeSelect
              id="replays-level"
              name="level"
              defaultValue={search.level ?? ""}
              disabled={loading}
              className="w-36"
            >
              {LEVELS.map(([value, label]) => (
                <NativeSelectOption key={value} value={value}>
                  {label}
                </NativeSelectOption>
              ))}
            </NativeSelect>
          </div>
          <div className="grid gap-1">
            <Label htmlFor="replays-text">Console contains</Label>
            <Input
              id="replays-text"
              name="text"
              defaultValue={search.text ?? ""}
              disabled={loading}
              className="w-44"
            />
          </div>
          <div className="grid gap-1">
            <Label htmlFor="replays-match">Match</Label>
            <NativeSelect
              id="replays-match"
              name="match"
              defaultValue={search.match ?? "all"}
              disabled={loading}
              className="w-36"
            >
              {MATCHES.map(([value, label]) => (
                <NativeSelectOption key={value} value={value}>
                  {label}
                </NativeSelectOption>
              ))}
            </NativeSelect>
          </div>
          <Button type="submit" variant="outline" disabled={loading}>
            Filter
          </Button>
        </form>
      </div>

      {rows.length === 0 && (search.event || search.level || search.text) ? (
        <p className="text-sm text-muted-foreground">No recordings match these filters.</p>
      ) : rows.length === 0 ? (
        <Empty className="border">
          <EmptyHeader>
            <EmptyTitle>No recordings here</EmptyTitle>
            <EmptyDescription>
              Turn on session replay in{" "}
              <Link to="/project/$projectId/settings" params={{ projectId }}>
                Settings
              </Link>
              : posthog-js then records the pages it runs on, and PostHog's mobile SDKs send
              screenshots when their session replay option is on.
            </EmptyDescription>
          </EmptyHeader>
        </Empty>
      ) : (
        <div className="overflow-x-auto">
          <table className="w-full text-sm">
            <caption className="sr-only">Recordings</caption>
            <thead>
              <tr className="border-b text-left">
                <th scope="col" className="py-2 pr-4 font-medium">
                  Recording
                </th>
                <th scope="col" className="py-2 pr-4 text-right font-medium">
                  Duration
                </th>
                <th scope="col" className="py-2 pr-4 text-right font-medium">
                  Active
                </th>
                <th scope="col" className="py-2 pr-4 text-right font-medium">
                  Clicks
                </th>
                <th scope="col" className="py-2 pr-4 text-right font-medium">
                  Errors
                </th>
                <th scope="col" className="py-2 pr-4 font-medium">
                  Started
                </th>
              </tr>
            </thead>
            <tbody>
              {rows.map((recording) => (
                <tr key={recording.id} className="border-b align-top last:border-0">
                  <th scope="row" className="max-w-md py-2 pr-4 text-left font-normal">
                    <Link
                      to="/project/$projectId/replays/$sessionId"
                      params={{ projectId, sessionId: recording.id }}
                      className={`underline underline-offset-4 ${recording.viewed ? "" : "font-medium"}`}
                    >
                      {recording.person.name ?? recording.distinct_id}
                    </Link>
                    {recording.viewed ? (
                      <span className="ml-2 text-xs text-muted-foreground">watched</span>
                    ) : null}
                    {recording.ongoing ? (
                      <span className="ml-2 text-xs text-muted-foreground">ongoing</span>
                    ) : null}
                    <p className="truncate text-muted-foreground">
                      {recording.start_url ?? recording.snapshot_source}
                    </p>
                  </th>
                  <td className="py-2 pr-4 text-right tabular-nums">
                    {clock(recording.recording_duration * 1000)}
                  </td>
                  <td className="py-2 pr-4 text-right tabular-nums">
                    {clock(recording.active_seconds * 1000)}
                  </td>
                  <td className="py-2 pr-4 text-right tabular-nums">
                    {numberFormat.format(recording.click_count)}
                  </td>
                  <td className="py-2 pr-4 text-right tabular-nums">
                    {numberFormat.format(recording.console_error_count)}
                  </td>
                  <td className="py-2 pr-4 whitespace-nowrap">
                    {formatTime(recording.start_time)}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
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
