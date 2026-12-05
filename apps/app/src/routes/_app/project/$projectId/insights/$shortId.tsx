import { Button } from "@oxtrail/ui/components/button";
import { Label } from "@oxtrail/ui/components/label";
import { NativeSelect, NativeSelectOption } from "@oxtrail/ui/components/native-select";
import { createFileRoute, useNavigate, useRouter } from "@tanstack/react-router";
import { useState } from "react";

import { AnnotationsPlace } from "@/components/annotations";
import { InsightResult } from "@/components/insight-result";
import { api } from "@/lib/api";
import { KIND_NAMES, describeQuery, kindOf } from "@/lib/insights";

export const Route = createFileRoute("/_app/project/$projectId/insights/$shortId")({
  head: () => ({ meta: [{ title: "Insight · Oxtrail" }] }),
  loader: async ({ params }) => {
    const [insight, dashboards] = await Promise.all([
      api.insight(params.projectId, params.shortId),
      api.dashboards(params.projectId),
    ]);
    return { insight, dashboards: dashboards.results };
  },
  component: InsightPage,
});

function InsightPage() {
  const { insight, dashboards } = Route.useLoaderData();
  const { projectId } = Route.useParams();
  const router = useRouter();
  const navigate = useNavigate();
  const [dashboard, setDashboard] = useState("");
  const name = insight.name ?? insight.derived_name ?? describeQuery(insight.query);
  const kind = kindOf(insight.query);
  const others = dashboards.filter((item) => !insight.dashboards.includes(item.id));
  const on = dashboards.filter((item) => insight.dashboards.includes(item.id));

  async function addToDashboard() {
    if (!dashboard) return;
    await api.updateInsight(projectId, insight.id, {
      dashboards: [...insight.dashboards, Number(dashboard)],
    });
    setDashboard("");
    await router.invalidate();
  }

  async function remove() {
    await api.updateInsight(projectId, insight.id, { deleted: true });
    await navigate({ to: "/project/$projectId/insights", params: { projectId } });
  }

  return (
    <article className="grid gap-4">
      <div className="flex flex-wrap items-start justify-between gap-4">
        <div>
          <h2 className="text-lg font-semibold">{name}</h2>
          <p className="text-sm text-muted-foreground">
            {KIND_NAMES[kind] ?? kind}
            {insight.description ? ` · ${insight.description}` : ""}
          </p>
          {on.length > 0 ? (
            <p className="text-sm text-muted-foreground">
              On {on.map((item) => item.name ?? `Dashboard ${item.id}`).join(", ")}
            </p>
          ) : null}
        </div>
        <Button variant="outline" onClick={() => void remove()}>
          Delete insight
        </Button>
      </div>
      {insight.query_status?.error ? (
        <p
          role="alert"
          className="rounded-lg border border-destructive p-3 text-sm text-destructive"
        >
          {insight.query_status.error_message}
        </p>
      ) : (
        <section className="rounded-lg border p-4" aria-label={name}>
          <AnnotationsPlace
            place={{ insightId: insight.id, insightDashboards: insight.dashboards }}
          >
            <InsightResult query={insight.query} result={insight.result} label={name} />
          </AnnotationsPlace>
        </section>
      )}
      {others.length > 0 ? (
        <div className="flex flex-wrap items-end gap-3">
          <div className="grid gap-1">
            <Label htmlFor="add-dashboard">Add to dashboard</Label>
            <NativeSelect
              id="add-dashboard"
              value={dashboard}
              onChange={(change) => setDashboard(change.target.value)}
              className="w-56"
            >
              <NativeSelectOption value="">Choose a dashboard</NativeSelectOption>
              {others.map((item) => (
                <NativeSelectOption key={item.id} value={String(item.id)}>
                  {item.name ?? `Dashboard ${item.id}`}
                </NativeSelectOption>
              ))}
            </NativeSelect>
          </div>
          <Button variant="outline" onClick={() => void addToDashboard()}>
            Add
          </Button>
        </div>
      ) : null}
    </article>
  );
}
