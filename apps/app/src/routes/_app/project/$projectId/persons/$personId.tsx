import { createFileRoute } from "@tanstack/react-router";

import { EventsTable } from "@/components/events-table";
import { GeoipAttribution } from "@/components/geoip";
import { Properties } from "@/components/properties";
import { api } from "@/lib/api";
import { formatTime } from "@/lib/format";

export const Route = createFileRoute("/_app/project/$projectId/persons/$personId")({
  head: () => ({ meta: [{ title: "Person · Oxtrail" }] }),
  loader: async ({ params }) => {
    const [person, events, geoip] = await Promise.all([
      api.person(params.projectId, params.personId),
      api.events(params.projectId, { person_id: params.personId }),
      api.geoip(),
    ]);
    return { person, events, geoip: geoip.database };
  },
  component: PersonPage,
});

function PersonPage() {
  const { person, events, geoip } = Route.useLoaderData();
  const located = Object.keys(person.properties).some((key) => key.includes("geoip_"));
  const { projectId } = Route.useParams();
  return (
    <div className="grid gap-8">
      <section aria-labelledby="person-name">
        <h2 id="person-name" className="text-lg font-semibold">
          {person.name}
        </h2>
        <p className="mt-1 text-sm text-muted-foreground">
          {person.is_identified ? "Identified" : "Anonymous"} · first seen{" "}
          <time dateTime={person.created_at}>{formatTime(person.created_at)}</time>
        </p>
        <h3 className="mt-6 text-sm font-semibold">Distinct IDs</h3>
        <ul className="mt-2 grid gap-1 font-mono text-xs">
          {person.distinct_ids.map((id) => (
            <li key={id}>{id}</li>
          ))}
        </ul>
        <h3 className="mt-6 text-sm font-semibold">Properties</h3>
        <div className="mt-2">
          <Properties properties={person.properties} />
        </div>
        {located ? (
          <div className="mt-2">
            <GeoipAttribution database={geoip} />
          </div>
        ) : null}
      </section>
      <section aria-labelledby="person-events">
        <h2 id="person-events" className="text-lg font-semibold">
          Events
        </h2>
        <div className="mt-4">
          <EventsTable projectId={projectId} first={events} />
        </div>
      </section>
    </div>
  );
}
