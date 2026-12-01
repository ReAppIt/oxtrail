import { Button } from "@oxtrail/ui/components/button";
import { Link, createFileRoute } from "@tanstack/react-router";
import { useEffect, useState } from "react";

import { ReplayPlayer, clock } from "@/components/replay-player";
import { api } from "@/lib/api";
import { formatTime } from "@/lib/format";
import { type StoredEvent, parseLines, prepare } from "@/lib/replay";

/** Most blocks fetched in one request, as the snapshots endpoint allows. */
const BLOCKS_PER_REQUEST = 100;

export const Route = createFileRoute("/_app/project/$projectId/replays/$sessionId")({
  head: () => ({ meta: [{ title: "Replay · Oxtrail" }] }),
  loader: async ({ params }) => {
    const { projectId, sessionId } = params;
    const [recording, { sources }, logs] = await Promise.all([
      api.recording(projectId, sessionId),
      api.snapshotSources(projectId, sessionId),
      api.consoleLogs(projectId, sessionId),
    ]);
    const stored: StoredEvent[] = [];
    for (let start = 0; start < sources.length; start += BLOCKS_PER_REQUEST) {
      const end = Math.min(start + BLOCKS_PER_REQUEST, sources.length) - 1;
      stored.push(...parseLines(await api.snapshotBlocks(projectId, sessionId, start, end)));
    }
    return { recording, events: await prepare(stored), logs: logs.results };
  },
  component: Replay,
});

/** The console plugin writes arguments as JSON text: show the first line, the rest on request. */
function ConsoleMessage({ message }: { message: string }) {
  const text = message.replaceAll("\\n", "\n");
  const [first, ...rest] = text.split("\n");
  if (rest.length === 0) {
    return <span className="min-w-0 flex-1 font-mono break-words">{text}</span>;
  }
  return (
    <details className="min-w-0 flex-1 font-mono">
      <summary className="cursor-pointer break-words">{first}</summary>
      <pre className="mt-1 text-xs whitespace-pre-wrap text-muted-foreground">
        {rest.join("\n")}
      </pre>
    </details>
  );
}

const LEVEL_STYLES: Record<string, string> = {
  error: "border-destructive text-destructive",
  warn: "border-amber-600 text-amber-700 dark:border-amber-400 dark:text-amber-300",
};

function Replay() {
  const { recording, events, logs } = Route.useLoaderData();
  const { projectId, sessionId } = Route.useParams();
  const [seekTo, setSeekTo] = useState<{ at: number }>();
  const first = events[0]?.timestamp ?? 0;

  useEffect(() => {
    void api.markViewed(projectId, sessionId).catch(() => undefined);
  }, [projectId, sessionId]);

  return (
    <div className="grid gap-6">
      <div className="flex flex-wrap items-baseline justify-between gap-2">
        <h2 className="text-lg font-semibold">{recording.person.name ?? recording.distinct_id}</h2>
        <Link
          to="/project/$projectId/replays"
          params={{ projectId }}
          search={{ range: "-3d" }}
          className="text-sm underline underline-offset-4"
        >
          All recordings
        </Link>
      </div>
      {events.length === 0 ? (
        <p className="text-sm text-muted-foreground">This recording has nothing to show yet.</p>
      ) : (
        <ReplayPlayer events={events} seekTo={seekTo} />
      )}
      <dl className="grid gap-x-6 gap-y-1 text-sm sm:grid-cols-[max-content_1fr]">
        <dt className="text-muted-foreground">Started</dt>
        <dd>{formatTime(recording.start_time)}</dd>
        <dt className="text-muted-foreground">Duration</dt>
        <dd className="tabular-nums">
          {clock(recording.recording_duration * 1000)}, active{" "}
          {clock(recording.active_seconds * 1000)}
        </dd>
        <dt className="text-muted-foreground">First page</dt>
        <dd className="break-all">{recording.start_url ?? "—"}</dd>
        <dt className="text-muted-foreground">Clicks and keypresses</dt>
        <dd className="tabular-nums">
          {recording.click_count} clicks, {recording.keypress_count} keypresses
        </dd>
        <dt className="text-muted-foreground">Sent by</dt>
        <dd>{recording.snapshot_library ?? recording.snapshot_source}</dd>
      </dl>
      {logs.length > 0 ? (
        <section aria-labelledby="console">
          <h3 id="console" className="text-sm font-semibold">
            Console
          </h3>
          <ol className="mt-2 grid gap-1" aria-label="Console logs">
            {logs.map((log, index) => {
              const at = new Date(log.timestamp).getTime() - first;
              return (
                <li key={index} className="flex flex-wrap items-baseline gap-x-3 text-sm">
                  <Button
                    variant="link"
                    size="xs"
                    className="px-0 tabular-nums"
                    onClick={() => setSeekTo({ at })}
                    aria-label={`Go to ${clock(at)}`}
                  >
                    {clock(at)}
                  </Button>
                  <span
                    className={`rounded-sm border px-1 text-xs uppercase ${LEVEL_STYLES[log.level] ?? "text-muted-foreground"}`}
                  >
                    {log.level}
                  </span>
                  <ConsoleMessage message={log.message} />
                </li>
              );
            })}
          </ol>
        </section>
      ) : null}
    </div>
  );
}
