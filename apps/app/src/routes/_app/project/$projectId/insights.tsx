import { Link, Outlet, createFileRoute } from "@tanstack/react-router";

const VIEWS = [
  { to: "/project/$projectId/insights", label: "Saved", exact: true },
  { to: "/project/$projectId/insights/trends", label: "Trends", exact: false },
  { to: "/project/$projectId/insights/funnels", label: "Funnels", exact: false },
  { to: "/project/$projectId/insights/retention", label: "Retention", exact: false },
  { to: "/project/$projectId/insights/lifecycle", label: "Lifecycle", exact: false },
  { to: "/project/$projectId/insights/stickiness", label: "Stickiness", exact: false },
] as const;

export const Route = createFileRoute("/_app/project/$projectId/insights")({
  component: Insights,
});

function Insights() {
  const { projectId } = Route.useParams();
  return (
    <div className="grid gap-6">
      <nav aria-label="Insights" className="flex flex-wrap gap-2 text-sm">
        {VIEWS.map((view) => (
          <Link
            key={view.to}
            to={view.to}
            params={{ projectId }}
            activeOptions={{ exact: view.exact, includeSearch: false }}
            className="rounded-md border px-3 py-1 text-muted-foreground"
            activeProps={{
              className: "border-primary bg-primary text-primary-foreground",
              "aria-current": "page",
            }}
          >
            {view.label}
          </Link>
        ))}
      </nav>
      <Outlet />
    </div>
  );
}
