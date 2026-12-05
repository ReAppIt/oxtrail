import {
  ApiError,
  type QuestionType,
  type Survey,
  type SurveyConditions,
  type SurveyQuestion,
  type SurveyResponse,
  type SurveyType,
} from "@/lib/api";

export const SURVEY_TYPES = [
  ["popover", "Popover"],
  ["widget", "Feedback button (widget)"],
  ["api", "API: your app draws it"],
] as const satisfies readonly (readonly [SurveyType, string])[];

export const QUESTION_TYPES = [
  ["open", "Open text"],
  ["rating", "Rating"],
  ["single_choice", "Single choice"],
  ["multiple_choice", "Multiple choice"],
  ["link", "Link or announcement"],
] as const satisfies readonly (readonly [QuestionType, string])[];

/** The scales each rating display allows, as the server checks them. */
export const SCALES = {
  number: [
    [2, "1 to 2"],
    [3, "1 to 3"],
    [5, "1 to 5"],
    [7, "1 to 7"],
    [10, "0 to 10 (Net Promoter Score)"],
  ],
  emoji: [
    [3, "3 emoji"],
    [5, "5 emoji"],
  ],
} as const;

/** posthog-js's URL match types, in the words of PostHog's operators. */
export const MATCH_TYPES = [
  ["icontains", "contains"],
  ["not_icontains", "doesn't contain"],
  ["exact", "is exactly"],
  ["is_not", "is not"],
  ["regex", "matches regex"],
  ["not_regex", "doesn't match regex"],
] as const;

/** The device types posthog-js reports, offered as choices. */
export const DEVICE_TYPES = ["Desktop", "Mobile", "Tablet"] as const;

export type SurveyStatus = "draft" | "running" | "stopped" | "archived";

export const STATUS_NAMES: Record<SurveyStatus, string> = {
  draft: "Draft",
  running: "Running",
  stopped: "Stopped",
  archived: "Archived",
};

/** As the server reads it: running from its start date until it has an end date. */
export function statusOf(survey: Pick<Survey, "archived" | "start_date" | "end_date">) {
  if (survey.archived) return "archived";
  if (!survey.start_date) return "draft";
  return survey.end_date ? "stopped" : "running";
}

/** A question in the editor; `key` stays with it while it moves. */
export type QuestionDraft = { key: number; question: SurveyQuestion };

/** The editor's fields as typed; `bodyOf` turns them into a request. */
export type SurveyForm = {
  name: string;
  description: string;
  type: SurveyType;
  /** The tab a widget survey opens from. */
  widgetLabel: string;
  questions: QuestionDraft[];
  url: string;
  urlMatchType: string;
  deviceTypes: string[];
  waitDays: string;
  /** Event names, one a line. */
  events: string;
  repeatedActivation: boolean;
  responsesLimit: string;
  partial: boolean;
};

let nextKey = 0;

export function draftOf(question: SurveyQuestion): QuestionDraft {
  nextKey += 1;
  return { key: nextKey, question };
}

/** A new question of `type` with the fields the SDKs need to show it. */
export function newQuestion(type: QuestionType): SurveyQuestion {
  switch (type) {
    case "rating":
      return {
        type,
        question: "",
        display: "number",
        scale: 5,
        lowerBoundLabel: "Unlikely",
        upperBoundLabel: "Very likely",
      };
    case "single_choice":
    case "multiple_choice":
      return { type, question: "", choices: ["", ""] };
    case "link":
      return { type, question: "", link: "" };
    default:
      return { type, question: "" };
  }
}

const COMMON_FIELDS = ["id", "question", "description", "descriptionContentType", "optional"];

/** `question` as a `type` question: what both types share stays, the rest starts anew. */
export function retype(question: SurveyQuestion, type: QuestionType): SurveyQuestion {
  if (question.type === type) return question;
  const kept = Object.fromEntries(
    Object.entries(question).filter(([field]) => COMMON_FIELDS.includes(field)),
  );
  const { question: _, ...fresh } = newQuestion(type);
  return { ...fresh, ...kept, type, question: question.question };
}

