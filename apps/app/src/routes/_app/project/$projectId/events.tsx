import { Button } from "@oxtrail/ui/components/button";
import { Input } from "@oxtrail/ui/components/input";
import { Label } from "@oxtrail/ui/components/label";
import { createFileRoute, useNavigate } from "@tanstack/react-router";
import type { FormEvent } from "react";

import { EventsTable } from "@/components/events-table";
import { api } from "@/lib/api";

export const Route = createFileRoute("/_app/project/$projectId/events")({
  head: () => ({ meta: [{ title: "Events · Oxtrail" }] }),
  validateSearch: (search: Record<string, unknown>): { event?: string } => ({
    event: typeof search.event === "string" && search.event ? search.event : undefined,
  }),
  loaderDeps: ({ search }) => ({ event: search.event }),
  loader: ({ params, deps }) => api.events(params.projectId, { event: deps.event }),
  component: Events,
});

function Events() {
  const first = Route.useLoaderData();
  const { event } = Route.useSearch();
  const { projectId } = Route.useParams();
  const navigate = useNavigate({ from: Route.fullPath });

  function filter(form: FormEvent<HTMLFormElement>) {
    form.preventDefault();
    const value = new FormData(form.currentTarget).get("event");
    void navigate({ search: { event: typeof value === "string" && value ? value : undefined } });
  }

  return (
    <div className="grid gap-6">
      <form className="flex flex-wrap items-end gap-2" onSubmit={filter}>
        <div className="grid gap-1">
          <Label htmlFor="event">Event name</Label>
          <Input
            id="event"
            name="event"
            defaultValue={event}
            placeholder="$pageview"
            className="w-56"
          />
        </div>
        <Button type="submit" variant="outline">
          Filter
        </Button>
      </form>
      <EventsTable key={event ?? ""} projectId={projectId} first={first} />
    </div>
  );
}
