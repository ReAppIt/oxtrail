import { Button } from "@oxtrail/ui/components/button";
import { Checkbox } from "@oxtrail/ui/components/checkbox";
import { Input } from "@oxtrail/ui/components/input";
import { Label } from "@oxtrail/ui/components/label";
import { NativeSelect, NativeSelectOption } from "@oxtrail/ui/components/native-select";
import { Textarea } from "@oxtrail/ui/components/textarea";
import { CircleAlert, Lock } from "lucide-react";
import { type FormEvent, type ReactNode, useEffect, useRef, useState } from "react";
import { flushSync } from "react-dom";

import { ApiError, type QuestionType, type Survey, type SurveyQuestion, api } from "@/lib/api";
import {
  DEVICE_TYPES,
  type ErrorPlace,
  MATCH_TYPES,
  QUESTION_TYPES,
  SCALES,
  SURVEY_TYPES,
  type SurveyForm,
  bodyOf,
  changesOf,
  draftOf,
  formOf,
  moveQuestion,
  newQuestion,
  placeOf,
  removeQuestion,
  retype,
} from "@/lib/surveys";

/** What the server keeps as it is: a running survey's display, an answered survey's questions. */
export type Locks = { running: boolean; answered: boolean };

type Described = { "aria-describedby"?: string; "aria-invalid"?: true };

/** A label, then its hint and error, which describe the control `children` draws. */
function Labelled({
  id,
  label,
  hint,
  error,
  children,
}: {
  id: string;
  label: ReactNode;
  hint?: ReactNode;
  error?: string;
  children: (described: Described) => ReactNode;
}) {
  const ids = [hint ? `${id}-hint` : "", error ? `${id}-error` : ""].filter(Boolean).join(" ");
  return (
    <div className="grid content-start gap-1">
      <Label htmlFor={id}>{label}</Label>
      {hint ? (
        <p id={`${id}-hint`} className="text-xs text-muted-foreground">
          {hint}
        </p>
      ) : null}
      <FieldError id={`${id}-error`} message={error} />
      {children({
        "aria-describedby": ids || undefined,
        "aria-invalid": error ? true : undefined,
      })}
    </div>
  );
}

function FieldError({ id, message }: { id: string; message?: string }) {
  if (!message) return null;
  return (
    <p id={id} className="flex items-center gap-1 text-xs text-destructive">
      <CircleAlert aria-hidden className="size-3.5 shrink-0" />
      {message}
    </p>
  );
}

function LockNote({ id, children }: { id: string; children: ReactNode }) {
  return (
    <p id={id} className="flex items-start gap-2 rounded-lg border bg-muted p-3 text-sm">
      <Lock aria-hidden className="mt-0.5 size-4 shrink-0 text-muted-foreground" />
      <span>{children}</span>
    </p>
  );
}

