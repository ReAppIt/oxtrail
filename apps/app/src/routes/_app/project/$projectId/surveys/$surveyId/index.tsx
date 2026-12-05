import { Button, buttonVariants } from "@oxtrail/ui/components/button";
import { Label } from "@oxtrail/ui/components/label";
import { NativeSelect, NativeSelectOption } from "@oxtrail/ui/components/native-select";
import { Switch } from "@oxtrail/ui/components/switch";
import { Link, createFileRoute, getRouteApi, useNavigate, useRouter } from "@tanstack/react-router";
import { CircleAlert } from "lucide-react";
import { type ReactNode, useRef, useState } from "react";

import {
  type Archive,
  type ResultScope,
  QuestionResults,
  ResponseList,
  SurveyTotals,
  firstPages,
} from "@/components/survey-results";
import { ApiError, type Survey, type SurveyResponse, api } from "@/lib/api";
import { formatTime } from "@/lib/format";
import { oneOf } from "@/lib/insights";
import { STATUS_NAMES, SURVEY_TYPES, failureOf, statusOf } from "@/lib/surveys";

const project = getRouteApi("/_app/project/$projectId");

const RESULT_RANGES = [
  ["all", "Since it started"],
  ["-24h", "Last 24 hours"],
  ["-7d", "Last 7 days"],
  ["-30d", "Last 30 days"],
  ["-90d", "Last 90 days"],
] as const;

type ResultRange = (typeof RESULT_RANGES)[number][0];
type SurveySearch = { range?: Exclude<ResultRange, "all">; archived?: "hidden" };

/** A range for the address and the API: none for the default, since the survey started. */
function rangeOf(value: unknown) {
  const range = oneOf(RESULT_RANGES, value, "all");
  return range === "all" ? undefined : range;
}

async function resultsOf(projectId: string, survey: Survey, scope: ResultScope) {
  try {
    const [stats, pages, archived] = await Promise.all([
      api.surveyStats(projectId, survey.id, {
        date_from: scope.since,
        exclude_archived: scope.hideArchived ? "true" : undefined,
      }),
      firstPages(projectId, survey, scope),
      api.archivedSurveyResponses(projectId, survey.id),
    ]);
    return { stats, pages, archived, failure: null };
  } catch (error) {
    if (!(error instanceof ApiError) || ![400, 429].includes(error.status)) throw error;
    return { stats: null, pages: null, archived: [], failure: failureOf(error) };
  }
}

export const Route = createFileRoute("/_app/project/$projectId/surveys/$surveyId/")({
  head: () => ({ meta: [{ title: "Survey · Oxtrail" }] }),
  validateSearch: (search: Record<string, unknown>): SurveySearch => ({
    range: rangeOf(search.range),
    archived: search.archived === "hidden" ? "hidden" : undefined,
  }),
  loaderDeps: ({ search }) => search,
  loader: async ({ params, deps }) => {
    const survey = await api.survey(params.projectId, params.surveyId);
    // The delete confirmation's count; null when it can't be read now.
    const responses = api.surveyResponseCounts(params.projectId, [survey.id]).then(
      (counts) => counts[survey.id] ?? 0,
      () => null,
    );
    const scope = { since: deps.range, hideArchived: deps.archived === "hidden" };
    const results = survey.start_date ? await resultsOf(params.projectId, survey, scope) : null;
    return { survey, results, responses: await responses };
  },
  component: SurveyPage,
});

const TYPE_NAMES = Object.fromEntries(SURVEY_TYPES);
const numberFormat = new Intl.NumberFormat();

/** When the survey started and ended, as its status reads. */
function since(survey: Survey) {
  switch (statusOf(survey)) {
    case "running":
      return `since ${formatTime(survey.start_date ?? "")}`;
    case "stopped":
      return `ran from ${formatTime(survey.start_date ?? "")} to ${formatTime(survey.end_date ?? "")}`;
    case "archived":
      return "no app shows it, and it's kept out of the list";
    default:
      return "no app shows it until you launch it";
  }
}

