import { Button } from "@oxtrail/ui/components/button";
import { Link } from "@tanstack/react-router";
import { ChevronDown, ChevronRight } from "lucide-react";
import { Fragment, useState } from "react";

import { Properties } from "@/components/properties";
import { type EventRow, type Page, api } from "@/lib/api";
import { formatTime } from "@/lib/format";

/** Events newest first; a row opens its properties, "Load more" fetches the next page. */
export function EventsTable({
  projectId,
  first,
  empty = "No events yet.",
}: {
  projectId: string;
  first: Page<EventRow>;
  empty?: string;
}) {
  const [rows, setRows] = useState(first.results);
  const [next, setNext] = useState(first.next);
  const [open, setOpen] = useState<string>();
  const [loading, setLoading] = useState(false);

  async function loadMore() {
    if (!next || loading) return;
    setLoading(true);
    try {
      const page = await api.next<EventRow>(next);
      setRows((current) => [...current, ...page.results]);
      setNext(page.next);
    } finally {
      setLoading(false);
    }
  }

  if (rows.length === 0) {
    return <p className="text-sm text-muted-foreground">{empty}</p>;
  }

  return (
    <div className="grid gap-4">
      <div className="overflow-x-auto">
        <table className="w-full text-left text-sm">
          <thead className="border-b text-xs text-muted-foreground">
            <tr>
              <th scope="col" className="py-2 pr-4 font-medium">
                Event
              </th>
              <th scope="col" className="py-2 pr-4 font-medium">
                Person
              </th>
              <th scope="col" className="py-2 pr-4 font-medium">
                URL or screen
              </th>
              <th scope="col" className="py-2 font-medium">
                Time
              </th>
            </tr>
          </thead>
          <tbody>
            {rows.map((row) => {
              const expanded = open === row.id;
              const where = row.properties.$current_url ?? row.properties.$screen_name;
              return (
                <Fragment key={row.id}>
                  <tr className="border-b align-top">
                    <td className="py-2 pr-4">
                      <button
                        type="button"
                        aria-expanded={expanded}
                        aria-controls={`event-${row.id}`}
                        onClick={() => setOpen(expanded ? undefined : row.id)}
                        className="flex items-center gap-1 text-left font-medium hover:underline"
                      >
                        {expanded ? (
                          <ChevronDown aria-hidden className="size-3.5 shrink-0" />
                        ) : (
                          <ChevronRight aria-hidden className="size-3.5 shrink-0" />
                        )}
                        {row.event}
                      </button>
                    </td>
                    <td className="py-2 pr-4">
                      {row.person ? (
                        <Link
                          to="/project/$projectId/persons/$personId"
                          params={{ projectId, personId: row.person.id }}
                          className="underline-offset-4 hover:underline"
                        >
                          {row.person.name}
                        </Link>
                      ) : (
                        <span className="text-muted-foreground">{row.distinct_id}</span>
                      )}
                    </td>
                    <td className="max-w-xs truncate py-2 pr-4 text-muted-foreground">
                      {typeof where === "string" ? where : ""}
                    </td>
                    <td className="py-2 whitespace-nowrap text-muted-foreground">
                      <time dateTime={row.timestamp}>{formatTime(row.timestamp)}</time>
                    </td>
                  </tr>
                  {expanded ? (
                    <tr id={`event-${row.id}`} className="border-b">
                      <td colSpan={4} className="py-3">
                        <Properties properties={row.properties} />
                      </td>
                    </tr>
                  ) : null}
                </Fragment>
              );
            })}
          </tbody>
        </table>
      </div>
      {next ? (
        <Button
          variant="outline"
          className="justify-self-start"
          onClick={loadMore}
          aria-disabled={loading}
        >
          {loading ? "Loading…" : "Load more"}
        </Button>
      ) : null}
    </div>
  );
}