/** Creates a survey, or changes one; the server's refusal is shown by the field it names. */
export function SurveyEditor({
  projectId,
  survey,
  locks = { running: false, answered: false },
  onSaved,
  cancel,
}: {
  projectId: string;
  survey?: Survey;
  locks?: Locks;
  onSaved: (survey: Survey) => Promise<void>;
  cancel: ReactNode;
}) {
  const [form, setForm] = useState(() => formOf(survey));
  const [pending, setPending] = useState(false);
  const [failure, setFailure] = useState<{ message: string; place: ErrorPlace; attempt: number }>();
  const [moved, setMoved] = useState("");
  const summary = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (failure) summary.current?.focus();
  }, [failure]);

  const displayLocked = locks.running;
  const questionsLocked = locks.running || locks.answered;

  function set<K extends keyof SurveyForm>(field: K, value: SurveyForm[K]) {
    setForm((previous) => ({ ...previous, [field]: value }));
  }

  function setQuestion(index: number, change: (question: SurveyQuestion) => SurveyQuestion) {
    setForm((previous) => ({
      ...previous,
      questions: previous.questions.map((draft, at) =>
        at === index ? { ...draft, question: change(draft.question) } : draft,
      ),
    }));
  }

  function move(index: number, to: number, direction: "up" | "down") {
    const key = form.questions[index]?.key;
    flushSync(() => set("questions", moveQuestion(form.questions, index, to)));
    setMoved(`Question ${index + 1} moved to position ${to + 1} of ${form.questions.length}.`);
    const other = direction === "up" ? "down" : "up";
    const button = document.getElementById(`question-${key}-${direction}`) as HTMLButtonElement;
    (button?.disabled ? document.getElementById(`question-${key}-${other}`) : button)?.focus();
  }

  function remove(index: number) {
    const next = form.questions[index + 1] ?? form.questions[index - 1];
    flushSync(() => set("questions", removeQuestion(form.questions, index)));
    setMoved(`Question ${index + 1} removed.`);
    document.getElementById(next ? `question-${next.key}-remove` : "add-question")?.focus();
  }

  function add() {
    const draft = draftOf(newQuestion("open"));
    flushSync(() => set("questions", [...form.questions, draft]));
    document.getElementById(`question-${draft.key}-text`)?.focus();
  }

  async function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (pending) return;
    setPending(true);
    try {
      const saved = survey
        ? await api.updateSurvey(projectId, survey.id, changesOf(form, survey))
        : await api.createSurvey(projectId, bodyOf(form));
      setFailure(undefined);
      await onSaved(saved);
    } catch (error) {
      const message =
        error instanceof ApiError
          ? error.message
          : "Oxtrail can't be reached. Check your connection and try again.";
      const place: ErrorPlace =
        error instanceof ApiError ? placeOf(error.attr, error.message) : { field: "form" };
      setFailure((previous) => ({ message, place, attempt: (previous?.attempt ?? 0) + 1 }));
    } finally {
      setPending(false);
    }
  }

  const place = failure?.place;
  const errorOf = (field: ErrorPlace["field"]) =>
    place?.field === field ? failure?.message : undefined;
  const questionError =
    place?.field === "questions" && place.question === undefined ? failure?.message : undefined;
  const conditionError = (condition?: "url" | "deviceTypes" | "wait" | "events") =>
    place?.field === "conditions" && place.condition === condition ? failure?.message : undefined;

  return (
    <form className="grid max-w-3xl grid-cols-[minmax(0,1fr)] gap-8" onSubmit={submit} noValidate>
      {failure ? (
        <div
          ref={summary}
          role="alert"
          tabIndex={-1}
          className="flex items-start gap-2 rounded-lg border border-destructive/40 bg-destructive/5 p-3 text-sm outline-none focus-visible:ring-1 focus-visible:ring-ring"
        >
          <CircleAlert aria-hidden className="mt-0.5 size-4 shrink-0 text-destructive" />
          <span>{failure.message}</span>
        </div>
      ) : null}

      <section aria-labelledby="survey-heading" className="grid gap-4">
        <h2 id="survey-heading" className="text-lg font-semibold">
          Survey
        </h2>
        <Labelled id="survey-name" label="Name" error={errorOf("name")}>
          {(described) => (
            <Input
              id="survey-name"
              value={form.name}
              onChange={(change) => set("name", change.target.value)}
              autoComplete="off"
              {...described}
            />
          )}
        </Labelled>
        <Labelled
          id="survey-description"
          label="Description"
          hint="For your team: the apps don't show it."
          error={errorOf("description")}
        >
          {(described) => (
            <Textarea
              id="survey-description"
              value={form.description}
              onChange={(change) => set("description", change.target.value)}
              rows={2}
              {...described}
            />
          )}
        </Labelled>
        {displayLocked ? (
          <LockNote id="display-lock">
            This survey is running, so what your apps show stays as it is: its type, questions,
            display conditions and partial responses can't change until you stop it. Its name,
            description and responses limit can.
          </LockNote>
        ) : null}
        <div className="flex flex-wrap items-start gap-4">
          <Labelled
            id="survey-type"
            label="Type"
            hint="A popover opens by itself; a feedback button opens it from a tab."
            error={errorOf("type")}
          >
            {(described) => (
              <NativeSelect
                id="survey-type"
                value={form.type}
                disabled={displayLocked}
                onChange={(change) =>
                  set(
                    "type",
                    SURVEY_TYPES.find(([value]) => value === change.target.value)?.[0] ?? "popover",
                  )
                }
                className="w-64"
                {...described}
              >
                {SURVEY_TYPES.map(([value, label]) => (
                  <NativeSelectOption key={value} value={value}>
                    {label}
                  </NativeSelectOption>
                ))}
              </NativeSelect>
            )}
          </Labelled>
          {form.type === "widget" ? (
            <Labelled id="widget-label" label="Tab label">
              {(described) => (
                <Input
                  id="widget-label"
                  value={form.widgetLabel}
                  onChange={(change) => set("widgetLabel", change.target.value)}
                  className="w-48"
                  {...described}
                />
              )}
            </Labelled>
          ) : null}
        </div>
      </section>

      <section aria-labelledby="questions-heading" className="grid gap-4">
        <h2 id="questions-heading" className="text-lg font-semibold">
          Questions
        </h2>
        {questionsLocked && !displayLocked ? (
          <LockNote id="questions-lock">
            This survey has responses, so its questions stay as they are: their answers are kept by
            question. Create a new survey to ask other questions.
          </LockNote>
        ) : null}
        <FieldError id="questions-error" message={questionError} />
        <ol className="grid gap-4" aria-describedby={questionError ? "questions-error" : undefined}>
          {form.questions.map((draft, index) => (
            <QuestionCard
              key={draft.key}
              draftKey={draft.key}
              question={draft.question}
              index={index}
              count={form.questions.length}
              locked={questionsLocked}
              error={
                place?.field === "questions" && place.question === index
                  ? failure?.message
                  : undefined
              }
              onChange={(change) => setQuestion(index, change)}
              onMove={(to, direction) => move(index, to, direction)}
              onRemove={() => remove(index)}
            />
          ))}
        </ol>
        <div>
          <Button id="add-question" variant="outline" disabled={questionsLocked} onClick={add}>
            Add question
          </Button>
        </div>
        <p role="status" className="sr-only">
          {moved}
        </p>
      </section>

      <section aria-labelledby="conditions-heading" className="grid gap-4">
        <div>
          <h2 id="conditions-heading" className="text-lg font-semibold">
            Display conditions
          </h2>
          <p className="mt-1 text-sm text-muted-foreground">
            The SDKs show a running survey to everyone these match; with none, to everyone. The
            mobile SDKs never show a survey with a URL condition.
          </p>
        </div>
        <FieldError id="conditions-error" message={conditionError()} />
        <div className="flex flex-wrap items-start gap-3">
          <Labelled id="url-match" label="Page URL">
            {(described) => (
              <NativeSelect
                id="url-match"
                value={form.urlMatchType}
                disabled={displayLocked}
                onChange={(change) => set("urlMatchType", change.target.value)}
                className="w-48"
                {...described}
              >
                {MATCH_TYPES.map(([value, label]) => (
                  <NativeSelectOption key={value} value={value}>
                    {label}
                  </NativeSelectOption>
                ))}
              </NativeSelect>
            )}
          </Labelled>
          <div className="min-w-64 flex-1">
            <Labelled id="url" label="URL" error={conditionError("url")}>
              {(described) => (
                <Input
                  id="url"
                  value={form.url}
                  placeholder="Empty: every page"
                  disabled={displayLocked}
                  onChange={(change) => set("url", change.target.value)}
                  {...described}
                />
              )}
            </Labelled>
          </div>
        </div>
        <DeviceTypes
          chosen={form.deviceTypes}
          locked={displayLocked}
          error={conditionError("deviceTypes")}
          onChange={(types) => set("deviceTypes", types)}
        />
        <Labelled
          id="wait-days"
          label="Wait period in days"
          hint="Skip people who saw any survey in this many days, on this device. Empty: no wait."
          error={conditionError("wait")}
        >
          {(described) => (
            <Input
              id="wait-days"
              inputMode="numeric"
              value={form.waitDays}
              disabled={displayLocked}
              onChange={(change) => set("waitDays", change.target.value)}
              className="w-32"
              {...described}
            />
          )}
        </Labelled>
        <Labelled
          id="events"
          label="Show after these events"
          hint="One event name a line. Empty: show it without waiting for an event."
          error={conditionError("events")}
        >
          {(described) => (
            <Textarea
              id="events"
              value={form.events}
              rows={2}
              disabled={displayLocked}
              onChange={(change) => set("events", change.target.value)}
              className="font-mono"
              {...described}
            />
          )}
        </Labelled>
        <div className="flex items-center gap-2">
          <Checkbox
            id="repeated-activation"
            checked={form.repeatedActivation}
            disabled={displayLocked}
            onCheckedChange={(checked) => set("repeatedActivation", checked)}
          />
          <Label htmlFor="repeated-activation">
            Show it each time one of these events happens, not only the first time
          </Label>
        </div>
      </section>

      <section aria-labelledby="responses-heading" className="grid gap-4">
        <h2 id="responses-heading" className="text-lg font-semibold">
          Responses
        </h2>
        <Labelled
          id="responses-limit"
          label="Stop after this many responses"
          hint="Empty: no limit. Oxtrail stops the survey once it has this many."
          error={errorOf("responses_limit")}
        >
          {(described) => (
            <Input
              id="responses-limit"
              inputMode="numeric"
              value={form.responsesLimit}
              onChange={(change) => set("responsesLimit", change.target.value)}
              className="w-32"
              {...described}
            />
          )}
        </Labelled>
        <div className="grid gap-1">
          <div className="flex items-center gap-2">
            <Checkbox
              id="partial-responses"
              checked={form.partial}
              disabled={displayLocked}
              aria-describedby="partial-responses-hint"
              onCheckedChange={(checked) => set("partial", checked)}
            />
            <Label htmlFor="partial-responses">Keep partial responses</Label>
          </div>
          <p id="partial-responses-hint" className="text-xs text-muted-foreground">
            Each answer is sent as it's given, so a survey closed halfway still counts as a
            response.
          </p>
          <FieldError id="partial-error" message={errorOf("enable_partial_responses")} />
        </div>
      </section>

      <div className="flex flex-wrap items-center gap-3">
        <Button type="submit" aria-disabled={pending}>
          {pending ? "Saving…" : survey ? "Save changes" : "Create survey"}
        </Button>
        {cancel}
      </div>
    </form>
  );
}

