import { createFileRoute, redirect } from "@tanstack/react-router";

import { api } from "@/lib/api";

/** The first project's events, or creating the first project. */
export const Route = createFileRoute("/_app/")({
  beforeLoad: async () => {
    const { results } = await api.projects();
    const first = results[0];
    if (!first) throw redirect({ to: "/projects/new" });
    throw redirect({ to: "/project/$projectId/events", params: { projectId: String(first.id) } });
  },
});
