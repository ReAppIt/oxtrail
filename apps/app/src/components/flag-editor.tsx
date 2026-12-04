import { Button } from "@oxtrail/ui/components/button";
import { Checkbox } from "@oxtrail/ui/components/checkbox";
import { Input } from "@oxtrail/ui/components/input";
import { Label } from "@oxtrail/ui/components/label";
import { NativeSelect, NativeSelectOption } from "@oxtrail/ui/components/native-select";
import { Textarea } from "@oxtrail/ui/components/textarea";
import { CircleAlert } from "lucide-react";
import { type FormEvent, type ReactNode, useEffect, useRef, useState } from "react";
import { flushSync } from "react-dom";

import { FieldError, Labelled } from "@/components/field";
import {
  ApiError,
  type Definition,
  type FeatureFlag,
  type FlagProperty,
  type GroupType,
  api,
} from "@/lib/api";
import {
  type ConditionDraft,
  type ErrorPlace,
  FLAG_KINDS,
  type FilterDraft,
  type FlagForm,
  type FlagKind,
  OPERATOR_NAMES,
  RUNTIMES,
  type VariantDraft,
  bodyOf,
  changesOf,
  distributeEqually,
  formOf,
  move,
  newCondition,
  newFilter,
  newFlagFilter,
  operatorsFor,
  placeOf,
  rebase,
  seedVariants,
  valueShape,
  variantDraft,
  variantSum,
  who,
} from "@/lib/flags";
import { plural } from "@/lib/groups";

type Failure = { message: string; place: ErrorPlace; attempt: number };

/** A dependency target: another live flag of the project. */
type OtherFlag = Pick<FeatureFlag, "id" | "key" | "active" | "filters">;

/** Focuses the first of `ids` that is on the page and enabled. */
function focusFirst(...ids: string[]) {
  for (const id of ids) {
    const element = id ? document.getElementById(id) : null;
    if (element && !(element as HTMLButtonElement).disabled) return element.focus();
  }
}

const PAYLOAD_HINT = 'JSON, such as {"limit": 5}, "red" or 25. Empty: no payload.';