export function formOf(survey?: Survey): SurveyForm {
  const conditions = survey?.conditions ?? {};
  return {
    name: survey?.name ?? "",
    description: survey?.description ?? "",
    type: survey?.type ?? "popover",
    widgetLabel: stringOf(survey?.appearance?.widgetLabel) ?? "Feedback",
    questions: (survey?.questions ?? [newQuestion("open")]).map(draftOf),
    url: conditions.url ?? "",
    urlMatchType: conditions.urlMatchType ?? "icontains",
    deviceTypes: conditions.deviceTypes ?? [],
    waitDays: textOf(conditions.seenSurveyWaitPeriodInDays),
    events: (conditions.events?.values ?? []).map((event) => event.name).join("\n"),
    repeatedActivation: conditions.events?.repeatedActivation ?? false,
    responsesLimit: textOf(survey?.responses_limit),
    partial: survey?.enable_partial_responses ?? false,
  };
}

function stringOf(value: unknown) {
  return typeof value === "string" ? value : undefined;
}

function textOf(value: number | null | undefined) {
  return value === null || value === undefined ? "" : String(value);
}

/** A typed number as a number; anything else as typed, for the server to refuse in its words. */
export function numberOrText(text: string): number | string | null {
  const trimmed = text.trim();
  if (trimmed === "") return null;
  const number = Number(trimmed);
  return Number.isFinite(number) ? number : trimmed;
}

/** The form's conditions over `base`, whose keys the form doesn't edit stay; null when none are left. */
export function conditionsOf(
  form: SurveyForm,
  base: SurveyConditions | null = null,
): SurveyConditions | null {
  const conditions: SurveyConditions = { ...base };
  const url = form.url.trim();
  if (url) {
    conditions.url = url;
    conditions.urlMatchType = form.urlMatchType;
  } else {
    delete conditions.url;
    delete conditions.urlMatchType;
  }
  if (form.deviceTypes.length > 0) {
    conditions.deviceTypes = form.deviceTypes;
  } else {
    delete conditions.deviceTypes;
    delete conditions.deviceTypesMatchType;
  }
  const wait = numberOrText(form.waitDays);
  if (wait === null) delete conditions.seenSurveyWaitPeriodInDays;
  else conditions.seenSurveyWaitPeriodInDays = wait as number;
  const names = [
    ...new Set(
      form.events
        .split("\n")
        .map((name) => name.trim())
        .filter(Boolean),
    ),
  ];
  if (names.length > 0) {
    const stored = base?.events?.values ?? [];
    conditions.events = {
      ...base?.events,
      values: names.map((name) => stored.find((event) => event.name === name) ?? { name }),
      repeatedActivation: form.repeatedActivation,
    };
  } else {
    delete conditions.events;
  }
  return Object.keys(conditions).length > 0 ? conditions : null;
}

/** Every field the editor sets, as a create request sends them. */
export function bodyOf(form: SurveyForm, base?: Survey): Record<string, unknown> {
  return {
    name: form.name,
    description: form.description,
    type: form.type,
    questions: form.questions.map((draft) => draft.question),
    conditions: conditionsOf(form, base?.conditions),
    responses_limit: numberOrText(form.responsesLimit),
    enable_partial_responses: form.partial,
    // posthog-js draws a widget only as a tab or on a selector; a widget without either shows nowhere.
    ...(form.type === "widget"
      ? {
          appearance: {
            ...base?.appearance,
            widgetType: base?.appearance?.widgetType ?? "tab",
            widgetLabel: form.widgetLabel,
          },
        }
      : {}),
  };
}

/** Only the fields `form` changed in `survey`: a running survey refuses its locked fields even unchanged. */
export function changesOf(form: SurveyForm, survey: Survey): Record<string, unknown> {
  const before = bodyOf(formOf(survey), survey);
  const after = bodyOf(form, survey);
  return Object.fromEntries(
    Object.entries(after).filter(([field, value]) => !same(value, before[field])),
  );
}

