import { Button } from "@oxtrail/ui/components/button";
import { Link } from "@tanstack/react-router";
import { CircleAlert } from "lucide-react";
import { type Ref, useState } from "react";

import {
  type QuestionStats,
  type Survey,
  type SurveyQuestion,
  type SurveyResponse,
  type SurveyResponsePage,
  type SurveyStats,
  api,
} from "@/lib/api";
import { formatTime } from "@/lib/format";
import {
  LINK_CLICKED,
  answerText,
  failureOf,
  isNps,
  npsSplit,
  listed,
  nextOffset,
  scaleValues,
  typedAnswers,
} from "@/lib/surveys";

const numberFormat = new Intl.NumberFormat();
const decimal = new Intl.NumberFormat(undefined, { maximumFractionDigits: 2 });
const percent = new Intl.NumberFormat(undefined, { style: "percent", maximumFractionDigits: 1 });

/** Answers a question's list shows a page at a time. */
const ANSWERS_PAGE = 5;
/** Responses the list of every response shows a page at a time. */
const RESPONSES_PAGE = 10;
/** Rows a page of a choice question's answers asks for, its typed answers being among them. */
const CHOICE_PAGE = 100;
/** Pages one "Load more" of typed answers reads at most while it finds fewer than a page of them. */
const CHOICE_PAGES = 5;

/** What the results read: the range, and whether archived responses are left out. */
export type ResultScope = { since?: string; hideArchived: boolean };

/** The first pages a survey's results show: each open and open-choice question's, and every response's. */
export type FirstPages = { questions: Record<string, SurveyResponsePage>; all: SurveyResponsePage };

function filtersOf(scope: ResultScope) {
  return { since: scope.since, exclude_archived: scope.hideArchived ? "true" : undefined };
}

/** Whether a question's answers are listed: an open question, or a choice with an open choice. */
function listsAnswers(question: SurveyQuestion) {
  return question.type === "open" || Boolean(question.hasOpenChoice);
}

export async function firstPages(
  project: string,
  survey: Survey,
  scope: ResultScope,
): Promise<FirstPages> {
  const listed = survey.questions.filter((question) => question.id && listsAnswers(question));
  const [all, ...pages] = await Promise.all([
    api.surveyResponses(project, survey.id, {
      ...filtersOf(scope),
      limit: String(RESPONSES_PAGE),
      offset: "0",
    }),
    ...listed.map((question) =>
      api.surveyResponses(project, survey.id, {
        ...filtersOf(scope),
        question_id: question.id as string,
        limit: String(question.type === "open" ? ANSWERS_PAGE : CHOICE_PAGE),
        offset: "0",
      }),
    ),
  ]);
  return {
    all,
    questions: Object.fromEntries(listed.map((question, at) => [question.id as string, pages[at]])),
  };
}

/** Shown, dismissed and sent, each unique and total, and the rates, as the API counts them. */
export function SurveyTotals({ stats }: { stats: SurveyStats }) {
  const shown = stats.stats["survey shown"];
  const dismissed = stats.stats["survey dismissed"];
  const sent = stats.stats["survey sent"];
  const tiles = [
    ["Shown", shown],
    ["Dismissed", dismissed],
    ["Sent", sent],
  ] as const;
  return (
    <div className="grid gap-3">
      <dl className="grid grid-cols-1 gap-3 sm:grid-cols-3">
        {tiles.map(([term, counts]) => (
          <div key={term} className="rounded-lg border p-3">
            <dt className="text-sm text-muted-foreground">{term}</dt>
            <dd>
              <span className="text-2xl font-semibold tabular-nums">
                {numberFormat.format(counts?.unique_persons ?? 0)}
              </span>{" "}
              <span className="text-sm">{counts?.unique_persons === 1 ? "person" : "people"}</span>
            </dd>
            <dd className="text-sm text-muted-foreground tabular-nums">
              {numberFormat.format(counts?.total_count ?? 0)} in all
            </dd>
          </div>
        ))}
      </dl>
      <dl className="grid grid-cols-1 gap-3 sm:grid-cols-2">
        {(
          [
            ["Response rate", stats.rates.unique_users_response_rate, stats.rates.response_rate],
            ["Dismissal rate", stats.rates.unique_users_dismissal_rate, stats.rates.dismissal_rate],
          ] as const
        ).map(([term, unique, total]) => (
          <div key={term} className="rounded-lg border p-3">
            <dt className="text-sm text-muted-foreground">{term}</dt>
            <dd>
              <span className="text-2xl font-semibold tabular-nums">{decimal.format(unique)}%</span>{" "}
              <span className="text-sm">of people</span>
            </dd>
            <dd className="text-sm text-muted-foreground tabular-nums">
              {decimal.format(total)}% of all times shown
            </dd>
          </div>
        ))}
      </dl>
    </div>
  );
}