/** Creates a flag, or changes one; the server's refusal is shown by the field it names. */
export function FlagEditor({
  projectId,
  flag,
  groupTypes,
  onSaved,
  cancel,
}: {
  projectId: string;
  flag?: FeatureFlag;
  groupTypes: GroupType[];
  onSaved: (flag: FeatureFlag) => Promise<void>;
  cancel: ReactNode;
}) {
  const [form, setForm] = useState(() => formOf(flag));
  const [base, setBase] = useState(flag);
  const [pending, setPending] = useState(false);
  const [failure, setFailure] = useState<Failure>();
  const [conflict, setConflict] = useState<string>();
  const [note, setNote] = useState("");
  const [definitions, setDefinitions] = useState<Definition[]>([]);
  const [others, setOthers] = useState<OtherFlag[]>([]);
  const summary = useRef<HTMLDivElement>(null);
  const conflictBox = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (failure) summary.current?.focus();
  }, [failure]);
  useEffect(() => {
    if (conflict) conflictBox.current?.focus();
  }, [conflict]);

  useEffect(() => {
    let current = true;
    const request =
      form.aggregation === null
        ? api.propertyDefinitions(projectId, "person")
        : api.propertyDefinitions(projectId, "group", form.aggregation);
    request
      .then((page) => current && setDefinitions(page.results))
      .catch(() => current && setDefinitions([]));
    return () => {
      current = false;
    };
  }, [projectId, form.aggregation]);

  useEffect(() => {
    let current = true;
    api
      .featureFlags(projectId, { limit: "1000" })
      .then((page) => current && setOthers(page.results.filter((other) => other.id !== flag?.id)))
      .catch(() => current && setOthers([]));
    return () => {
      current = false;
    };
  }, [projectId, flag?.id]);

  function set<K extends keyof FlagForm>(field: K, value: FlagForm[K]) {
    setForm((previous) => ({ ...previous, [field]: value }));
  }

  function setCondition(index: number, change: (draft: ConditionDraft) => ConditionDraft) {
    setForm((previous) => ({
      ...previous,
      conditions: previous.conditions.map((draft, at) => (at === index ? change(draft) : draft)),
    }));
  }

  function setVariant(index: number, change: (draft: VariantDraft) => VariantDraft) {
    setForm((previous) => ({
      ...previous,
      variants: previous.variants.map((draft, at) => (at === index ? change(draft) : draft)),
    }));
  }

  function setKind(kind: FlagKind) {
    setForm((previous) => ({
      ...previous,
      kind,
      variants:
        kind === "multivariate" && previous.variants.length === 0
          ? seedVariants()
          : previous.variants,
    }));
  }

  /** Every condition set then matches `aggregation`; filters of another kind are taken out. */
  function setAggregation(aggregation: number | null) {
    let removed = 0;
    const fits = (filter: FlagProperty) =>
      aggregation === null
        ? filter.type !== "group"
        : filter.type === "group" && filter.group_type_index === aggregation;
    const conditions = form.conditions.map((draft) => {
      const filters = draft.filters.filter((filter) => fits(filter.filter));
      removed += draft.filters.length - filters.length;
      return {
        ...draft,
        condition: { ...draft.condition, aggregation_group_type_index: aggregation },
        filters,
      };
    });
    setForm({ ...form, aggregation, conditions });
    setNote(
      removed === 0
        ? ""
        : `${removed} ${removed === 1 ? "filter was" : "filters were"} taken out: ${who(aggregation, groupTypes)} don't have those properties.`,
    );
  }

  function moveCondition(index: number, to: number, direction: "up" | "down") {
    const key = form.conditions[index]?.key;
    flushSync(() => set("conditions", move(form.conditions, index, to)));
    setNote(`Condition set ${index + 1} moved to position ${to + 1} of ${form.conditions.length}.`);
    const other = direction === "up" ? "down" : "up";
    focusFirst(`condition-${key}-${direction}`, `condition-${key}-${other}`);
  }

  function removeCondition(index: number) {
    const next = form.conditions[index + 1] ?? form.conditions[index - 1];
    flushSync(() =>
      set(
        "conditions",
        form.conditions.filter((_, at) => at !== index),
      ),
    );
    setNote(`Condition set ${index + 1} removed.`);
    focusFirst(next ? `condition-${next.key}-remove` : "", "add-condition");
  }

  function addCondition() {
    const draft = newCondition(form.aggregation);
    flushSync(() => set("conditions", [...form.conditions, draft]));
    document.getElementById(`condition-${draft.key}-rollout`)?.focus();
  }

  function addVariant() {
    const draft = variantDraft({ key: "", name: "", rollout_percentage: 0 });
    flushSync(() => set("variants", [...form.variants, draft]));
    document.getElementById(`variant-${draft.key}-key`)?.focus();
  }

  function removeVariant(index: number) {
    const next = form.variants[index + 1] ?? form.variants[index - 1];
    flushSync(() =>
      set(
        "variants",
        form.variants.filter((_, at) => at !== index),
      ),
    );
    setNote(`Variant ${index + 1} removed.`);
    focusFirst(next ? `variant-${next.key}-remove` : "", "add-variant");
  }

  async function reload(keep: boolean) {
    if (!base) return;
    try {
      const latest = await api.featureFlag(projectId, base.id);
      setForm(keep ? rebase(form, base, latest) : formOf(latest));
      setBase(latest);
      setConflict(undefined);
      setFailure(undefined);
      setNote(
        keep
          ? `Loaded version ${latest.version}. What you changed is kept; the rest shows the saved flag. Save to write your changes over it.`
          : `Loaded version ${latest.version}; your changes were discarded.`,
      );
    } catch (error) {
      setConflict(
        error instanceof ApiError
          ? error.message
          : "Oxtrail can't be reached. Check your connection and try again.",
      );
    }
  }

  async function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (pending) return;
    setPending(true);
    setNote("");
    try {
      let saved: FeatureFlag;
      if (base) {
        const changes = changesOf(form, base);
        saved =
          Object.keys(changes).length === 0
            ? base
            : await api.updateFeatureFlag(projectId, base.id, {
                ...changes,
                version: base.version,
                original_flag: base,
              });
      } else {
        saved = await api.createFeatureFlag(projectId, bodyOf(form));
      }
      setFailure(undefined);
      setConflict(undefined);
      await onSaved(saved);
    } catch (error) {
      if (error instanceof ApiError && error.status === 409) {
        setFailure(undefined);
        setConflict(error.message);
        return;
      }
      const found =
        error instanceof ApiError
          ? placeOf(error, form)
          : {
              message: "Oxtrail can't be reached. Check your connection and try again.",
              place: { field: "form" } as ErrorPlace,
            };
      setFailure((previous) => ({ ...found, attempt: (previous?.attempt ?? 0) + 1 }));
    } finally {
      setPending(false);
    }
  }

  const place = failure?.place;
  const errorOf = (field: ErrorPlace["field"]) =>
    place?.field === field ? failure?.message : undefined;
  const variantError = (index: number, part: "key" | "name" | "rollout" | "payload") =>
    place?.field === "variant" && place.variant === index && place.part === part
      ? failure?.message
      : undefined;
  const conditionError = (index: number) =>
    place?.field === "condition" && place.condition === index ? place : undefined;
  const sum = variantSum(form.variants);

  return (
    <form className="grid max-w-4xl grid-cols-[minmax(0,1fr)] gap-8" onSubmit={submit} noValidate>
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
      {conflict ? (
        <div
          ref={conflictBox}
          role="alert"
          tabIndex={-1}
          className="grid gap-3 rounded-lg border border-destructive/40 bg-destructive/5 p-3 text-sm outline-none focus-visible:ring-1 focus-visible:ring-ring"
        >
          <p className="flex items-start gap-2">
            <CircleAlert aria-hidden className="mt-0.5 size-4 shrink-0 text-destructive" />
            <span>
              Not saved: someone else saved this flag after you opened it, and changed what you
              changed. {conflict}
            </span>
          </p>
          <div className="flex flex-wrap gap-2">
            <Button type="button" onClick={() => void reload(true)}>
              Load the saved flag and keep my changes
            </Button>
            <Button type="button" variant="outline" onClick={() => void reload(false)}>
              Load the saved flag and discard my changes
            </Button>
          </div>
        </div>
      ) : null}

      <section aria-labelledby="flag-heading" className="grid gap-4">
        <h2 id="flag-heading" className="text-lg font-semibold">
          Flag
        </h2>
        <Labelled
          id="flag-key"
          label="Key"
          hint={
            flag
              ? "Apps read the flag by its key: an app that reads the old key gets nothing once it changes."
              : "Apps read the flag by its key: letters, numbers, hyphens and underscores."
          }
          error={errorOf("key")}
        >
          {(described) => (
            <Input
              id="flag-key"
              value={form.key}
              onChange={(change) => set("key", change.target.value)}
              autoComplete="off"
              spellCheck={false}
              className="font-mono"
              {...described}
            />
          )}
        </Labelled>
        <Labelled
          id="flag-description"
          label="Description"
          hint="For your team: the apps don't get it."
          error={errorOf("name")}
        >
          {(described) => (
            <Textarea
              id="flag-description"
              value={form.name}
              onChange={(change) => set("name", change.target.value)}
              rows={2}
              {...described}
            />
          )}
        </Labelled>
        <div className="grid gap-1">
          <div className="flex items-center gap-2">
            <Checkbox
              id="flag-enabled"
              checked={form.active}
              aria-describedby="flag-enabled-hint"
              onCheckedChange={(checked) => set("active", checked)}
            />
            <Label htmlFor="flag-enabled">Enabled</Label>
          </div>
          <p id="flag-enabled-hint" className="text-xs text-muted-foreground">
            Off: no app gets the flag, whatever its conditions.
          </p>
          <FieldError id="flag-enabled-error" message={errorOf("active")} />
        </div>
      </section>

      <section aria-labelledby="serves-heading" className="grid gap-4">
        <h2 id="serves-heading" className="text-lg font-semibold">
          What it serves
        </h2>
        <Labelled
          id="flag-kind"
          label="Type"
          hint={
            form.kind === "multivariate"
              ? "A user it matches gets one variant's key, picked by the percentages below."
              : form.kind === "remote_config"
                ? "Every app gets the payload; the flag reads true."
                : "A user it matches gets true, everyone else false."
          }
          error={errorOf("kind")}
        >
          {(described) => (
            <NativeSelect
              id="flag-kind"
              value={form.kind}
              onChange={(change) =>
                setKind(
                  FLAG_KINDS.find(([value]) => value === change.target.value)?.[0] ?? "boolean",
                )
              }
              className="w-80"
              {...described}
            >
              {FLAG_KINDS.map(([value, label]) => (
                <NativeSelectOption key={value} value={value}>
                  {label}
                </NativeSelectOption>
              ))}
            </NativeSelect>
          )}
        </Labelled>
        {form.kind === "multivariate" ? (
          <Variants
            variants={form.variants}
            sum={sum}
            error={errorOf("variants")}
            variantError={variantError}
            onChange={setVariant}
            onAdd={addVariant}
            onRemove={removeVariant}
            onDistribute={() => {
              set("variants", distributeEqually(form.variants));
              setNote("The variants' percentages were spread equally.");
            }}
          />
        ) : (
          <Labelled
            id="flag-payload"
            label={form.kind === "remote_config" ? "Payload" : "Payload while on"}
            hint={PAYLOAD_HINT}
            error={errorOf("payload")}
          >
            {(described) => (
              <Textarea
                id="flag-payload"
                value={form.payload}
                onChange={(change) => set("payload", change.target.value)}
                rows={3}
                spellCheck={false}
                className="font-mono"
                {...described}
              />
            )}
          </Labelled>
        )}
      </section>

      {form.kind === "remote_config" ? null : (
        <section aria-labelledby="conditions-heading" className="grid gap-4">
          <div>
            <h2 id="conditions-heading" className="text-lg font-semibold">
              Release conditions
            </h2>
            <p id="conditions-order" className="mt-1 text-sm text-muted-foreground">
              Condition sets are tried in order, and the first one that matches decides: its filters
              all match and the user falls inside its rollout. Its variant, if it sets one, is the
              one served.
            </p>
          </div>
          <Labelled
            id="flag-match"
            label="Match by"
            hint="Users, or a group type: a group flag is the same for everyone in a group."
            error={errorOf("aggregation")}
          >
            {(described) => (
              <NativeSelect
                id="flag-match"
                value={form.aggregation === null ? "" : String(form.aggregation)}
                onChange={(change) =>
                  setAggregation(change.target.value === "" ? null : Number(change.target.value))
                }
                className="w-64"
                {...described}
              >
                <NativeSelectOption value="">Users</NativeSelectOption>
                {groupTypes.map((type) => (
                  <NativeSelectOption key={type.group_type_index} value={type.group_type_index}>
                    {plural(type)}
                  </NativeSelectOption>
                ))}
                {form.aggregation !== null &&
                !groupTypes.some((type) => type.group_type_index === form.aggregation) ? (
                  <NativeSelectOption value={form.aggregation}>
                    Group type {form.aggregation}
                  </NativeSelectOption>
                ) : null}
              </NativeSelect>
            )}
          </Labelled>
          <FieldError id="conditions-error" message={errorOf("conditions")} />
          <ol
            className="grid gap-4"
            aria-describedby={
              ["conditions-order", errorOf("conditions") ? "conditions-error" : ""]
                .join(" ")
                .trim() || undefined
            }
          >
            {form.conditions.map((draft, index) => (
              <ConditionCard
                key={draft.key}
                draft={draft}
                index={index}
                count={form.conditions.length}
                form={form}
                groupTypes={groupTypes}
                definitions={definitions}
                others={others}
                error={conditionError(index) ? failure?.message : undefined}
                errorAt={conditionError(index)}
                onChange={(change) => setCondition(index, change)}
                onMove={(to, direction) => moveCondition(index, to, direction)}
                onRemove={() => removeCondition(index)}
              />
            ))}
          </ol>
          <div>
            <Button id="add-condition" type="button" variant="outline" onClick={addCondition}>
              Add condition set
            </Button>
          </div>
          <datalist id="flag-properties">
            {definitions.map((definition) => (
              <option key={definition.id} value={definition.name} />
            ))}
          </datalist>
        </section>
      )}

      <section aria-labelledby="settings-heading" className="grid gap-4">
        <h2 id="settings-heading" className="text-lg font-semibold">
          Settings
        </h2>
        <div className="grid gap-1">
          <div className="flex items-center gap-2">
            <Checkbox
              id="flag-continuity"
              checked={form.continuity}
              aria-describedby="flag-continuity-hint"
              onCheckedChange={(checked) => set("continuity", checked)}
            />
            <Label htmlFor="flag-continuity">Persist across authentication steps</Label>
          </div>
          <p id="flag-continuity-hint" className="text-xs text-muted-foreground">
            A user keeps the value they got before signing in. It needs the SDK to send the
            anonymous ID with its flags request, as posthog-js does.
          </p>
          <FieldError id="flag-continuity-error" message={errorOf("continuity")} />
        </div>
        <Labelled
          id="flag-runtime"
          label="Evaluation runtime"
          hint="Which SDKs get the flag. A server SDK never gets a client flag, and the other way round."
          error={errorOf("runtime")}
        >
          {(described) => (
            <NativeSelect
              id="flag-runtime"
              value={form.runtime}
              onChange={(change) =>
                set(
                  "runtime",
                  RUNTIMES.find(([value]) => value === change.target.value)?.[0] ?? "all",
                )
              }
              className="w-80"
              {...described}
            >
              {RUNTIMES.map(([value, label]) => (
                <NativeSelectOption key={value} value={value}>
                  {label}
                </NativeSelectOption>
              ))}
            </NativeSelect>
          )}
        </Labelled>
      </section>

      <div className="flex flex-wrap items-center gap-3">
        <Button type="submit" aria-disabled={pending}>
          {pending ? "Saving…" : flag ? "Save changes" : "Create flag"}
        </Button>
        {cancel}
      </div>
      <p role="status" className="text-sm text-muted-foreground">
        {note}
      </p>
    </form>
  );
}

