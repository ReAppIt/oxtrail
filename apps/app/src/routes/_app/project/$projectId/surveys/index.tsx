import { Button, buttonVariants } from "@oxtrail/ui/components/button";
import {
  Empty,
  EmptyContent,
  EmptyDescription,
  EmptyHeader,
  EmptyTitle,
} from "@oxtrail/ui/components/empty";
import { Input } from "@oxtrail/ui/components/input";
import { Label } from "@oxtrail/ui/components/label";
import { NativeSelect, NativeSelectOption } from "@oxtrail/ui/components/native-select";
import { Link, createFileRoute, useNavigate, useRouter } from "@tanstack/react-router";
import { CircleAlert } from "lucide-react";
import { type FormEvent, useState } from "react";

import { ApiError, type CountedPage, type Survey, api } from "@/lib/api";
import { formatTime } from "@/lib/format";
import { oneOf } from "@/lib/insights";
import { STATUS_NAMES, SURVEY_TYPES, failureOf, statusOf } from "@/lib/surveys";

const STATUSES = [
  ["all", "All but archived"],
  ["draft", "Draft"],
  ["running", "Running"],
  ["stopped", "Stopped"],
  ["archived", "Archived"],
] as const;

type ListStatus = (typeof STATUSES)[number][0];
type SurveysSearch = { status?: Exclude<ListStatus, "all">; search?: string };

/** The list's filters as the API takes them; "stopped" is its `complete`. */
function filtersOf({ status = "all", search }: { status?: ListStatus; search?: string }) {
  return {
    archived: status === "archived" ? "true" : "false",
    status:
      status === "stopped"
        ? "complete"
        : status === "draft" || status === "running"
          ? status
          : undefined,
    search,
  };
}

/** A status for the address: none for the default. */
function shown(status: ListStatus) {
  return status === "all" ? undefined : status;
}

/** The page with its surveys' response counts; a count that can't be read now leaves `failure`. */
async function withCounts(
  project: string,
  page: CountedPage<Survey>,
): Promise<{
  page: CountedPage<Survey>;
  counts: Record<string, number> | null;
  failure: string | null;
}> {
  const ids = page.results.map((survey) => survey.id);
  try {
    const counts = ids.length > 0 ? await api.surveyResponseCounts(project, ids) : {};
    return { page, counts, failure: null };
  } catch (error) {
    if (!(error instanceof ApiError) || error.status !== 429) throw error;
    return { page, counts: null, failure: failureOf(error).message };
  }
}

export const Route = createFileRoute("/_app/project/$projectId/surveys/")({
  head: () => ({ meta: [{ title: "Surveys · Oxtrail" }] }),
  validateSearch: (search: Record<string, unknown>): SurveysSearch => ({
    status: shown(oneOf(STATUSES, search.status, "all")),
    search: typeof search.search === "string" && search.search ? search.search : undefined,
  }),
  loaderDeps: ({ search }) => search,
  loader: async ({ params, deps }) => {
    const first = await withCounts(
      params.projectId,
      await api.surveys(params.projectId, { ...filtersOf(deps), limit: "100" }),
    );
    // An empty default list may hide archived surveys: say so rather than "no surveys yet".
    const unfiltered = deps.status === undefined && deps.search === undefined;
    const archived =
      unfiltered && first.page.count === 0
        ? (await api.surveys(params.projectId, { archived: "true", limit: "1" })).count
        : 0;
    return { ...first, archived };
  },
  component: Surveys,
});

const TYPE_NAMES = Object.fromEntries(SURVEY_TYPES);
const numberFormat = new Intl.NumberFormat();

