import type { SurveyQuestionLabel } from "@/lib/api";

const ANSWER = "$survey_response_";
/** How long a project's labels are taken as current before a name without one asks again. */
const FRESH_MS = 30_000;

let known: { project: string; at: number; labels: Map<string, string> } = {
  project: "",
  at: 0,
  labels: new Map(),
};
const listeners = new Set<() => void>();

/** Replaces the labels with `project`'s, by question id. */
export function rememberQuestionLabels(
  project: string,
  entries: readonly SurveyQuestionLabel[],
  now = Date.now(),
) {
  known = {
    project,
    at: now,
    labels: new Map(
      entries.map((entry) => [
        entry.question_id,
        `${entry.question_text} (survey: ${entry.survey_name})`,
      ]),
    ),
  };
  for (const listener of listeners) listener();
}

/** A property's name as people read it: a survey answer by its question and survey, else the name. */
export function propertyName(name: string) {
  return name.startsWith(ANSWER) ? (known.labels.get(name.slice(ANSWER.length)) ?? name) : name;
}

export function namesSurveyAnswers(names: readonly string[]) {
  return names.some((name) => name.startsWith(ANSWER));
}

/** Whether `names` hold a survey answer that `project`'s labels, unless loaded in the last 30 s, may name. */
export function wantsQuestionLabels(project: string, names: readonly string[], now = Date.now()) {
  if (known.project === project && now - known.at < FRESH_MS) return false;
  return names.some(
    (name) => name.startsWith(ANSWER) && (known.project !== project || propertyName(name) === name),
  );
}

/** For `useSyncExternalStore`: the labels object changes whenever they are replaced. */
export function subscribeToLabels(listener: () => void) {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

export function labelsVersion() {
  return known;
}