/** The variants table: key, description, percentage and payload a row, and their sum. */
function Variants({
  variants,
  sum,
  error,
  variantError,
  onChange,
  onAdd,
  onRemove,
  onDistribute,
}: {
  variants: VariantDraft[];
  sum: number | null;
  error?: string;
  variantError: (index: number, part: "key" | "name" | "rollout" | "payload") => string | undefined;
  onChange: (index: number, change: (draft: VariantDraft) => VariantDraft) => void;
  onAdd: () => void;
  onRemove: (index: number) => void;
  onDistribute: () => void;
}) {
  const described = ["variants-sum", error ? "variants-error" : ""].join(" ").trim();
  return (
    <div
      role="group"
      aria-labelledby="variants-label"
      aria-describedby={described}
      className="grid gap-3"
    >
      <p id="variants-label" className="text-sm font-medium">
        Variants
      </p>
      <FieldError id="variants-error" message={error} />
      <div className="overflow-x-auto">
        <table className="w-full text-sm">
          <caption className="sr-only">
            Variants: a user gets the first whose share their hash falls in
          </caption>
          <thead>
            <tr className="border-b text-left">
              <th scope="col" className="py-2 pr-3 font-medium">
                Key
              </th>
              <th scope="col" className="py-2 pr-3 font-medium">
                Description
              </th>
              <th scope="col" className="py-2 pr-3 font-medium">
                Rollout %
              </th>
              <th scope="col" className="py-2 pr-3 font-medium">
                Payload
              </th>
              <th scope="col" className="py-2 font-medium">
                <span className="sr-only">Remove</span>
              </th>
            </tr>
          </thead>
          <tbody>
            {variants.map((draft, index) => {
              const id = (part: string) => `variant-${draft.key}-${part}`;
              const number = index + 1;
              const cell = (part: "key" | "name" | "rollout" | "payload", control: ReactNode) => {
                const message = variantError(index, part);
                return (
                  <td className="py-2 pr-3 align-top">
                    {control}
                    <FieldError id={id(`${part}-error`)} message={message} />
                  </td>
                );
              };
              const aria = (part: "key" | "name" | "rollout" | "payload") =>
                variantError(index, part)
                  ? {
                      "aria-invalid": true as const,
                      "aria-describedby": id(`${part}-error`),
                    }
                  : {};
              return (
                <tr key={draft.key} className="border-b last:border-0">
                  {cell(
                    "key",
                    <Input
                      id={id("key")}
                      aria-label={`Key of variant ${number}`}
                      value={draft.variant.key}
                      onChange={(change) =>
                        onChange(index, (previous) => ({
                          ...previous,
                          variant: { ...previous.variant, key: change.target.value },
                        }))
                      }
                      autoComplete="off"
                      spellCheck={false}
                      className="min-w-32 font-mono"
                      {...aria("key")}
                    />,
                  )}
                  {cell(
                    "name",
                    <Input
                      id={id("name")}
                      aria-label={`Description of variant ${number}`}
                      value={draft.variant.name ?? ""}
                      onChange={(change) =>
                        onChange(index, (previous) => ({
                          ...previous,
                          variant: { ...previous.variant, name: change.target.value },
                        }))
                      }
                      className="min-w-32"
                      {...aria("name")}
                    />,
                  )}
                  {cell(
                    "rollout",
                    <Input
                      id={id("rollout")}
                      aria-label={`Rollout percentage of variant ${number}`}
                      inputMode="decimal"
                      value={draft.rollout}
                      onChange={(change) =>
                        onChange(index, (previous) => ({
                          ...previous,
                          rollout: change.target.value,
                        }))
                      }
                      className="w-20"
                      {...aria("rollout")}
                    />,
                  )}
                  {cell(
                    "payload",
                    <Textarea
                      id={id("payload")}
                      aria-label={`Payload of variant ${number}`}
                      value={draft.payload}
                      rows={1}
                      onChange={(change) =>
                        onChange(index, (previous) => ({
                          ...previous,
                          payload: change.target.value,
                        }))
                      }
                      spellCheck={false}
                      className="min-h-8 min-w-40 font-mono"
                      {...aria("payload")}
                    />,
                  )}
                  <td className="py-2 align-top">
                    <Button
                      id={id("remove")}
                      type="button"
                      variant="outline"
                      size="sm"
                      disabled={variants.length === 1}
                      onClick={() => onRemove(index)}
                    >
                      Remove<span className="sr-only"> variant {number}</span>
                    </Button>
                  </td>
                </tr>
              );
            })}
          </tbody>
        </table>
      </div>
      <p id="variants-sum" aria-live="polite" className="text-sm">
        {sum === null
          ? "One of the percentages isn't a number; together they must make 100%."
          : sum === 100
            ? "Together: 100%."
            : `Together: ${sum}%. They must make 100%.`}
      </p>
      <p className="text-xs text-muted-foreground">
        Payloads: {PAYLOAD_HINT} A user getting the variant gets its payload.
      </p>
      <div className="flex flex-wrap gap-2">
        <Button id="add-variant" type="button" variant="outline" onClick={onAdd}>
          Add variant
        </Button>
        <Button type="button" variant="outline" onClick={onDistribute}>
          Distribute equally
        </Button>
      </div>
    </div>
  );
}

