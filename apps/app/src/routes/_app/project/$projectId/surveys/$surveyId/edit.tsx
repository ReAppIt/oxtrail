import { Link, createFileRoute, useNavigate } from "@tanstack/react-router";

import { SurveyEditor } from "@/components/survey-editor";
import { api } from "@/lib/api";
import { statusOf } from "@/lib/surveys";

export const Route = createFileRoute("/_app/project/$projectId/surveys/$surveyId/edit")({
  head: () => ({ meta: [{ title: "Edit survey · Oxtrail" }] }),
  loader: async ({ params }) => {
    const [survey, counts] = await Promise.all([
      api.survey(params.projectId, params.surveyId),
      api.surveyResponseCounts(params.projectId, [params.surveyId]),
    ]);
    return { survey, responses: counts[survey.id] ?? 0 };
  },
  component: EditSurvey,
});

function EditSurvey() {
  const { survey, responses } = Route.useLoaderData();
  const { projectId } = Route.useParams();
  const navigate = useNavigate();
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
    </div>
  );
}
