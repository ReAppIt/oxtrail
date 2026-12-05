import { Button } from "@oxtrail/ui/components/button";
import { Label } from "@oxtrail/ui/components/label";
import { NativeSelect, NativeSelectOption } from "@oxtrail/ui/components/native-select";
import { Link, createFileRoute, useNavigate, useRouter } from "@tanstack/react-router";

import { AnnotationsPlace } from "@/components/annotations";
import { InsightResult } from "@/components/insight-result";
import { api } from "@/lib/api";
import { RANGES, describeQuery } from "@/lib/insights";

export const Route = createFileRoute("/_app/project/$projectId/dashboards/$dashboardId")({
  head: () => ({ meta: [{ title: "Dashboard · Oxtrail" }] }),
  loader: ({ params }) => api.dashboard(params.projectId, params.dashboardId),
  component: DashboardPage,
});

function DashboardPage() {
  const dashboard = Route.useLoaderData();
  const { projectId } = Route.useParams();
  const router = useRouter();
  const navigate = useNavigate();
  const name = dashboard.name ?? `Dashboard ${dashboard.id}`;
  const range = dashboard.filters?.date_from ?? "";

  async function setRange(value: string) {
    await api.updateDashboard(projectId, dashboard.id, {
      filters: value ? { date_from: value, date_to: null } : {},
    });
    await router.invalidate();
  }

  async function removeTile(id: number) {
    await api.updateDashboard(projectId, dashboard.id, { tiles: [{ id, deleted: true }] });
    await router.invalidate();
  }

  async function remove() {
    await api.updateDashboard(projectId, dashboard.id, { deleted: true });
    await navigate({ to: "/project/$projectId/dashboards", params: { projectId } });
  }

  const tiles = dashboard.tiles ?? [];

  return (
    <div className="grid gap-6">
      <div className="flex flex-wrap items-end justify-between gap-4">
        <div>
          <h2 className="text-lg font-semibold">{name}</h2>
          {dashboard.description ? (
            <p className="text-sm text-muted-foreground">{dashboard.description}</p>
          ) : null}
        </div>
        <div className="flex flex-wrap items-end gap-3">
          <div className="grid gap-1">
            <Label htmlFor="dashboard-range">Date range</Label>
            <NativeSelect
              id="dashboard-range"
              value={range}
              onChange={(change) => void setRange(change.target.value)}
              className="w-44"
            >
              <NativeSelectOption value="">Each insight's own</NativeSelectOption>
              {RANGES.map(([value, label]) => (
                <NativeSelectOption key={value} value={value}>
                  {label}
                </NativeSelectOption>
              ))}
            </NativeSelect>
          </div>
          <Button variant="outline" onClick={() => void remove()}>
            Delete dashboard
          </Button>
        </div>
      </div>

      {tiles.length === 0 ? (
        <p className="text-sm text-muted-foreground">
          Nothing here yet. Save an insight onto this dashboard from{" "}
          <Link
            to="/project/$projectId/insights"
            params={{ projectId }}
            className="underline underline-offset-4"
          >
            Insights
          </Link>
          .
        </p>
      ) : (
        <div className="grid gap-4 lg:grid-cols-2">
          {tiles.map((tile) => {
            if (tile.text) {
              return (
                <section
                  key={tile.id}
                  className="rounded-lg border p-4 text-sm whitespace-pre-wrap lg:col-span-2"
                >
                  {tile.text.body}
                </section>
              );
            }
            const insight = tile.insight;
            if (!insight) return null;
            const title = insight.name ?? insight.derived_name ?? describeQuery(insight.query);
            return (
              <section
                key={tile.id}
                aria-label={title}
                className="grid content-start gap-3 rounded-lg border p-4"
              >
                <div className="flex items-start justify-between gap-3">
                  <h3 className="font-medium">
                    <Link
                      to="/project/$projectId/insights/$shortId"
                      params={{ projectId, shortId: insight.short_id }}
                      className="underline-offset-4 hover:underline"
                    >
                      {title}
                    </Link>
                  </h3>
                  <Button variant="outline" size="sm" onClick={() => void removeTile(tile.id)}>
                    Remove<span className="sr-only"> {title}</span>
                  </Button>
                </div>
                {insight.query_status?.error ? (
                  <p role="alert" className="text-sm text-destructive">
                    {insight.query_status.error_message}
                  </p>
                ) : (
                  <AnnotationsPlace place={{ insightId: insight.id, dashboardId: dashboard.id }}>
                    <InsightResult query={insight.query} result={insight.result} label={title} />
                  </AnnotationsPlace>
                )}
              </section>
            );
          })}
        </div>
      )}
    </div>
  );
}
