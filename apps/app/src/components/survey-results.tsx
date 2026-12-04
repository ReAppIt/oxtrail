import { Button } from "@oxtrail/ui/components/button";
import { Link } from "@tanstack/react-router";
import { useState } from "react";

import {
  type QuestionStats,
  type Survey,
  type SurveyQuestion,
  type SurveyResponsePage,
  type SurveyStats,
  api,
} from "@/lib/api";
import { formatTime } from "@/lib/format";
import { isNps, npsSplit, scaleValues } from "@/lib/surveys";

const numberFormat = new Intl.NumberFormat();
const decimal = new Intl.NumberFormat(undefined, { maximumFractionDigits: 2 });
const percent = new Intl.NumberFormat(undefined, { style: "percent", maximumFractionDigits: 1 });

/** Answers to the open questions a page shows first, by question id. */
export type OpenAnswers = Record<string, SurveyResponsePage>;

/** The first page of each open question's answers; `since` is the results' range. */
export async function openAnswers(project: string, survey: Survey, since?: string) {
  const open = survey.questions.filter((question) => question.type === "open" && question.id);
  const pages = await Promise.all(
    open.map((question) =>
      api.surveyResponses(project, survey.id, {
        question_id: question.id as string,
        since,
        limit: String(ANSWERS_PAGE),
        offset: "0",
      }),
    ),
  );
  return Object.fromEntries(open.map((question, at) => [question.id as string, pages[at]]));
}

const ANSWERS_PAGE = 20;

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
              <span className="sr-only">Share</span>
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

/** Each answerable question's results, in the survey's order. */
export function QuestionResults({
  projectId,
  survey,
  stats,
  answers,
  since,
}: {
  projectId: string;
  survey: Survey;
  stats: QuestionStats[];
  answers: OpenAnswers;
  since?: string;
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
        return (
          <section
            key={result.question_id}
            aria-labelledby={heading}
            className="grid gap-3 rounded-lg border p-4"
          >
            <div>
              <h3 id={heading} className="font-medium">
                {number}. {result.question_text}
              </h3>
              <p className="text-sm text-muted-foreground">
                {numberFormat.format(result.response_count)}{" "}
                {result.response_count === 1 ? "response" : "responses"}
                {result.average !== null ? ` · average ${decimal.format(result.average)}` : ""}
              </p>
            </div>
            {question.type === "open" ? (
              <AnswerList
                key={`${result.question_id}:${since ?? ""}`}
                projectId={projectId}
                surveyId={survey.id}
                questionId={result.question_id}
                number={number}
                first={answers[result.question_id]}
                since={since}
              />
            ) : (
              <>
                {isNps(question) ? <NpsSplit distribution={result.distribution} /> : null}
                <Bars
                  caption={`Answers to question ${number}`}
                  bars={barsOf(question, result)}
                  whole={result.response_count}
                />
              </>
            )}
          </section>
        );
      })}
    </div>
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

/** An open question's answers, newest first, a page at a time. */
function AnswerList({
  projectId,
  surveyId,
  questionId,
  number,
  first,
  since,
}: {
  projectId: string;
  surveyId: string;
  questionId: string;
  number: number;
  first?: SurveyResponsePage;
  since?: string;
}) {
  const [pages, setPages] = useState(first ? [first] : []);
  const [status, setStatus] = useState("");
  const rows = pages.flatMap((page) => page.results);
  const more = pages.at(-1)?.has_more ?? false;

  async function loadMore() {
    setStatus("Loading…");
    try {
      const page = await api.surveyResponses(projectId, surveyId, {
        question_id: questionId,
        since,
        limit: String(ANSWERS_PAGE),
        offset: String(rows.length),
      });
      setPages([...pages, page]);
      setStatus(`${page.results.length} more answers shown.`);
    } catch (error) {
      setStatus(error instanceof Error ? error.message : "Not loaded. Try again.");
    }
  }

  if (rows.length === 0) {
    return <p className="text-sm text-muted-foreground">No answers in this range.</p>;
  }
  return (
    <div className="grid gap-3">
      <ol aria-label={`Answers to question ${number}, newest first`} className="grid gap-2">
        {rows.map((row) => {
          const answer = row.answers.find((item) => item.question_id === questionId)?.answer;
          return (
            <li key={row.uuid} className="grid gap-1 border-b pb-2 last:border-0">
              <p className="break-words whitespace-pre-wrap">
                {Array.isArray(answer) ? answer.join(", ") : answer}
              </p>
              <p className="text-xs text-muted-foreground">
                <Link
                  to="/project/$projectId/persons"
                  params={{ projectId }}
                  search={{ search: row.distinct_id }}
                  className="underline underline-offset-4"
                >
                  {row.distinct_id}
                </Link>{" "}
                · <time dateTime={row.submitted_at}>{formatTime(row.submitted_at)}</time>
                {row.outcome === "completed" ? "" : ` · ${row.outcome} before the end`}
              </p>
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