function DeviceTypes({
  chosen,
  locked,
  error,
  onChange,
}: {
  chosen: string[];
  locked: boolean;
  error?: string;
  onChange: (types: string[]) => void;
}) {
  const offered = [...new Set([...DEVICE_TYPES, ...chosen])];
  return (
    <div
      role="group"
      aria-labelledby="device-types-label"
      aria-describedby={["device-types-hint", error ? "device-types-error" : ""].join(" ").trim()}
      className="grid gap-2"
    >
      <p id="device-types-label" className="text-sm font-medium">
        Device types
      </p>
      <p id="device-types-hint" className="text-xs text-muted-foreground">
        None checked: every device.
      </p>
      <FieldError id="device-types-error" message={error} />
      <div className="flex flex-wrap gap-4">
        {offered.map((type) => (
          <div key={type} className="flex items-center gap-2">
            <Checkbox
              id={`device-${type}`}
              checked={chosen.includes(type)}
              disabled={locked}
              onCheckedChange={(checked) =>
                onChange(checked ? [...chosen, type] : chosen.filter((other) => other !== type))
              }
            />
            <Label htmlFor={`device-${type}`}>{type}</Label>
          </div>
        ))}
      </div>
    </div>
  );
}

const QUESTION_NAMES: Record<string, string> = Object.fromEntries(QUESTION_TYPES);