function SurveyPage() {
  const { survey, results, responses } = Route.useLoaderData();
  const search = Route.useSearch();
  const { projectId } = Route.useParams();
  const navigate = useNavigate({ from: Route.fullPath });
  const router = useRouter();
  const status = statusOf(survey);
  const scope = { since: search.range, hideArchived: search.archived === "hidden" };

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
          {results ? (
            <div className="flex flex-wrap items-end gap-4">
              <Label className="h-8">
                <Switch
                  checked={scope.hideArchived}
                  onCheckedChange={(checked) =>
                    void navigate({
                      search: (previous) => ({
                        ...previous,
                        archived: checked ? "hidden" : undefined,
                      }),
                    })
                  }
                />
                Hide archived responses
              </Label>
              <div className="grid gap-1">
                <Label htmlFor="results-range">Date range</Label>
                <NativeSelect
                  id="results-range"
                  value={search.range ?? "all"}
                  onChange={(change) =>
                    void navigate({
                      search: (previous) => ({ ...previous, range: rangeOf(change.target.value) }),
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
            </div>
          ) : null}
        </div>
        {results === null ? (
          <p className="text-sm text-muted-foreground">
            Launch the survey to collect responses; they show here.
          </p>
        ) : results.failure ? (
          <div
            role="alert"
            className="flex flex-wrap items-center gap-3 rounded-lg border border-destructive p-3 text-sm text-destructive"
          >
            <CircleAlert aria-hidden className="size-4 shrink-0" />
            <span className="min-w-0 flex-1">{results.failure.message}</span>
            {results.failure.busy ? (
              <Button variant="outline" size="sm" onClick={() => void router.invalidate()}>
                Try again
              </Button>
            ) : null}
          </div>
        ) : (
          <Results
            key={`${search.range ?? ""}:${scope.hideArchived}`}
            survey={survey}
            results={results}
            scope={scope}
          />
        )}
      </section>
    </article>
  );
}

/** Totals, each question's results and every response, with the archive kept here for all of them. */
function Results({
  survey,
  results,
  scope,
}: {
  survey: Survey;
  results: Awaited<ReturnType<typeof resultsOf>>;
  scope: ResultScope;
}) {
  const { projectId } = Route.useParams();
  const router = useRouter();
  const heading = useRef<HTMLHeadingElement>(null);
  const [uuids, setUuids] = useState<ReadonlySet<string>>(() => new Set(results.archived));
  const [note, setNote] = useState("");
  const [failure, setFailure] = useState("");
  if (!results.stats || !results.pages) return null;

  async function toggle(row: SurveyResponse) {
    const archiving = !uuids.has(row.uuid);
    const who = row.person?.name ?? row.distinct_id;
    setNote("");
    setFailure("");
    try {
      await api.archiveSurveyResponse(projectId, survey.id, row.uuid, archiving);
    } catch (error) {
      setFailure(failureOf(error).message);
      return;
    }
    const next = new Set(uuids);
    if (archiving) next.add(row.uuid);
    else next.delete(row.uuid);
    setUuids(next);
    if (archiving && scope.hideArchived) {
      heading.current?.focus();
      await router.invalidate();
      setNote(`The response from ${who} is archived; the results leave it out.`);
    } else {
      setNote(
        archiving
          ? `The response from ${who} is archived.`
          : `The response from ${who} is no longer archived.`,
      );
    }
  }

  const archive: Archive = { uuids, toggle };
  return (
    <>
      <p className="text-sm text-muted-foreground">
        {results.stats.start_date && results.stats.end_date
          ? `${formatTime(results.stats.start_date)} to ${formatTime(results.stats.end_date)}. `
          : ""}
        A partial response, closed before the end, counts as sent.
        {scope.hideArchived
          ? " Archived responses are left out of the totals and the lists; the counts by question still include them."
          : ""}
      </p>
      <SurveyTotals stats={results.stats} />
      <QuestionResults
        projectId={projectId}
        survey={survey}
        stats={results.stats.per_question_stats ?? []}
        pages={results.pages}
        scope={scope}
        archive={archive}
      />
      <ResponseList
        projectId={projectId}
        surveyId={survey.id}
        first={results.pages.all}
        scope={scope}
        archive={archive}
        headingRef={heading}
        note={note}
        failure={failure}
      />
    </>
  );
}

/** A button that asks once more before `onConfirm`. */
function Confirm({
  label,
  question,
  children,
  failure,
  onCancel,
}: {
  label: string;
  question: ReactNode;
  children: ReactNode;
  /** Shown under the buttons, where the person who pressed one looks. */
  failure?: ReactNode;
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
      {failure}
    </div>
  );
}

function Failure({ id, children }: { id?: string; children: ReactNode }) {
  return (
    <p id={id} role="alert" className="flex items-center gap-1 text-sm text-destructive">
      <CircleAlert aria-hidden className="size-4 shrink-0" />
      {children}
    </p>
  );
}

/** Launch, stop, resume, archive and delete, as the survey's status allows. */
function Actions({ survey, responses }: { survey: Survey; responses: number | null }) {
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
      setFailure(failureOf(error).message);
      // A step that went through before the failure, such as turning surveys on, shows.
      await router.invalidate();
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
      setFailure(failureOf(error).message);
    }
  }

  const launchFailure = asking === "launch" && failure ? "launch-failure" : undefined;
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
          failure={launchFailure ? <Failure id={launchFailure}>{failure}</Failure> : null}
          onCancel={() => {
            setAsking(null);
            setFailure("");
          }}
        >
          {current.surveys_opt_in ? (
            <Button onClick={() => void launch(false)} aria-describedby={launchFailure}>
              Yes, launch
            </Button>
          ) : (
            <>
              <Button onClick={() => void launch(true)} aria-describedby={launchFailure}>
                Turn surveys on and launch
              </Button>
              <Button
                variant="outline"
                onClick={() => void launch(false)}
                aria-describedby={launchFailure}
              >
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
                {responses === null
                  ? "Its responses are deleted with it: its results can't be shown again."
                  : responses === 0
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

      {failure && !launchFailure ? <Failure>{failure}</Failure> : null}
      <p role="status" className="text-sm text-muted-foreground">
        {note}
      </p>
    </section>
  );
}
