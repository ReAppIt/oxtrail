import { Button } from "@oxtrail/ui/components/button";
import { Link, createFileRoute, useNavigate, useRouter } from "@tanstack/react-router";
import { CircleAlert } from "lucide-react";

import { SurveyEditor } from "@/components/survey-editor";
import { ApiError, api } from "@/lib/api";
import { failureOf, statusOf } from "@/lib/surveys";

export const Route = createFileRoute("/_app/project/$projectId/surveys/$surveyId/edit")({
  head: () => ({ meta: [{ title: "Edit survey · Oxtrail" }] }),
  // The form starts from the survey as saved now: a cached one would show what an earlier save replaced.
  loader: {
    staleReloadMode: "blocking",
    handler: async ({ params }) => {
      const [survey, counts] = await Promise.all([
        api.survey(params.projectId, params.surveyId),
        // Whether it has responses locks its questions; a busy server leaves that unknown.
        api.surveyResponseCounts(params.projectId, [params.surveyId]).catch((error: unknown) => {
          if (error instanceof ApiError && error.status === 429) return null;
          throw error;
        }),
      ]);
      return { survey, responses: counts ? (counts[survey.id] ?? 0) : null };
    },
  },
  preloadStaleTime: 0,
  component: EditSurvey,
});

const busy = failureOf(new ApiError(429, "throttled", "")).message;

function EditSurvey() {
  const { survey, responses } = Route.useLoaderData();
  const { projectId } = Route.useParams();
  const navigate = useNavigate();
  const router = useRouter();
  const back = {
    to: "/project/$projectId/surveys/$surveyId",
    params: { projectId, surveyId: survey.id },
  } as const;
  return (
    <div className="grid gap-6">
      <div>
        <p className="text-sm">
          <Link {...back} className="text-muted-foreground underline-offset-4 hover:underline">
            {survey.name}
          </Link>
        </p>
        <h2 className="text-lg font-semibold">Edit survey</h2>
      </div>
      {responses === null ? (
        <div
          role="alert"
          className="flex flex-wrap items-center gap-3 rounded-lg border border-destructive p-3 text-sm text-destructive"
        >
          <CircleAlert aria-hidden className="size-4 shrink-0" />
          <span className="min-w-0 flex-1">
            Whether this survey has responses, which locks its questions: {busy}
          </span>
          <Button variant="outline" size="sm" onClick={() => void router.invalidate()}>
            Try again
          </Button>
        </div>
      ) : (
        <SurveyEditor
          key={survey.id}
          projectId={projectId}
          survey={survey}
          locks={{ running: statusOf(survey) === "running", answered: responses > 0 }}
          onSaved={() => navigate(back)}
          cancel={
            <Link {...back} className="text-sm underline underline-offset-4">
              Cancel
            </Link>
          }
        />
      )}
    </div>
  );
}