/** " of question N", for screen readers: every question repeats the same visible labels. */
function Of({ number }: { number: number }) {
  return <span className="sr-only"> of question {number}</span>;
}

/** One question's fields, with its move and remove buttons. */
function QuestionCard({
  draftKey,
  question,
  index,
  count,
  locked,
  error,
  onChange,
  onMove,
  onRemove,
}: {
  draftKey: number;
  question: SurveyQuestion;
  index: number;
  count: number;
  locked: boolean;
  error?: string;
  onChange: (change: (question: SurveyQuestion) => SurveyQuestion) => void;
  onMove: (to: number, direction: "up" | "down") => void;
  onRemove: () => void;
}) {
  const id = (field: string) => `question-${draftKey}-${field}`;
  const number = index + 1;
  const edit = (change: Partial<SurveyQuestion>) =>
    onChange((previous) => ({ ...previous, ...change }));
  return (
    <li className="rounded-lg border p-4">
      <div
        role="group"
        aria-labelledby={id("title")}
        aria-describedby={error ? id("error") : undefined}
        className="grid gap-4"
      >
        <div className="flex flex-wrap items-center justify-between gap-2">
          <h3 id={id("title")} className="font-medium">
            Question {number}
            <span className="font-normal text-muted-foreground">
              {" "}
              · {QUESTION_NAMES[question.type] ?? question.type}
            </span>
          </h3>
          <div className="flex flex-wrap gap-2">
            <Button
              id={id("up")}
              variant="outline"
              size="sm"
              disabled={locked || index === 0}
              onClick={() => onMove(index - 1, "up")}
            >
              Move up<span className="sr-only"> question {number}</span>
            </Button>
            <Button
              id={id("down")}
              variant="outline"
              size="sm"
              disabled={locked || index === count - 1}
              onClick={() => onMove(index + 1, "down")}
            >
              Move down<span className="sr-only"> question {number}</span>
            </Button>
            <Button
              id={id("remove")}
              variant="outline"
              size="sm"
              disabled={locked || count === 1}
              onClick={onRemove}
            >
              Remove<span className="sr-only"> question {number}</span>
            </Button>
          </div>
        </div>
        <FieldError id={id("error")} message={error} />
        <div className="flex flex-wrap items-start gap-3">
          <Labelled
            id={id("type")}
            label={
              <>
                Type
                <Of number={number} />
              </>
            }
          >
            {(described) => (
              <NativeSelect
                id={id("type")}
                value={question.type}
                disabled={locked}
                onChange={(change) =>
                  onChange((previous) => retype(previous, change.target.value as QuestionType))
                }
                className="w-52"
                {...described}
              >
                {QUESTION_TYPES.map(([value, label]) => (
                  <NativeSelectOption key={value} value={value}>
                    {label}
                  </NativeSelectOption>
                ))}
              </NativeSelect>
            )}
          </Labelled>
          <div className="min-w-64 flex-1">
            <Labelled
              id={id("text")}
              label={
                <>
                  Question<span className="sr-only"> {number}</span>
                </>
              }
            >
              {(described) => (
                <Input
                  id={id("text")}
                  value={question.question}
                  disabled={locked}
                  onChange={(change) => edit({ question: change.target.value })}
                  {...described}
                />
              )}
            </Labelled>
          </div>
        </div>
        <Labelled
          id={id("description")}
          label={
            <>
              Description
              <Of number={number} />
            </>
          }
        >
          {(described) => (
            <Input
              id={id("description")}
              value={question.description ?? ""}
              placeholder="Optional"
              disabled={locked}
              onChange={(change) => edit({ description: change.target.value })}
              {...described}
            />
          )}
        </Labelled>
        {question.type === "rating" ? (
          <RatingFields question={question} id={id} number={number} locked={locked} edit={edit} />
        ) : null}
        {question.type === "single_choice" || question.type === "multiple_choice" ? (
          <ChoiceFields question={question} id={id} number={number} locked={locked} edit={edit} />
        ) : null}
        {question.type === "link" ? (
          <div className="flex flex-wrap items-start gap-3">
            <div className="min-w-64 flex-1">
              <Labelled
                id={id("link")}
                label={
                  <>
                    Link
                    <Of number={number} />
                  </>
                }
                hint="An https:// or mailto: address."
              >
                {(described) => (
                  <Input
                    id={id("link")}
                    value={question.link ?? ""}
                    disabled={locked}
                    onChange={(change) => edit({ link: change.target.value })}
                    {...described}
                  />
                )}
              </Labelled>
            </div>
            <Labelled
              id={id("button")}
              label={
                <>
                  Button text
                  <Of number={number} />
                </>
              }
            >
              {(described) => (
                <Input
                  id={id("button")}
                  value={question.buttonText ?? ""}
                  placeholder="Submit"
                  disabled={locked}
                  onChange={(change) => edit({ buttonText: change.target.value })}
                  className="w-48"
                  {...described}
                />
              )}
            </Labelled>
          </div>
        ) : null}
        <div className="flex items-center gap-2">
          <Checkbox
            id={id("optional")}
            checked={question.optional ?? false}
            disabled={locked}
            onCheckedChange={(checked) => edit({ optional: checked })}
          />
          <Label htmlFor={id("optional")}>
            Optional
            <Of number={number} />
          </Label>
        </div>
      </div>
    </li>
  );
}