type Bar = { label: string; count: number };

/** Counts as a table with a bar each; `whole` is what a percentage is of. */
function Bars({ caption, bars, whole }: { caption: string; bars: Bar[]; whole: number }) {
  return (
    <div className="overflow-x-auto" tabIndex={0} role="region" aria-label={caption}>
      <table className="w-full text-sm">
        <caption className="sr-only">{caption}</caption>
        <thead>
          <tr className="border-b text-left">
            <th scope="col" className="py-2 pr-4 font-medium">
              Answer
            </th>
            <th scope="col" className="w-1/2 py-2 pr-4 font-medium">
              <span className="sr-only">Bar</span>
            </th>
            <th scope="col" className="py-2 pr-4 text-right font-medium">
              Count
            </th>
            <th scope="col" className="py-2 pr-4 text-right font-medium">
              Share
            </th>
          </tr>
        </thead>
        <tbody>
          {bars.map((bar) => {
            const share = whole > 0 ? bar.count / whole : 0;
            return (
              <tr key={bar.label} className="border-b last:border-0">
                <th scope="row" className="py-2 pr-4 text-left font-normal">
                  {bar.label}
                </th>
                <td className="py-2 pr-4">
                  <div className="h-3 w-full rounded-[4px] bg-muted" aria-hidden="true">
                    <div
                      className="h-3 rounded-[4px] bg-chart-3"
                      style={{ width: `${Math.min(share, 1) * 100}%` }}
                    />
                  </div>
                </td>
                <td className="py-2 pr-4 text-right tabular-nums">
                  {numberFormat.format(bar.count)}
                </td>
                <td className="py-2 pr-4 text-right tabular-nums">{percent.format(share)}</td>
              </tr>
            );
          })}
        </tbody>
      </table>
    </div>
  );
}

/** The bars a question's answers call for: each value of a rating's scale, each choice. */
function barsOf(question: SurveyQuestion, stats: QuestionStats): Bar[] {
  const counts = stats.distribution;
  const labels =
    question.type === "rating"
      ? scaleValues(question)
      : (question.choices ?? []).slice(0, question.hasOpenChoice ? -1 : undefined);
  const bars = labels.map((label) => ({ label, count: counts[label] ?? 0 }));
  const listed = new Set([...labels, "<other>"]);
  for (const [label, count] of Object.entries(counts)) {
    if (!listed.has(label)) bars.push({ label, count });
  }
  if (counts["<other>"] !== undefined) {
    const open = question.hasOpenChoice ? question.choices?.at(-1) : undefined;
    bars.push({
      label: open ? `${open} (typed answers)` : "Other answers",
      count: counts["<other>"],
    });
  }
  return bars;
}

/** Archived responses by uuid, and how to archive one or bring it back. */
export type Archive = {
  uuids: ReadonlySet<string>;
  toggle: (row: SurveyResponse) => Promise<void>;
};