function Surveys() {
  const first = Route.useLoaderData();
  const search = Route.useSearch();
  const { projectId } = Route.useParams();
  const navigate = useNavigate({ from: Route.fullPath });

  function find(form: FormEvent<HTMLFormElement>) {
    form.preventDefault();
    const value = new FormData(form.currentTarget).get("search");
    void navigate({
      search: (previous: SurveysSearch) => ({
        ...previous,
        search: typeof value === "string" && value.trim() ? value.trim() : undefined,
      }),
    });
  }

  const filtered = search.status !== undefined || search.search !== undefined;
  return (
    <div className="grid gap-6">
      <div className="flex flex-wrap items-end justify-between gap-3">
        <div className="flex flex-wrap items-end gap-3">
          <div className="grid gap-1">
            <Label htmlFor="survey-status">Status</Label>
            <NativeSelect
              id="survey-status"
              value={search.status ?? "all"}
              onChange={(change) =>
                void navigate({
                  search: (previous: SurveysSearch) => ({
                    ...previous,
                    status: shown(oneOf(STATUSES, change.target.value, "all")),
                  }),
                })
              }
              className="w-44"
            >
              {STATUSES.map(([value, label]) => (
                <NativeSelectOption key={value} value={value}>
                  {label}
                </NativeSelectOption>
              ))}
            </NativeSelect>
          </div>
          <form className="flex flex-wrap items-end gap-2" onSubmit={find} role="search">
            <div className="grid gap-1">
              <Label htmlFor="survey-search">Name or description</Label>
              <Input
                id="survey-search"
                name="search"
                type="search"
                defaultValue={search.search}
                className="w-64"
              />
            </div>
            <Button type="submit" variant="outline">
              Search
            </Button>
          </form>
        </div>
        <Link
          to="/project/$projectId/surveys/new"
          params={{ projectId }}
          className={buttonVariants()}
        >
          New survey
        </Link>
      </div>

      {first.page.results.length === 0 ? (
        filtered ? (
          <p className="text-sm text-muted-foreground">No surveys match these filters.</p>
        ) : (
          <Empty className="border">
            <EmptyHeader>
              <EmptyTitle>
                {first.archived > 0 ? "Only archived surveys" : "No surveys yet"}
              </EmptyTitle>
              <EmptyDescription>
                {first.archived > 0
                  ? `This project's ${numberFormat.format(first.archived)} ${first.archived === 1 ? "survey is" : "surveys are"} archived; the Archived status lists them.`
                  : "A survey asks the people in your apps a few questions. PostHog's SDKs show it once it runs and send the answers here."}
              </EmptyDescription>
            </EmptyHeader>
            <EmptyContent>
              <Link
                to="/project/$projectId/surveys/new"
                params={{ projectId }}
                className={buttonVariants({ variant: "outline" })}
              >
                Create a survey
              </Link>
            </EmptyContent>
          </Empty>
        )
      ) : (
        <SurveyTable key={JSON.stringify(search)} first={first} />
      )}
    </div>
  );
}

function SurveyTable({ first }: { first: Awaited<ReturnType<typeof withCounts>> }) {
  const { projectId } = Route.useParams();
  const router = useRouter();
  const [shown, setShown] = useState(first);
  const [status, setStatus] = useState("");

  async function showMore() {
    if (!shown.page.next) return;
    setStatus("Loading…");
    try {
      const more = await withCounts(projectId, await api.nextCounted<Survey>(shown.page.next));
      setShown({
        page: { ...more.page, results: [...shown.page.results, ...more.page.results] },
        counts: shown.counts && more.counts ? { ...shown.counts, ...more.counts } : null,
        failure: more.failure ?? shown.failure,
      });
      setStatus(`${more.page.results.length} more surveys shown.`);
    } catch (error) {
      setStatus(failureOf(error).message);
    }
  }

  return (
    <div className="grid gap-3">
      {shown.failure ? (
        <div
          role="alert"
          className="flex flex-wrap items-center gap-3 rounded-lg border border-destructive p-3 text-sm text-destructive"
        >
          <CircleAlert aria-hidden className="size-4 shrink-0" />
          <span className="min-w-0 flex-1">Response counts: {shown.failure}</span>
          <Button variant="outline" size="sm" onClick={() => void router.invalidate()}>
            Try again
          </Button>
        </div>
      ) : null}
      <div className="overflow-x-auto">
        <table className="w-full text-sm">
          <caption className="sr-only">Surveys, newest first</caption>
          <thead>
            <tr className="border-b text-left">
              <th scope="col" className="py-2 pr-4 font-medium">
                Name
              </th>
              <th scope="col" className="py-2 pr-4 font-medium">
                Type
              </th>
              <th scope="col" className="py-2 pr-4 font-medium">
                Status
              </th>
              <th scope="col" className="py-2 pr-4 text-right font-medium">
                Responses
              </th>
              <th scope="col" className="py-2 pr-4 font-medium">
                Created
              </th>
            </tr>
          </thead>
          <tbody>
            {shown.page.results.map((survey) => (
              <tr key={survey.id} className="border-b align-top last:border-0">
                <th scope="row" className="max-w-md py-2 pr-4 text-left font-normal">
                  <Link
                    to="/project/$projectId/surveys/$surveyId"
                    params={{ projectId, surveyId: survey.id }}
                    className="font-medium underline underline-offset-4"
                  >
                    {survey.name}
                  </Link>
                  {survey.description ? (
                    <p className="truncate text-muted-foreground">{survey.description}</p>
                  ) : null}
                </th>
                <td className="py-2 pr-4">{TYPE_NAMES[survey.type] ?? survey.type}</td>
                <td className="py-2 pr-4">{STATUS_NAMES[statusOf(survey)]}</td>
                <td className="py-2 pr-4 text-right tabular-nums">
                  {shown.counts ? numberFormat.format(shown.counts[survey.id] ?? 0) : "–"}
                </td>
                <td className="py-2 pr-4 whitespace-nowrap">{formatTime(survey.created_at)}</td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
      <p className="text-sm text-muted-foreground">
        {numberFormat.format(shown.page.results.length)} of {numberFormat.format(shown.page.count)}{" "}
        surveys
      </p>
      {shown.page.next ? (
        <div>
          <Button variant="outline" onClick={() => void showMore()}>
            Show more
          </Button>
        </div>
      ) : null}
      <p role="status" className="text-sm text-muted-foreground">
        {status}
      </p>
    </div>
  );
}