type FieldsProps = {
  question: SurveyQuestion;
  id: (field: string) => string;
  number: number;
  locked: boolean;
  edit: (change: Partial<SurveyQuestion>) => void;
};

function RatingFields({ question, id, number, locked, edit }: FieldsProps) {
  const display = question.display === "emoji" ? "emoji" : "number";
  const scales: readonly (readonly [number, string])[] = SCALES[display];
  return (
    <div className="flex flex-wrap items-start gap-3">
      <Labelled
        id={id("display")}
        label={
          <>
            Shown as
            <Of number={number} />
          </>
        }
      >
        {(described) => (
          <NativeSelect
            id={id("display")}
            value={display}
            disabled={locked}
            onChange={(change) => {
              const next = change.target.value === "emoji" ? "emoji" : "number";
              const allowed: readonly (readonly [number, string])[] = SCALES[next];
              edit({
                display: next,
                scale: allowed.some(([scale]) => scale === question.scale)
                  ? question.scale
                  : allowed[allowed.length - 1][0],
              });
            }}
            className="w-36"
            {...described}
          >
            <NativeSelectOption value="number">Numbers</NativeSelectOption>
            <NativeSelectOption value="emoji">Emoji</NativeSelectOption>
          </NativeSelect>
        )}
      </Labelled>
      <Labelled
        id={id("scale")}
        label={
          <>
            Scale
            <Of number={number} />
          </>
        }
      >
        {(described) => (
          <NativeSelect
            id={id("scale")}
            value={String(question.scale ?? "")}
            disabled={locked}
            onChange={(change) => edit({ scale: Number(change.target.value) })}
            className="w-64"
            {...described}
          >
            {scales.some(([scale]) => scale === question.scale) ? null : (
              <NativeSelectOption value={String(question.scale ?? "")}>
                {question.scale ?? "None"}
              </NativeSelectOption>
            )}
            {scales.map(([scale, label]) => (
              <NativeSelectOption key={scale} value={String(scale)}>
                {label}
              </NativeSelectOption>
            ))}
          </NativeSelect>
        )}
      </Labelled>
      <Labelled
        id={id("lower")}
        label={
          <>
            Low end label
            <Of number={number} />
          </>
        }
      >
        {(described) => (
          <Input
            id={id("lower")}
            value={question.lowerBoundLabel ?? ""}
            disabled={locked}
            onChange={(change) => edit({ lowerBoundLabel: change.target.value })}
            className="w-44"
            {...described}
          />
        )}
      </Labelled>
      <Labelled
        id={id("upper")}
        label={
          <>
            High end label
            <Of number={number} />
          </>
        }
      >
        {(described) => (
          <Input
            id={id("upper")}
            value={question.upperBoundLabel ?? ""}
            disabled={locked}
            onChange={(change) => edit({ upperBoundLabel: change.target.value })}
            className="w-44"
            {...described}
          />
        )}
      </Labelled>
    </div>
  );
}