/** Each question's results, in the survey's order. */
export function QuestionResults({
  projectId,
  survey,
  stats,
  pages,
  scope,
  archive,
}: {
  projectId: string;
  survey: Survey;
  stats: QuestionStats[];
  pages: FirstPages;
  scope: ResultScope;
  archive: Archive;
}) {
  return (
    <div className="grid gap-6">
      {stats.map((result) => {
        const question = survey.questions.find(
          (candidate, index) =>
            candidate.id === result.question_id ||
            (!candidate.id && index === result.question_index),
        ) ?? { type: result.question_type, question: result.question_text };
        const number = result.question_index + 1;
        const heading = `question-${result.question_index}-results`;
        const list = {
          projectId,
          surveyId: survey.id,
          question: { ...question, id: result.question_id },
          number,
          first: pages.questions[result.question_id],
          scope,
          archived: archive.uuids,
        };
        return (
          <section
            key={result.question_id}
            aria-labelledby={heading}
            className="grid gap-3 rounded-lg border p-4"
          >
            <div>
              <h3 id={heading} className="font-medium break-words">
                {number}. {result.question_text}
              </h3>
              {question.type === "link" ? null : (
                <p className="text-sm text-muted-foreground">
                  {numberFormat.format(result.response_count)}{" "}
                  {result.response_count === 1 ? "response" : "responses"}
                  {result.average !== null ? ` · average ${decimal.format(result.average)}` : ""}
                </p>
              )}
            </div>
            {question.type === "open" ? (
              <AnswerList {...list} />
            ) : question.type === "link" ? (
              <LinkClicks clicks={result.distribution[LINK_CLICKED] ?? 0} />
            ) : (
              <>
                {isNps(question) ? <NpsSplit distribution={result.distribution} /> : null}
                <Bars
                  caption={`Answers to question ${number}`}
                  bars={barsOf(question, result)}
                  whole={result.response_count}
                />
                {question.hasOpenChoice ? <TypedAnswerList {...list} /> : null}
              </>
            )}
          </section>
        );
      })}
    </div>
  );
}

/** A link question's one answer: how many responses clicked it. */
function LinkClicks({ clicks }: { clicks: number }) {
  return (
    <p>
      {clicks === 0 ? (
        "No one clicked the link in this range."
      ) : (
        <>
          <span className="text-2xl font-semibold tabular-nums">{numberFormat.format(clicks)}</span>{" "}
          clicked the link
        </>
      )}
    </p>
  );
}

/** Detractors, passives and promoters, each the sum of its scores' counts; no score is computed. */
function NpsSplit({ distribution }: { distribution: Record<string, number> }) {
  const split = npsSplit(distribution);
  return (
    <dl className="grid grid-cols-3 gap-3 text-sm">
      {(
        [
          ["Detractors (0–6)", split.detractors],
          ["Passives (7–8)", split.passives],
          ["Promoters (9–10)", split.promoters],
        ] as const
      ).map(([term, count]) => (
        <div key={term} className="rounded-lg bg-muted p-3">
          <dt className="text-muted-foreground">{term}</dt>
          <dd className="text-lg font-semibold tabular-nums">{numberFormat.format(count)}</dd>
        </div>
      ))}
    </dl>
  );
}

/** Who answered and when: the person's name, else the distinct id searched in Persons. */
function Respondent({
  projectId,
  row,
  archived,
}: {
  projectId: string;
  row: SurveyResponse;
  archived: boolean;
}) {
  return (
    <p className="flex flex-wrap items-center gap-x-1 text-xs text-muted-foreground">
      {row.person ? (
        <Link
          to="/project/$projectId/persons/$personId"
          params={{ projectId, personId: row.person.id }}
          className="break-all underline underline-offset-4"
        >
          {row.person.name}
        </Link>
      ) : (
        <Link
          to="/project/$projectId/persons"
          params={{ projectId }}
          search={{ search: row.distinct_id }}
          className="break-all underline underline-offset-4"
        >
          {row.distinct_id}
        </Link>
      )}
      <span aria-hidden="true">·</span>
      <time dateTime={row.submitted_at}>{formatTime(row.submitted_at)}</time>
      {row.outcome === "completed" ? null : <span>· {row.outcome} before the end</span>}
      {archived ? (
        <span className="rounded-md bg-muted px-1.5 py-0.5 font-medium text-foreground">
          Archived
        </span>
      ) : null}
    </p>
  );
}

