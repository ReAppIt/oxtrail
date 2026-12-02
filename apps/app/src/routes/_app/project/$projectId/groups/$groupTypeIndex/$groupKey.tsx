import { Label } from "@oxtrail/ui/components/label";
import { NativeSelect, NativeSelectOption } from "@oxtrail/ui/components/native-select";
import { Link, createFileRoute, notFound, useNavigate } from "@tanstack/react-router";

import { EventsTable } from "@/components/events-table";
import { Properties } from "@/components/properties";
import { api } from "@/lib/api";
import { formatTime } from "@/lib/format";
import { plural } from "@/lib/groups";
import { oneOf } from "@/lib/insights";

/** The windows the group's events are listed in; the first is PostHog's default. */
const RANGES = [
  ["-24h", "Last 24 hours"],
  ["-7d", "Last 7 days"],
  ["-30d", "Last 30 days"],
  ["-90d", "Last 90 days"],
] as const;

type Range = (typeof RANGES)[number][0];
type GroupSearch = { range?: Range };

const HOUR_MS = 3_600_000;
const SPAN_MS: Record<Range, number> = {
  "-24h": 24 * HOUR_MS,
  "-7d": 7 * 24 * HOUR_MS,
  "-30d": 30 * 24 * HOUR_MS,
  "-90d": 90 * 24 * HOUR_MS,
};

export const Route = createFileRoute("/_app/project/$projectId/groups/$groupTypeIndex/$groupKey")({
  head: () => ({ meta: [{ title: "Group · Oxtrail" }] }),
  validateSearch: (search: Record<string, unknown>): GroupSearch => {
    const range = oneOf(RANGES, search.range, "-24h");
    return range === "-24h" ? {} : { range };
  },
  loaderDeps: ({ search }) => search,
  loader: async ({ params, deps }) => {
    const index = Number(params.groupTypeIndex);
    if (!Number.isInteger(index)) throw notFound();
    const filter = [
      { key: `$group_${index}`, value: params.groupKey, operator: "exact", type: "event" },
    ];
    const after = new Date(Date.now() - SPAN_MS[deps.range ?? "-24h"]).toISOString();
    const [types, group, events] = await Promise.all([
      api.groupTypes(params.projectId),
      api.group(params.projectId, index, params.groupKey),
      api.events(params.projectId, { properties: JSON.stringify(filter), after }),
    ]);
    return { type: types.find((item) => item.group_type_index === index), group, events };
  },
  component: GroupPage,
});

function GroupPage() {
  const { type, group, events } = Route.useLoaderData();
  const range = Route.useSearch().range ?? "-24h";
  const { projectId } = Route.useParams();
  const navigate = useNavigate({ from: Route.fullPath });
  return (
    <div className="grid gap-8">
      <section aria-labelledby="group-key">
        {type ? (
          <Link
            to="/project/$projectId/groups"
            params={{ projectId }}
            search={{ type: type.group_type_index }}
            className="text-sm text-muted-foreground underline-offset-4 hover:underline"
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
        <div className="flex flex-wrap items-end justify-between gap-3">
          <h2 id="group-events" className="text-lg font-semibold">
            Events
          </h2>
          <div className="grid gap-1">
            <Label htmlFor="group-events-range">Time</Label>
            <NativeSelect
              id="group-events-range"
              value={range}
              onChange={(change) =>
                void navigate({
                  search: { range: oneOf(RANGES, change.target.value, "-24h") },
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
        <div className="mt-4">
          <EventsTable
            key={range}
            projectId={projectId}
            first={events}
            empty="No events in this time range."
          />
        </div>
      </section>
    </div>
  );
}
