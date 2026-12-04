import { Link, createFileRoute, useNavigate } from "@tanstack/react-router";

import { SurveyEditor } from "@/components/survey-editor";

export const Route = createFileRoute("/_app/project/$projectId/surveys/new")({
  head: () => ({ meta: [{ title: "New survey · Oxtrail" }] }),
  component: NewSurvey,
});

function NewSurvey() {
  const { projectId } = Route.useParams();
  const navigate = useNavigate();
  return (
    <div className="grid gap-6">
      <div>
        <p className="text-sm">
          <Link
            to="/project/$projectId/surveys"
            params={{ projectId }}
            className="text-muted-foreground underline-offset-4 hover:underline"
          >
            Surveys
          </Link>
        </p>
        <h2 className="text-lg font-semibold">New survey</h2>
        <p className="text-sm text-muted-foreground">
          It's saved as a draft: no app shows it until you launch it.
        </p>
      </div>
      <SurveyEditor
        projectId={projectId}
        onSaved={(survey) =>
          navigate({
            to: "/project/$projectId/surveys/$surveyId",
            params: { projectId, surveyId: survey.id },
          })
        }
        cancel={
          <Link
            to="/project/$projectId/surveys"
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
