import { Button } from "@oxtrail/ui/components/button";
import { Empty, EmptyDescription, EmptyHeader, EmptyTitle } from "@oxtrail/ui/components/empty";
import { Label } from "@oxtrail/ui/components/label";
import { NativeSelect, NativeSelectOption } from "@oxtrail/ui/components/native-select";
import { Link, createFileRoute, useNavigate } from "@tanstack/react-router";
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

type ReplaysSearch = { range: (typeof RANGES)[number][0] };

const PAGE = "50";

export const Route = createFileRoute("/_app/project/$projectId/replays/")({
  head: () => ({ meta: [{ title: "Replays · Oxtrail" }] }),
  validateSearch: (search: Record<string, unknown>): ReplaysSearch => ({
    range: oneOf(RANGES, search.range, "-3d"),
  }),
  loaderDeps: ({ search }) => search,
  loader: ({ params, deps }) =>
    api.recordings(params.projectId, { date_from: deps.range, limit: PAGE }),
  component: Replays,
});

const numberFormat = new Intl.NumberFormat();

function Replays() {
  const page = Route.useLoaderData();
  const search = Route.useSearch();
  const { projectId } = Route.useParams();
  const navigate = useNavigate({ from: Route.fullPath });
  const [more, setMore] = useState<{ rows: Recording[]; cursor?: string; key: string }>();
  const key = JSON.stringify(search);
  const extra = more?.key === key ? more : undefined;
  const rows = [...page.results, ...(extra?.rows ?? [])];
  const cursor = extra ? extra.cursor : page.has_next ? page.next_cursor : undefined;

  async function loadMore() {
    if (!cursor) return;
    const next = await api.recordings(projectId, {
      date_from: search.range,
      limit: PAGE,
      after: cursor,
    });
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
      </div>

      {rows.length === 0 ? (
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
