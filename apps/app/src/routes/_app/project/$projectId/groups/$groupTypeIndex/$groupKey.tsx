import { Link, createFileRoute, notFound } from "@tanstack/react-router";

import { EventsTable } from "@/components/events-table";
import { Properties } from "@/components/properties";
import { api } from "@/lib/api";
import { formatTime } from "@/lib/format";
import { plural } from "@/lib/groups";

export const Route = createFileRoute("/_app/project/$projectId/groups/$groupTypeIndex/$groupKey")({
  head: () => ({ meta: [{ title: "Group · Oxtrail" }] }),
  loader: async ({ params }) => {
    const index = Number(params.groupTypeIndex);
    if (!Number.isInteger(index)) throw notFound();
    const filter = [
      { key: `$group_${index}`, value: params.groupKey, operator: "exact", type: "event" },
    ];
    const [types, group, events] = await Promise.all([
      api.groupTypes(params.projectId),
      api.group(params.projectId, index, params.groupKey),
      api.events(params.projectId, { properties: JSON.stringify(filter) }),
    ]);
    return { type: types.find((item) => item.group_type_index === index), group, events };
  },
  component: GroupPage,
});

function GroupPage() {
  const { type, group, events } = Route.useLoaderData();
  const { projectId } = Route.useParams();
  return (
    <div className="grid gap-8">
      <section aria-labelledby="group-key">
        {type ? (
          <Link
            to="/project/$projectId/groups"
            params={{ projectId }}
            search={{ type: type.group_type_index }}
            className="text-sm text-muted-foreground capitalize underline-offset-4 hover:underline"
          >
            {plural(type)}
          </Link>
        ) : null}
        <h2 id="group-key" className="mt-1 text-lg font-semibold break-all">
          {group.group_key}
        </h2>
        <p className="mt-1 text-sm text-muted-foreground">
          First seen <time dateTime={group.created_at}>{formatTime(group.created_at)}</time>
        </p>
        <h3 className="mt-6 text-sm font-semibold">Properties</h3>
        <div className="mt-2">
          <Properties properties={group.group_properties} />
        </div>
      </section>
      <section aria-labelledby="group-events">
        <h2 id="group-events" className="text-lg font-semibold">
          Events
        </h2>
        <div className="mt-4">
          <EventsTable projectId={projectId} first={events} />
        </div>
      </section>
    </div>
  );
}