type ListProps = {
  projectId: string;
  surveyId: string;
  question: SurveyQuestion & { id: string };
  number: number;
  first?: SurveyResponsePage;
  scope: ResultScope;
  archived: ReadonlySet<string>;
};

/** An open question's answers, newest first, a page at a time. */
function AnswerList({ projectId, surveyId, question, number, first, scope, archived }: ListProps) {
  const [pages, setPages] = useState(first ? [first] : []);
  const [status, setStatus] = useState("");
  const rows = listed(
    pages.flatMap((page) => page.results),
    archived,
    scope.hideArchived,
  );
  const more = pages.at(-1)?.has_more ?? false;

  async function loadMore() {
    setStatus("Loading…");
    try {
      const page = await api.surveyResponses(projectId, surveyId, {
        ...filtersOf(scope),
        question_id: question.id,
        limit: String(ANSWERS_PAGE),
        offset: String(nextOffset(pages, archived, scope.hideArchived)),
      });
      setPages([...pages, page]);
      setStatus(`${page.results.length} more answers shown.`);
    } catch (error) {
      setStatus(failureOf(error).message);
    }
  }

  if (rows.length === 0 && !more) {
    return <p className="text-sm text-muted-foreground">No answers in this range.</p>;
  }
  return (
    <div className="grid gap-3">
      <ol aria-label={`Answers to question ${number}, newest first`} className="grid gap-2">
        {rows.map((row) => {
          const answer = row.answers.find((item) => item.question_id === question.id)?.answer;
          return (
            <li key={row.uuid} className="grid gap-1 border-b pb-2 last:border-0">
              <p className="break-words whitespace-pre-wrap">
                {Array.isArray(answer) ? answer.join(", ") : answer}
              </p>
              <Respondent projectId={projectId} row={row} archived={archived.has(row.uuid)} />
            </li>
          );
        })}
      </ol>
      {more ? (
        <div>
          <Button variant="outline" onClick={() => void loadMore()}>
            Load more<span className="sr-only"> answers to question {number}</span>
          </Button>
        </div>
      ) : null}
      <p role="status" className="text-sm text-muted-foreground">
        {status}
      </p>
    </div>
  );
}

/** What people typed in a choice question's open choice, newest first. */
function TypedAnswerList({
  projectId,
  surveyId,
  question,
  number,
  first,
  scope,
  archived,
}: ListProps) {
  const [read, setRead] = useState(first ? [first] : []);
  const [limit, setLimit] = useState(ANSWERS_PAGE);
  const [status, setStatus] = useState("");
  const all = (pages: SurveyResponsePage[]) =>
    typedAnswers(
      question,
      listed(
        pages.flatMap((page) => page.results),
        archived,
        scope.hideArchived,
      ),
    );
  const typed = all(read);
  const more = typed.length > limit || (read.at(-1)?.has_more ?? false);
  const open = question.choices?.at(-1) ?? "Other";

  async function loadMore() {
    setStatus("Loading…");
    const pages = [...read];
    const wanted = limit + ANSWERS_PAGE;
    try {
      while (
        all(pages).length < wanted &&
        pages.at(-1)?.has_more &&
        pages.length - read.length < CHOICE_PAGES
      ) {
        pages.push(
          await api.surveyResponses(projectId, surveyId, {
            ...filtersOf(scope),
            question_id: question.id,
            limit: String(CHOICE_PAGE),
            offset: String(nextOffset(pages, archived, scope.hideArchived)),
          }),
        );
      }
      setStatus(`${Math.min(all(pages).length, wanted) - limit} more typed answers shown.`);
    } catch (error) {
      setStatus(failureOf(error).message);
    }
    setRead(pages);
    setLimit(wanted);
  }

  return (
    <div className="grid gap-2">
      <h4 className="text-sm font-medium">Typed in “{open}”</h4>
      {typed.length === 0 && !more ? (
        <p className="text-sm text-muted-foreground">No typed answers in this range.</p>
      ) : (
        <ol aria-label={`Typed answers to question ${number}, newest first`} className="grid gap-2">
          {typed.slice(0, limit).map(({ row, text }) => (
            <li key={`${row.uuid}:${text}`} className="grid gap-1 border-b pb-2 last:border-0">
              <p className="break-words whitespace-pre-wrap">{text}</p>
              <Respondent projectId={projectId} row={row} archived={archived.has(row.uuid)} />
            </li>
          ))}
        </ol>
      )}
      {more ? (
        <div>
          <Button variant="outline" onClick={() => void loadMore()}>
            Load more<span className="sr-only"> typed answers to question {number}</span>
          </Button>
        </div>
      ) : null}
      <p role="status" className="text-sm text-muted-foreground">
        {status}
      </p>
    </div>
  );
}