function ChoiceFields({ question, id, number, locked, edit }: FieldsProps) {
  const choices = question.choices ?? [];
  const open = question.hasOpenChoice ?? false;

  function setChoices(next: string[], focus?: number) {
    flushSync(() => edit({ choices: next }));
    if (focus !== undefined) document.getElementById(id(`choice-${focus}`))?.focus();
  }

  return (
    <div className="grid gap-3">
      <ol className="grid gap-2" aria-label={`Choices of question ${number}`}>
        {choices.map((choice, at) => {
          const typed = open && at === choices.length - 1;
          return (
            <li key={at} className="flex flex-wrap items-end gap-2">
              <div className="min-w-56 flex-1">
                <Labelled
                  id={id(`choice-${at}`)}
                  label={
                    <>
                      Choice {at + 1}
                      <Of number={number} />
                      {typed ? " (people type their own answer)" : ""}
                    </>
                  }
                >
                  {(described) => (
                    <Input
                      id={id(`choice-${at}`)}
                      value={choice}
                      disabled={locked}
                      onChange={(change) =>
                        edit({
                          choices: choices.map((other, index) =>
                            index === at ? change.target.value : other,
                          ),
                        })
                      }
                      {...described}
                    />
                  )}
                </Labelled>
              </div>
              <Button
                variant="outline"
                disabled={locked || choices.length <= 1}
                onClick={() => {
                  const next = choices.filter((_, index) => index !== at);
                  setChoices(next, Math.min(at, next.length - 1));
                }}
              >
                Remove
                <span className="sr-only">
                  {" "}
                  choice {at + 1} of question {number}
                </span>
              </Button>
            </li>
          );
        })}
      </ol>
      <div className="flex flex-wrap items-center gap-4">
        <Button
          variant="outline"
          disabled={locked}
          onClick={() =>
            setChoices(
              open ? [...choices.slice(0, -1), "", ...choices.slice(-1)] : [...choices, ""],
              open ? choices.length - 1 : choices.length,
            )
          }
        >
          Add choice<span className="sr-only"> to question {number}</span>
        </Button>
        <div className="flex items-center gap-2">
          <Checkbox
            id={id("open-choice")}
            checked={open}
            disabled={locked}
            onCheckedChange={(checked) =>
              edit({
                hasOpenChoice: checked,
                choices: checked ? [...choices, "Other"] : choices.slice(0, -1),
              })
            }
          />
          <Label htmlFor={id("open-choice")}>
            Add a last choice where people type their own answer
            <Of number={number} />
          </Label>
        </div>
      </div>
    </div>
  );
}