/** " of condition set N", for screen readers: every set repeats the same visible labels. */
function Of({ number }: { number: number }) {
  return <span className="sr-only"> of condition set {number}</span>;
}

/** One condition set: its filters, rollout and variant, with its move and remove buttons. */
function ConditionCard({
  draft,
  index,
  count,
  form,
  groupTypes,
  definitions,
  others,
  error,
  errorAt,
  onChange,
  onMove,
  onRemove,
}: {
  draft: ConditionDraft;
  index: number;
  count: number;
  form: FlagForm;
  groupTypes: GroupType[];
  definitions: Definition[];
  others: OtherFlag[];
  error?: string;
  errorAt?: Extract<ErrorPlace, { field: "condition" }>;
  onChange: (change: (draft: ConditionDraft) => ConditionDraft) => void;
  onMove: (to: number, direction: "up" | "down") => void;
  onRemove: () => void;
}) {
  const id = (field: string) => `condition-${draft.key}-${field}`;
  const number = index + 1;
  const aggregation = draft.condition.aggregation_group_type_index ?? form.aggregation;
  const target = who(aggregation, groupTypes);
  const own = errorAt && errorAt.part === undefined && errorAt.filter === undefined;
  const partError = (part: "rollout" | "variant") => (errorAt?.part === part ? error : undefined);

  function setFilter(at: number, change: (filter: FilterDraft) => FilterDraft) {
    onChange((previous) => ({
      ...previous,
      filters: previous.filters.map((filter, position) =>
        position === at ? change(filter) : filter,
      ),
    }));
  }

  function addFilter(filter: FilterDraft) {
    flushSync(() =>
      onChange((previous) => ({ ...previous, filters: [...previous.filters, filter] })),
    );
    document.getElementById(`filter-${filter.key}-key`)?.focus();
  }

  function removeFilter(at: number) {
    const next = draft.filters[at + 1] ?? draft.filters[at - 1];
    flushSync(() =>
      onChange((previous) => ({
        ...previous,
        filters: previous.filters.filter((_, position) => position !== at),
      })),
    );
    document.getElementById(next ? `filter-${next.key}-remove` : id("add-filter"))?.focus();
  }

  return (
    <li className="rounded-lg border p-4">
      <div
        role="group"
        aria-labelledby={id("title")}
        aria-describedby={own ? id("error") : undefined}
        className="grid gap-4"
      >
        <div className="flex flex-wrap items-center justify-between gap-2">
          <h3 id={id("title")} className="font-medium">
            Condition set {number}
            {aggregation !== form.aggregation ? (
              <span className="font-normal text-muted-foreground"> · matches {target}</span>
            ) : null}
          </h3>
          <div className="flex flex-wrap gap-2">
            <Button
              id={id("up")}
              type="button"
              variant="outline"
              size="sm"
              disabled={index === 0}
              onClick={() => onMove(index - 1, "up")}
            >
              Move up<span className="sr-only"> condition set {number}</span>
            </Button>
            <Button
              id={id("down")}
              type="button"
              variant="outline"
              size="sm"
              disabled={index === count - 1}
              onClick={() => onMove(index + 1, "down")}
            >
              Move down<span className="sr-only"> condition set {number}</span>
            </Button>
            <Button
              id={id("remove")}
              type="button"
              variant="outline"
              size="sm"
              disabled={count === 1}
              onClick={onRemove}
            >
              Remove<span className="sr-only"> condition set {number}</span>
            </Button>
          </div>
        </div>
        <FieldError id={id("error")} message={own ? error : undefined} />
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
              value={draft.condition.description ?? ""}
              placeholder="Optional"
              onChange={(change) =>
                onChange((previous) => ({
                  ...previous,
                  condition: { ...previous.condition, description: change.target.value },
                }))
              }
              {...described}
            />
          )}
        </Labelled>
        <div className="grid gap-2">
          <p id={id("filters-label")} className="text-sm font-medium">
            Filters<span className="sr-only"> of condition set {number}</span>
          </p>
          {draft.filters.length === 0 ? (
            <p className="text-sm text-muted-foreground">None: the set matches all {target}.</p>
          ) : (
            <ul aria-labelledby={id("filters-label")} className="grid gap-3">
              {draft.filters.map((filter, at) => (
                <FilterRow
                  key={filter.key}
                  draft={filter}
                  label={`filter ${at + 1} of condition set ${number}`}
                  definitions={definitions}
                  others={others}
                  error={errorAt?.filter === at ? error : undefined}
                  onChange={(change) => setFilter(at, change)}
                  onRemove={() => removeFilter(at)}
                />
              ))}
            </ul>
          )}
          <p className="text-xs text-muted-foreground">
            A user matches the set when every filter matches.
          </p>
          <div className="flex flex-wrap gap-2">
            <Button
              id={id("add-filter")}
              type="button"
              variant="outline"
              size="sm"
              onClick={() => addFilter(newFilter(aggregation))}
            >
              Add property filter<span className="sr-only"> to condition set {number}</span>
            </Button>
            {aggregation === null ? (
              <Button
                type="button"
                variant="outline"
                size="sm"
                onClick={() => addFilter(newFlagFilter())}
              >
                Add flag dependency<span className="sr-only"> to condition set {number}</span>
              </Button>
            ) : null}
          </div>
        </div>
        <div className="flex flex-wrap items-start gap-4">
          <Labelled
            id={id("rollout")}
            label={
              <>
                Rollout, % of {target}
                <Of number={number} />
              </>
            }
            hint={`Of the ${target} the filters match. A user's share comes from a hash of the flag key and their ID, so it stays put.`}
            error={partError("rollout")}
          >
            {(described) => (
              <Input
                id={id("rollout")}
                inputMode="decimal"
                value={draft.rollout}
                onChange={(change) =>
                  onChange((previous) => ({ ...previous, rollout: change.target.value }))
                }
                className="w-24"
                {...described}
              />
            )}
          </Labelled>
          {form.kind === "multivariate" ? (
            <Labelled
              id={id("variant")}
              label={
                <>
                  Variant
                  <Of number={number} />
                </>
              }
              hint="Who matches this set gets this variant instead of the split."
              error={partError("variant")}
            >
              {(described) => (
                <NativeSelect
                  id={id("variant")}
                  value={draft.condition.variant ?? ""}
                  onChange={(change) =>
                    onChange((previous) => ({
                      ...previous,
                      condition: { ...previous.condition, variant: change.target.value || null },
                    }))
                  }
                  className="w-64"
                  {...described}
                >
                  <NativeSelectOption value="">
                    Split by the variants' percentages
                  </NativeSelectOption>
                  {form.variants
                    .filter((variant) => variant.variant.key)
                    .map((variant) => (
                      <NativeSelectOption key={variant.key} value={variant.variant.key}>
                        {variant.variant.key}
                      </NativeSelectOption>
                    ))}
                  {draft.condition.variant &&
                  !form.variants.some(
                    (variant) => variant.variant.key === draft.condition.variant,
                  ) ? (
                    <NativeSelectOption value={draft.condition.variant}>
                      {draft.condition.variant}
                    </NativeSelectOption>
                  ) : null}
                </NativeSelect>
              )}
            </Labelled>
          ) : null}
        </div>
      </div>
    </li>
  );
}