/** Deep equality of JSON values; key order doesn't count. */
export function same(a: unknown, b: unknown): boolean {
  if (a === b) return true;
  if (typeof a !== "object" || typeof b !== "object" || a === null || b === null) return false;
  if (Array.isArray(a) !== Array.isArray(b)) return false;
  const keys = new Set([...Object.keys(a), ...Object.keys(b)]);
  return [...keys].every((key) =>
    same((a as Record<string, unknown>)[key], (b as Record<string, unknown>)[key]),
  );
}

/**
 * Re-points branching after questions moved: `from[i]` is where question `i` was.
 * A rule that pointed at a removed question goes, as PostHog's editor drops it.
 */
export function rebranch(questions: QuestionDraft[], from: number[]): QuestionDraft[] {
  const to = (old: number) => {
    const at = from.indexOf(old);
    return at < 0 ? null : at;
  };
  return questions.map((draft) => {
    const branching = draft.question.branching;
    if (!branching) return draft;
    if (branching.type === "specific_question" && typeof branching.index === "number") {
      const index = to(branching.index);
      if (index === branching.index) return draft;
      const { branching: _, ...rest } = draft.question;
      return {
        ...draft,
        question: index === null ? rest : { ...rest, branching: { ...branching, index } },
      };
    }
    if (branching.type === "response_based" && branching.responseValues) {
      const entries = Object.entries(branching.responseValues);
      const moved = entries.flatMap(([response, target]): [string, number | string][] => {
        if (typeof target !== "number") return [[response, target]];
        const index = to(target);
        return index === null ? [] : [[response, index]];
      });
      if (same(Object.fromEntries(moved), branching.responseValues)) return draft;
      const { branching: _, ...rest } = draft.question;
      return {
        ...draft,
        question:
          moved.length === 0 && entries.length > 0
            ? rest
            : { ...rest, branching: { ...branching, responseValues: Object.fromEntries(moved) } },
      };
    }
    return draft;
  });
}

/** `questions` with the one at `from` moved to `to`, branching kept pointing at the same questions. */
export function moveQuestion(questions: QuestionDraft[], from: number, to: number) {
  if (to < 0 || to >= questions.length || from === to) return questions;
  const order = questions.map((_, index) => index);
  const [moved] = order.splice(from, 1);
  order.splice(to, 0, moved);
  return rebranch(
    order.map((index) => questions[index]),
    order,
  );
}

export function removeQuestion(questions: QuestionDraft[], index: number) {
  const order = questions.map((_, at) => at).filter((at) => at !== index);
  return rebranch(
    order.map((at) => questions[at]),
    order,
  );
}

/** A refusal's place in the editor: the field its `attr` names, a question by its number. */
export type ErrorPlace =
  | { field: "name" | "description" | "type" | "responses_limit" | "enable_partial_responses" }
  | { field: "questions"; question?: number }
  | { field: "conditions"; condition?: "url" | "deviceTypes" | "wait" | "events" }
  | { field: "form" };

const CONDITION_FIELDS = [
  ["urlMatchType", "url"],
  ["url", "url"],
  ["deviceTypes", "deviceTypes"],
  ["seenSurveyWaitPeriodInDays", "wait"],
  ["events", "events"],
] as const;

export function placeOf(attr: string | undefined, message: string): ErrorPlace {
  const question = /^questions\.(\d+)\b/.exec(attr ?? "")?.[1];
  if (question !== undefined) return { field: "questions", question: Number(question) };
  const condition = /^conditions\.(\w+)/.exec(attr ?? "")?.[1];
  if (condition !== undefined) {
    return {
      field: "conditions",
      condition: CONDITION_FIELDS.find(([name]) => name === condition)?.[1],
    };
  }
  switch (attr) {
    case "name":
    case "description":
    case "type":
    case "responses_limit":
    case "enable_partial_responses":
      return { field: attr };
    case "questions": {
      const number = /^Question (\d+)\b/.exec(message)?.[1];
      return { field: "questions", question: number ? Number(number) - 1 : undefined };
    }
    case "conditions":
      return {
        field: "conditions",
        condition: CONDITION_FIELDS.find(([prefix]) => message.startsWith(prefix))?.[1],
      };
    default:
      return { field: "form" };
  }
}

