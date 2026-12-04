import { Link, Outlet, createFileRoute } from "@tanstack/react-router";

import { api } from "@/lib/api";

const TABS = [
  { to: "/project/$projectId/events", label: "Events" },
  { to: "/project/$projectId/web", label: "Web analytics" },
  { to: "/project/$projectId/insights", label: "Insights" },
  { to: "/project/$projectId/dashboards", label: "Dashboards" },
  { to: "/project/$projectId/annotations", label: "Annotations" },
  { to: "/project/$projectId/errors", label: "Errors" },
  { to: "/project/$projectId/logs", label: "Logs" },
  { to: "/project/$projectId/replays", label: "Replays" },
  { to: "/project/$projectId/flags", label: "Feature flags" },
  { to: "/project/$projectId/surveys", label: "Surveys" },
  { to: "/project/$projectId/persons", label: "Persons" },
  { to: "/project/$projectId/groups", label: "Groups" },
  { to: "/project/$projectId/settings", label: "Settings" },
] as const;

export const Route = createFileRoute("/_app/project/$projectId")({
  loader: async ({ params }) => {
    const [project, projects] = await Promise.all([api.project(params.projectId), api.projects()]);
    return { project, projects: projects.results };
  },
  component: ProjectLayout,
});

function ProjectLayout() {
  const { project, projects } = Route.useLoaderData();
  return (
    <div className="mx-auto max-w-6xl px-4 py-6">
      <div className="flex flex-wrap items-center justify-between gap-4">
        <h1 className="text-xl font-semibold">{project.name}</h1>
        <nav aria-label="Projects" className="flex flex-wrap items-center gap-3 text-sm">
          {projects
            .filter((other) => other.id !== project.id)
            .map((other) => (
              <Link
                key={other.id}
                to="/project/$projectId/events"
                params={{ projectId: String(other.id) }}
                className="text-muted-foreground underline-offset-4 hover:underline"
              >
                {other.name}
              </Link>
            ))}
          <Link to="/projects/new" className="underline underline-offset-4">
            New project
          </Link>
        </nav>
      </div>
      <nav aria-label="Project" className="mt-4 flex gap-4 overflow-x-auto border-b text-sm">
        {TABS.map((tab) => (
          <Link
            key={tab.to}
            to={tab.to}
            params={{ projectId: String(project.id) }}
            className="-mb-px border-b-2 border-transparent pb-2 whitespace-nowrap text-muted-foreground"
            activeProps={{ className: "border-primary text-foreground", "aria-current": "page" }}
          >
            {tab.label}
          </Link>
        ))}
      </nav>
      <div className="mt-6">
        <Outlet />
      </div>
    </div>
  );
}