/** One filter: a property, an operator and its values; or another flag and what it must answer. */
function FilterRow({
  draft,
  label,
  definitions,
  others,
  error,
  onChange,
  onRemove,
}: {
  draft: FilterDraft;
  label: string;
  definitions: Definition[];
  others: OtherFlag[];
  error?: string;
  onChange: (change: (draft: FilterDraft) => FilterDraft) => void;
  onRemove: () => void;
}) {
  const id = (field: string) => `filter-${draft.key}-${field}`;
  const { filter } = draft;
  const edit = (change: Partial<FlagProperty>) =>
    onChange((previous) => ({ ...previous, filter: { ...previous.filter, ...change } }));
  const sr = <span className="sr-only"> of {label}</span>;
  const remove = (
    <Button id={id("remove")} type="button" variant="outline" size="sm" onClick={onRemove}>
      Remove<span className="sr-only"> {label}</span>
    </Button>
  );

  if (filter.type === "cohort") {
    return (
      <li className="flex flex-wrap items-end gap-3">
        <p className="text-sm">
          A cohort filter: Oxtrail doesn't support cohorts yet, so it can't be saved.
        </p>
        <FieldError id={id("error")} message={error} />
        {remove}
      </li>
    );
  }

  if (filter.type === "flag") {
    const target = others.find((other) => String(other.id) === filter.key);
    const variants = target?.filters.multivariate?.variants ?? [];
    return (
      <li className="grid gap-1">
        <FieldError id={id("error")} message={error} />
        <div className="flex flex-wrap items-end gap-3">
          <Labelled id={id("key")} label={<>Flag{sr}</>} hint="An enabled flag of this project.">
            {(described) => (
              <NativeSelect
                id={id("key")}
                value={filter.key}
                onChange={(change) => edit({ key: change.target.value })}
                className="w-64"
                {...described}
                aria-invalid={error ? true : undefined}
              >
                <NativeSelectOption value="">Choose a flag</NativeSelectOption>
                {others.map((other) => (
                  <NativeSelectOption key={other.id} value={String(other.id)}>
                    {other.key}
                    {other.active ? "" : " (disabled)"}
                  </NativeSelectOption>
                ))}
                {filter.key && !target ? (
                  <NativeSelectOption value={filter.key}>Flag {filter.key}</NativeSelectOption>
                ) : null}
              </NativeSelect>
            )}
          </Labelled>
          <Labelled id={id("value")} label={<>Must be{sr}</>}>
            {(described) => (
              <NativeSelect
                id={id("value")}
                value={draft.value}
                onChange={(change) =>
                  onChange((previous) => ({ ...previous, value: change.target.value }))
                }
                className="w-48"
                {...described}
              >
                <NativeSelectOption value="true">On</NativeSelectOption>
                <NativeSelectOption value="false">Off</NativeSelectOption>
                {variants.map((variant) => (
                  <NativeSelectOption key={variant.key} value={variant.key}>
                    Variant {variant.key}
                  </NativeSelectOption>
                ))}
                {["true", "false", ...variants.map((variant) => variant.key)].includes(
                  draft.value,
                ) ? null : (
                  <NativeSelectOption value={draft.value}>{draft.value}</NativeSelectOption>
                )}
              </NativeSelect>
            )}
          </Labelled>
          {remove}
        </div>
      </li>
    );
  }

  const definition = definitions.find((candidate) => candidate.name === filter.key);
  const operators = operatorsFor(definition?.property_type, filter.operator);
  const shape = valueShape(filter.operator);
  const errorId = error ? id("error") : undefined;
  return (
    <li className="grid gap-1">
      <FieldError id={id("error")} message={error} />
      <div className="flex flex-wrap items-start gap-3">
        <div className="min-w-48 flex-1">
          <Labelled
            id={id("key")}
            label={<>Property{sr}</>}
            hint={definition?.property_type ? `${definition.property_type}` : undefined}
          >
            {(described) => (
              <Input
                id={id("key")}
                list="flag-properties"
                value={filter.key}
                onChange={(change) => edit({ key: change.target.value })}
                autoComplete="off"
                spellCheck={false}
                className="font-mono"
                {...described}
                aria-describedby={
                  [described["aria-describedby"], errorId].filter(Boolean).join(" ") || undefined
                }
                aria-invalid={error ? true : undefined}
              />
            )}
          </Labelled>
        </div>
        <Labelled id={id("operator")} label={<>Operator{sr}</>}>
          {(described) => (
            <NativeSelect
              id={id("operator")}
              value={filter.operator ?? "exact"}
              onChange={(change) => edit({ operator: change.target.value })}
              className="w-56"
              {...described}
            >
              {operators.map((operator) => (
                <NativeSelectOption key={operator} value={operator}>
                  {OPERATOR_NAMES[operator] ?? operator}
                </NativeSelectOption>
              ))}
            </NativeSelect>
          )}
        </Labelled>
        {shape === "none" ? null : (
          <div className="min-w-48 flex-1">
            <Labelled
              id={id("value")}
              label={shape === "lines" ? <>Values{sr}</> : <>Value{sr}</>}
              hint={
                shape === "lines"
                  ? "One a line; any of them matches."
                  : filter.operator?.startsWith("is_date")
                    ? "A date such as 2026-12-31, or relative: -7d, -1m."
                    : filter.operator?.startsWith("semver")
                      ? "A version such as 1.2.3."
                      : undefined
              }
            >
              {(described) =>
                shape === "lines" ? (
                  <Textarea
                    id={id("value")}
                    value={draft.value}
                    rows={1}
                    onChange={(change) =>
                      onChange((previous) => ({ ...previous, value: change.target.value }))
                    }
                    className="min-h-8"
                    {...described}
                    aria-describedby={
                      [described["aria-describedby"], errorId].filter(Boolean).join(" ") ||
                      undefined
                    }
                    aria-invalid={error ? true : undefined}
                  />
                ) : (
                  <Input
                    id={id("value")}
                    value={draft.value}
                    onChange={(change) =>
                      onChange((previous) => ({ ...previous, value: change.target.value }))
                    }
                    {...described}
                    aria-describedby={
                      [described["aria-describedby"], errorId].filter(Boolean).join(" ") ||
                      undefined
                    }
                    aria-invalid={error ? true : undefined}
                  />
                )
              }
            </Labelled>
          </div>
        )}
        <div className="self-end">{remove}</div>
      </div>
    </li>
  );
}