/** Promoters (9–10), passives (7–8) and detractors (0–6) of a 0 to 10 rating, as PostHog splits them. */
export function npsSplit(distribution: Record<string, number>) {
  const split = { detractors: 0, passives: 0, promoters: 0 };
  for (const [value, count] of Object.entries(distribution)) {
    const score = Number(value);
    if (!Number.isInteger(score) || score < 0 || score > 10) continue;
    if (score >= 9) split.promoters += count;
    else if (score >= 7) split.passives += count;
    else split.detractors += count;
  }
  return split;
}

/** The values a rating question offers: 0 to 10 for NPS, else 1 to its scale. */
export function scaleValues(question: Pick<SurveyQuestion, "scale" | "display">) {
  const scale = question.scale ?? 5;
  const first = scale === 10 ? 0 : 1;
  return Array.from({ length: scale - first + 1 }, (_, index) => String(first + index));
}

export function isNps(question: SurveyQuestion) {
  return (
    question.type === "rating" &&
    question.display === "number" &&
    question.scale === 10 &&
    question.isNpsQuestion !== false
  );
}

/** The value posthog-js sends for a link question's click. */
export const LINK_CLICKED = "link clicked";

/** An answer as a response row shows it: a list joined, a link's click in words. */
export function answerText(
  answer: Pick<SurveyResponse["answers"][number], "answer" | "question_type">,
) {
  if (Array.isArray(answer.answer)) return answer.answer.join(", ");
  return answer.question_type === "link" && answer.answer === LINK_CLICKED
    ? "Clicked the link"
    : answer.answer;
}

/** Each typed answer to a choice question's open choice in `rows`: what isn't one of its fixed choices. */
export function typedAnswers<R extends Pick<SurveyResponse, "answers">>(
  question: Pick<SurveyQuestion, "id" | "choices" | "hasOpenChoice">,
  rows: R[],
): { row: R; text: string }[] {
  if (!question.hasOpenChoice) return [];
  const fixed = new Set((question.choices ?? []).slice(0, -1));
  return rows.flatMap((row) => {
    const answer = row.answers.find((item) => item.question_id === question.id)?.answer;
    const items = Array.isArray(answer) ? answer : answer === undefined ? [] : [answer];
    return items
      .filter((item) => item.trim() !== "" && !fixed.has(item))
      .map((text) => ({ row, text }));
  });
}

/** The rows a list shows: with archived ones hidden, one archived since it loaded goes too. */
export function listed<R extends { uuid: string }>(
  rows: readonly R[],
  archived: ReadonlySet<string>,
  hideArchived: boolean,
) {
  return hideArchived ? rows.filter((row) => !archived.has(row.uuid)) : [...rows];
}

/** The next page's offset: the rows the list shows, as a page may stop before its limit. */
export function nextOffset(
  pages: readonly { results: readonly { uuid: string }[] }[],
  archived: ReadonlySet<string>,
  hideArchived: boolean,
) {
  return listed(
    pages.flatMap((page) => page.results),
    archived,
    hideArchived,
  ).length;
}

/** A results request's failure in words: busy for a 429, the server's sentence for a refusal. */
export function failureOf(error: unknown): { busy: boolean; message: string } {
  if (error instanceof ApiError && error.status === 429) {
    return {
      busy: true,
      message: "Oxtrail is busy answering other requests, so this can't be read now. Try again.",
    };
  }
  return {
    busy: false,
    message:
      error instanceof ApiError
        ? error.message
        : "Oxtrail can't be reached. Check your connection and try again.",
  };
}
