import { Link, createFileRoute, useNavigate } from "@tanstack/react-router";

import { FlagEditor } from "@/components/flag-editor";
import { api } from "@/lib/api";

export const Route = createFileRoute("/_app/project/$projectId/flags/$flagId/edit")({
  head: () => ({ meta: [{ title: "Edit feature flag · Oxtrail" }] }),
  // The form starts from the flag as saved now: a cached one would send a stale version.
  loader: {
    staleReloadMode: "blocking",
    handler: async ({ params }) => {
      const [flag, groupTypes] = await Promise.all([
        api.featureFlag(params.projectId, params.flagId),
        api.groupTypes(params.projectId),
      ]);
      return { flag, groupTypes };
    },
  },
  preloadStaleTime: 0,
  component: EditFlag,
});

function EditFlag() {
  const { flag, groupTypes } = Route.useLoaderData();
  const { projectId } = Route.useParams();
  const navigate = useNavigate();
  const back = {
    to: "/project/$projectId/flags/$flagId",
    params: { projectId, flagId: String(flag.id) },
  } as const;
  return (
    <div className="grid gap-6">
      <div>
        <p className="text-sm">
          <Link
            {...back}
            className="font-mono text-muted-foreground underline-offset-4 hover:underline"
          >
            {flag.key}
          </Link>
        </p>
        <h2 className="text-lg font-semibold">Edit feature flag</h2>
      </div>
      <FlagEditor
        key={flag.id}
        projectId={projectId}
        flag={flag}
        groupTypes={groupTypes}
        onSaved={() => navigate(back)}
        cancel={
          <Link {...back} className="text-sm underline underline-offset-4">
            Cancel
          </Link>
        }
      />
    </div>
  );
}
