import { Link, createFileRoute, useNavigate } from "@tanstack/react-router";

import { FlagEditor } from "@/components/flag-editor";
import { api } from "@/lib/api";

export const Route = createFileRoute("/_app/project/$projectId/flags/new")({
  head: () => ({ meta: [{ title: "New feature flag · Oxtrail" }] }),
  loader: async ({ params }) => ({ groupTypes: await api.groupTypes(params.projectId) }),
  component: NewFlag,
});

function NewFlag() {
  const { groupTypes } = Route.useLoaderData();
  const { projectId } = Route.useParams();
  const navigate = useNavigate();
  return (
    <div className="grid gap-6">
      <div>
        <p className="text-sm">
          <Link
            to="/project/$projectId/flags"
            params={{ projectId }}
            className="text-muted-foreground underline-offset-4 hover:underline"
          >
            Feature flags
          </Link>
        </p>
        <h2 className="text-lg font-semibold">New feature flag</h2>
        <p className="text-sm text-muted-foreground">
          A new flag reaches no one until a condition set has a rollout above 0%.
        </p>
      </div>
      <FlagEditor
        projectId={projectId}
        groupTypes={groupTypes}
        onSaved={(flag) =>
          navigate({
            to: "/project/$projectId/flags/$flagId",
            params: { projectId, flagId: String(flag.id) },
          })
        }
        cancel={
          <Link
            to="/project/$projectId/flags"
            params={{ projectId }}
            className="text-sm underline underline-offset-4"
          >
            Cancel
          </Link>
        }
      />
    </div>
  );
}
