import { Button, buttonVariants } from "@oxtrail/ui/components/button";
import { Label } from "@oxtrail/ui/components/label";
import { NativeSelect, NativeSelectOption } from "@oxtrail/ui/components/native-select";
import { Link, createFileRoute, getRouteApi, useNavigate, useRouter } from "@tanstack/react-router";
import { CircleAlert } from "lucide-react";
import { type ReactNode, useState } from "react";

import { QuestionResults, SurveyTotals, openAnswers } from "@/components/survey-results";
import { ApiError, type Survey, api } from "@/lib/api";
import { formatTime } from "@/lib/format";
import { oneOf } from "@/lib/insights";
import { STATUS_NAMES, SURVEY_TYPES, statusOf } from "@/lib/surveys";

const project = getRouteApi("/_app/project/$projectId");

const RESULT_RANGES = [
  ["all", "Since it started"],
  ["-24h", "Last 24 hours"],
  ["-7d", "Last 7 days"],
  ["-30d", "Last 30 days"],
  ["-90d", "Last 90 days"],
] as const;

type ResultRange = (typeof RESULT_RANGES)[number][0];
type SurveySearch = { range?: Exclude<ResultRange, "all"> };

/** A range for the address and the API: none for the default, since the survey started. */
function rangeOf(value: unknown) {
  const range = oneOf(RESULT_RANGES, value, "all");
  return range === "all" ? undefined : range;
}

export const Route = createFileRoute("/_app/project/$projectId/surveys/$surveyId/")({
  head: () => ({ meta: [{ title: "Survey · Oxtrail" }] }),
  validateSearch: (search: Record<string, unknown>): SurveySearch => ({
    range: rangeOf(search.range),
  }),
  loaderDeps: ({ search }) => search,
  loader: async ({ params, deps }) => {
    const since = deps.range;
    const survey = await api.survey(params.projectId, params.surveyId);
    if (!survey.start_date) return { survey, stats: null, answers: {}, responses: 0 };
    const [stats, answers, counts] = await Promise.all([
      api.surveyStats(params.projectId, survey.id, since),
      openAnswers(params.projectId, survey, since),
      api.surveyResponseCounts(params.projectId, [survey.id]),
    ]);
    return { survey, stats, answers, responses: counts[survey.id] ?? 0 };
  },
  component: SurveyPage,
});

const TYPE_NAMES = Object.fromEntries(SURVEY_TYPES);
const numberFormat = new Intl.NumberFormat();

/** When the survey started and ended, as its status reads. */
function since(survey: Survey) {
  switch (statusOf(survey)) {
    case "running":
      return `Running since ${formatTime(survey.start_date ?? "")}`;
    case "stopped":
      return `Ran from ${formatTime(survey.start_date ?? "")} to ${formatTime(survey.end_date ?? "")}`;
    case "archived":
      return "Archived: no app shows it, and it's kept out of the list";
    default:
      return "Draft: no app shows it until you launch it";
  }
}

function SurveyPage() {
  const { survey, stats, answers, responses } = Route.useLoaderData();
  const search = Route.useSearch();
  const { projectId } = Route.useParams();
  const navigate = useNavigate({ from: Route.fullPath });
  const status = statusOf(survey);

  return (
    <article className="grid grid-cols-[minmax(0,1fr)] gap-8">
      <div className="flex flex-wrap items-start justify-between gap-4">
        <div className="min-w-0">
          <p className="text-sm">
            <Link
              to="/project/$projectId/surveys"
              params={{ projectId }}
              className="text-muted-foreground underline-offset-4 hover:underline"
            >
              Surveys
            </Link>
          </p>
          <h2 className="text-lg font-semibold break-words">{survey.name}</h2>
          {survey.description ? (
            <p className="break-words text-muted-foreground">{survey.description}</p>
          ) : null}
          <p className="mt-1 text-sm">
            <span className="font-medium">{STATUS_NAMES[status]}</span> ·{" "}
            {TYPE_NAMES[survey.type] ?? survey.type} · {since(survey)}
          </p>
        </div>
        {status === "archived" ? null : (
          <Link
            to="/project/$projectId/surveys/$surveyId/edit"
            params={{ projectId, surveyId: survey.id }}
            className={buttonVariants({ variant: "outline" })}
          >
            Edit
          </Link>
        )}
      </div>

      <Actions survey={survey} responses={responses} />

      <section aria-labelledby="results-heading" className="grid gap-4">
        <div className="flex flex-wrap items-end justify-between gap-3">
          <h2 id="results-heading" className="text-lg font-semibold">
            Results
          </h2>
          {stats ? (
            <div className="grid gap-1">
              <Label htmlFor="results-range">Date range</Label>
              <NativeSelect
                id="results-range"
                value={search.range ?? "all"}
                onChange={(change) =>
                  void navigate({
                    search: { range: rangeOf(change.target.value) },
                  })
                }
                className="w-44"
              >
                {RESULT_RANGES.map(([value, label]) => (
                  <NativeSelectOption key={value} value={value}>
                    {label}
                  </NativeSelectOption>
                ))}
              </NativeSelect>
            </div>
          ) : null}
        </div>
        {stats ? (
          <>
            <p className="text-sm text-muted-foreground">
              {stats.start_date && stats.end_date
                ? `${formatTime(stats.start_date)} to ${formatTime(stats.end_date)}. `
                : ""}
              A partial response, closed before the end, counts as sent.
            </p>
            <SurveyTotals stats={stats} />
            <QuestionResults
              projectId={projectId}
              survey={survey}
              stats={stats.per_question_stats ?? []}
              answers={answers}
              since={search.range}
            />
          </>
        ) : (
          <p className="text-sm text-muted-foreground">
            Launch the survey to collect responses; they show here.
          </p>
        )}
      </section>
    </article>
  );
}

