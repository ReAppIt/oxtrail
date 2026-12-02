// Adapted from PostHog's logs viewer (products/logs/frontend/components/LogsViewer/data/logsViewerDataLogic.ts, MIT), see THIRD_PARTY_NOTICES.md.
import { Button } from "@oxtrail/ui/components/button";
import { PauseIcon, PlayIcon } from "lucide-react";
import { useEffect, useEffectEvent } from "react";

import type { LogRow, LogsPage } from "@/lib/api";

/** The most lines a live list holds, and asks for in one poll. */
export const LIVE_LIMIT = 250;
const FIRST_DELAY_MS = 1_000;
const MAX_DELAY_MS = 5_000;

/** The lines a list holds, newest first: where the next page starts, the checkpoint, the last poll's new lines. */
export type Held = {
  rows: LogRow[];
  cursor: string | null;
  checkpoint: string | null;
  fresh: ReadonlySet<string>;
};

export function fromPage(page: LogsPage): Held {
  return {
    rows: page.results,
    cursor: page.hasMore ? page.nextCursor : null,
    checkpoint: page.results[0]?.live_logs_checkpoint ?? null,
    fresh: new Set(),
  };
}

/** The API's order: newest first, by uuid within a microsecond. */
function newestFirst(a: LogRow, b: LogRow) {
  if (a.timestamp !== b.timestamp) return a.timestamp < b.timestamp ? 1 : -1;
  return a.uuid < b.uuid ? 1 : a.uuid > b.uuid ? -1 : 0;
}

/** The API's cursor for the lines after `row`. */
function cursorAfter(row: LogRow) {
  return btoa(JSON.stringify({ timestamp: row.timestamp, uuid: row.uuid }));
}

/** Adds a poll's lines not held yet and keeps the newest LIVE_LIMIT; "Load more" goes on after the last. */
export function merge(current: Held, page: LogsPage): Held {
  const known = new Set(current.rows.map((row) => row.uuid));
  const end = current.rows.at(-1);
  // A late line past the end of a list with more to load comes with "Load more", in its place.
  const beyond = (row: LogRow) => current.cursor !== null && !!end && newestFirst(row, end) > 0;
  const added = page.results.filter((row) => !known.has(row.uuid) && !beyond(row));
  const checkpoint = page.results[0]?.live_logs_checkpoint ?? current.checkpoint;
  const rows =
    added.length === 0
      ? current.rows
      : [...added, ...current.rows].sort(newestFirst).slice(0, LIVE_LIMIT);
  const last = rows.at(-1);
  const cut = current.rows.length + added.length > rows.length || page.hasMore;
  const cursor = cut && last ? cursorAfter(last) : current.cursor;
  const same = checkpoint === current.checkpoint && cursor === current.cursor;
  if (added.length === 0 && same && current.fresh.size === 0) return current;
  return { rows, cursor, checkpoint, fresh: new Set(added.map((row) => row.uuid)) };
}

/** Runs `poll` while `running` and the tab is visible: at once, then a second after each answer, 1.5 times
 * longer after each that brought nothing, up to 5 s. A failed poll calls `stop`. */
export function useLiveTail(
  running: boolean,
  poll: (signal: AbortSignal) => Promise<boolean>,
  stop: (error: unknown) => void,
) {
  const onPoll = useEffectEvent(poll);
  const onStop = useEffectEvent(stop);
  useEffect(() => {
    if (!running) return;
    const controller = new AbortController();
    let delay = FIRST_DELAY_MS;
    let timer: ReturnType<typeof setTimeout> | undefined;
    let busy = false;

    async function tick() {
      timer = undefined;
      if (busy || document.hidden || controller.signal.aborted) return;
      busy = true;
      const started = Date.now();
      try {
        const added = await onPoll(controller.signal);
        delay = added ? FIRST_DELAY_MS : Math.min(delay * 1.5, MAX_DELAY_MS);
      } catch (error) {
        if (!controller.signal.aborted) onStop(error);
        return;
      } finally {
        busy = false;
      }
      if (!document.hidden && !controller.signal.aborted) {
        timer = setTimeout(tick, Math.max(Date.now() - started, delay));
      }
    }

    function visibility() {
      clearTimeout(timer);
      timer = undefined;
      if (!document.hidden) void tick();
    }

    document.addEventListener("visibilitychange", visibility);
    void tick();
    return () => {
      document.removeEventListener("visibilitychange", visibility);
      clearTimeout(timer);
      controller.abort();
    };
  }, [running]);
}

export function LiveTailButton({ running, onClick }: { running: boolean; onClick: () => void }) {
  return (
    <Button
      type="button"
      variant={running ? "default" : "outline"}
      aria-pressed={running}
      onClick={onClick}
    >
      {running ? <PauseIcon aria-hidden /> : <PlayIcon aria-hidden />}
      Live tail
    </Button>
  );
}

/** Says the list is live, with a pulsing dot. */
export function LiveStatus() {
  return (
    <p role="status" className="flex items-center gap-2 text-sm text-muted-foreground">
      <span className="relative flex size-2" aria-hidden>
        <span className="absolute inline-flex size-full animate-ping rounded-full bg-emerald-500 opacity-75 motion-reduce:animate-none" />
        <span className="relative inline-flex size-2 rounded-full bg-emerald-500" />
      </span>
      Live: new lines appear as they arrive, the newest {LIVE_LIMIT} kept.
    </p>
  );
}