/** Every response, newest first, with its answers and a control to archive it or bring it back. */
export function ResponseList({
  projectId,
  surveyId,
  first,
  scope,
  archive,
  headingRef,
  note,
  failure,
}: {
  projectId: string;
  surveyId: string;
  first: SurveyResponsePage;
  scope: ResultScope;
  archive: Archive;
  headingRef: Ref<HTMLHeadingElement>;
  /** The last archive's outcome, and its refusal in the server's words. */
  note: string;
  failure: string;
}) {
  const [pages, setPages] = useState([first]);
  const [status, setStatus] = useState("");
  const rows = listed(
    pages.flatMap((page) => page.results),
    archive.uuids,
    scope.hideArchived,
  );
  const more = pages.at(-1)?.has_more ?? false;

  async function loadMore() {
    setStatus("Loading…");
    try {
      const page = await api.surveyResponses(projectId, surveyId, {
        ...filtersOf(scope),
        limit: String(RESPONSES_PAGE),
        offset: String(nextOffset(pages, archive.uuids, scope.hideArchived)),
      });
      setPages([...pages, page]);
      setStatus(`${page.results.length} more responses shown.`);
    } catch (error) {
      setStatus(failureOf(error).message);
    }
  }

  return (
    <section aria-labelledby="responses-heading" className="grid gap-3 rounded-lg border p-4">
      <h3 id="responses-heading" ref={headingRef} tabIndex={-1} className="font-medium">
        Responses
      </h3>
      {failure ? (
        <p role="alert" className="flex items-center gap-1 text-sm text-destructive">
          <CircleAlert aria-hidden className="size-4 shrink-0" />
          {failure}
        </p>
      ) : null}
      <p role="status" className="text-sm text-muted-foreground empty:hidden">
        {note}
      </p>
      {rows.length === 0 && !more ? (
        <p className="text-sm text-muted-foreground">No responses in this range.</p>
      ) : (
        <ol aria-label="Responses, newest first" className="grid gap-3">
          {rows.map((row) => {
            const archived = archive.uuids.has(row.uuid);
            const who = row.person?.name ?? row.distinct_id;
            return (
              <li key={row.uuid} className="grid gap-2 border-b pb-3 last:border-0">
                <div className="flex flex-wrap items-start justify-between gap-2">
                  <Respondent projectId={projectId} row={row} archived={archived} />
                  <Button variant="outline" size="sm" onClick={() => void archive.toggle(row)}>
                    {archived ? "Unarchive" : "Archive"}
                    <span className="sr-only"> the response from {who}</span>
                  </Button>
                </div>
                <dl className="grid gap-1 text-sm">
                  {row.answers.map((answer) => (
                    <div
                      key={answer.question_id}
                      className="grid gap-x-3 sm:grid-cols-[minmax(0,1fr)_minmax(0,2fr)]"
                    >
                      <dt className="break-words text-muted-foreground">
                        {answer.question_index + 1}. {answer.question_text}
                      </dt>
                      <dd className="break-words whitespace-pre-wrap">{answerText(answer)}</dd>
                    </div>
                  ))}
                </dl>
              </li>
            );
          })}
        </ol>
      )}
      {more ? (
        <div>
          <Button variant="outline" onClick={() => void loadMore()}>
            Load more<span className="sr-only"> responses</span>
          </Button>
        </div>
      ) : null}
      <p role="status" className="text-sm text-muted-foreground">
        {status}
      </p>
    </section>
  );
}