/** A button that asks once more before `onConfirm`. */
function Confirm({
  label,
  question,
  children,
  onCancel,
}: {
  label: string;
  question: ReactNode;
  children: ReactNode;
  onCancel: () => void;
}) {
  return (
    <div role="group" aria-label={label} className="grid gap-3 rounded-lg border p-4 text-sm">
      <div className="grid gap-1">{question}</div>
      <div className="flex flex-wrap gap-2">
        {children}
        <Button variant="outline" onClick={onCancel}>
          Cancel
        </Button>
      </div>
    </div>
  );
}

/** Launch, stop, resume, archive and delete, as the survey's status allows. */
function Actions({ survey, responses }: { survey: Survey; responses: number }) {
  const { project: current } = project.useLoaderData();
  const { projectId } = Route.useParams();
  const router = useRouter();
  const navigate = useNavigate();
  const [asking, setAsking] = useState<"launch" | "delete" | null>(null);
  const [note, setNote] = useState("");
  const [failure, setFailure] = useState("");
  const status = statusOf(survey);

  async function act(action: () => Promise<unknown>, done: string) {
    setNote("");
    setFailure("");
    try {
      await action();
      setAsking(null);
      await router.invalidate();
      setNote(done);
    } catch (error) {
      setFailure(
        error instanceof ApiError
          ? error.message
          : "Oxtrail can't be reached. Check your connection and try again.",
      );
    }
  }

  const launch = (optIn: boolean) =>
    act(
      async () => {
        if (optIn) await api.updateProject(current.id, { surveys_opt_in: true });
        await api.launchSurvey(projectId, survey.id);
      },
      optIn ? "Surveys are on and the survey is launched." : "Launched.",
    );

  async function remove() {
    setFailure("");
    try {
      await api.deleteSurvey(projectId, survey.id);
      await navigate({ to: "/project/$projectId/surveys", params: { projectId } });
    } catch (error) {
      setFailure(error instanceof ApiError ? error.message : "Not deleted. Try again.");
    }
  }

  return (
    <section aria-label="Survey actions" className="grid gap-3">
      <div className="flex flex-wrap gap-2">
        {status === "draft" ? (
          <Button onClick={() => setAsking("launch")} aria-expanded={asking === "launch"}>
            Launch
          </Button>
        ) : null}
        {status === "running" ? (
          <Button
            variant="outline"
            onClick={() => void act(() => api.stopSurvey(projectId, survey.id), "Stopped.")}
          >
            Stop
          </Button>
        ) : null}
        {status === "stopped" ? (
          <Button
            variant="outline"
            onClick={() =>
              void act(
                () => api.updateSurvey(projectId, survey.id, { end_date: null }),
                "Resumed: it runs again.",
              )
            }
          >
            Resume
          </Button>
        ) : null}
        {status === "archived" ? (
          <Button
            variant="outline"
            onClick={() =>
              void act(
                () => api.updateSurvey(projectId, survey.id, { archived: false }),
                "Unarchived.",
              )
            }
          >
            Unarchive
          </Button>
        ) : (
          <Button
            variant="outline"
            onClick={() =>
              void act(
                async () => {
                  if (status === "running") await api.stopSurvey(projectId, survey.id);
                  await api.updateSurvey(projectId, survey.id, { archived: true });
                },
                status === "running" ? "Stopped and archived." : "Archived.",
              )
            }
          >
            {status === "running" ? "Stop and archive" : "Archive"}
          </Button>
        )}
        <Button
          variant="outline"
          onClick={() => setAsking("delete")}
          aria-expanded={asking === "delete"}
        >
          Delete
        </Button>
      </div>

      {asking === "launch" ? (
        <Confirm
          label="Launch this survey?"
          question={
            <>
              <p className="font-medium">Launch this survey?</p>
              <p>
                Your apps show it to everyone its display conditions match. A launched survey can be
                stopped, but it can't become a draft again.
              </p>
              {current.surveys_opt_in ? null : (
                <p>
                  Surveys are off for this project, so no app will show it until you turn on “Show
                  surveys in your apps”.
                </p>
              )}
            </>
          }
          onCancel={() => setAsking(null)}
        >
          {current.surveys_opt_in ? (
            <Button onClick={() => void launch(false)}>Yes, launch</Button>
          ) : (
            <>
              <Button onClick={() => void launch(true)}>Turn surveys on and launch</Button>
              <Button variant="outline" onClick={() => void launch(false)}>
                Launch only
              </Button>
            </>
          )}
        </Confirm>
      ) : null}

      {asking === "delete" ? (
        <Confirm
          label="Delete this survey?"
          question={
            <>
              <p className="font-medium">Delete this survey?</p>
              <p>
                {responses === 0
                  ? "It has no responses yet."
                  : `Its ${numberFormat.format(responses)} ${responses === 1 ? "response is" : "responses are"} deleted with it: its results can't be shown again.`}{" "}
                The events stay in Events. This can't be undone.
              </p>
            </>
          }
          onCancel={() => setAsking(null)}
        >
          <Button variant="destructive" onClick={() => void remove()}>
            Yes, delete the survey and its responses
          </Button>
        </Confirm>
      ) : null}

      {failure ? (
        <p role="alert" className="flex items-center gap-1 text-sm text-destructive">
          <CircleAlert aria-hidden className="size-4 shrink-0" />
          {failure}
        </p>
      ) : null}
      <p role="status" className="text-sm text-muted-foreground">
        {note}
      </p>
    </section>
  );
}
