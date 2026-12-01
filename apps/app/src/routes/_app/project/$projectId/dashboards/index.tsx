import { Button } from "@oxtrail/ui/components/button";
import { Link, createFileRoute, useNavigate } from "@tanstack/react-router";

import { Field, text, useAuthSubmit } from "@/components/auth-form";
import { api } from "@/lib/api";
import { formatTime } from "@/lib/format";

export const Route = createFileRoute("/_app/project/$projectId/dashboards/")({
  head: () => ({ meta: [{ title: "Dashboards · Oxtrail" }] }),
  loader: async ({ params }) => (await api.dashboards(params.projectId)).results,
  component: Dashboards,
});

function Dashboards() {
  const dashboards = Route.useLoaderData();
  const { projectId } = Route.useParams();
  const navigate = useNavigate();
  let created = 0;
  const { pending, onSubmit, errorSummary, fieldError } = useAuthSubmit(
    async (form) => {
      const name = text(form, "dashboard-name").trim();
      created = (await api.createDashboard(projectId, { name: name || "New dashboard" })).id;
    },
    () =>
      navigate({
        to: "/project/$projectId/dashboards/$dashboardId",
        params: { projectId, dashboardId: String(created) },
      }),
  );

  return (
    <div className="grid gap-8">
      {dashboards.length === 0 ? (
        <p className="text-sm text-muted-foreground">
          No dashboards yet. A dashboard gathers saved insights and notes on one page.
        </p>
      ) : (
        <ul className="grid gap-2">
          {dashboards.map((dashboard) => (
            <li key={dashboard.id} className="flex flex-wrap items-baseline gap-x-3 border-b pb-2">
              <Link
                to="/project/$projectId/dashboards/$dashboardId"
                params={{ projectId, dashboardId: String(dashboard.id) }}
                className="font-medium underline underline-offset-4"
              >
                {dashboard.name ?? `Dashboard ${dashboard.id}`}
              </Link>
              <span className="text-sm text-muted-foreground">
                Created {formatTime(dashboard.created_at)}
              </span>
            </li>
          ))}
        </ul>
      )}
      <section aria-labelledby="new-dashboard" className="grid max-w-md gap-3">
        <h2 id="new-dashboard" className="font-medium">
          New dashboard
        </h2>
        {errorSummary}
        <form className="flex flex-wrap items-end gap-3" onSubmit={onSubmit} noValidate>
          <div className="w-64">
            <Field id="dashboard-name" label="Name" error={fieldError("name")} />
          </div>
          <Button type="submit" aria-disabled={pending}>
            {pending ? "Creating…" : "Create dashboard"}
          </Button>
        </form>
      </section>
    </div>
  );
}
