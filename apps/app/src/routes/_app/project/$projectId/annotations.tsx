import { Button } from "@oxtrail/ui/components/button";
import { Empty, EmptyDescription, EmptyHeader, EmptyTitle } from "@oxtrail/ui/components/empty";
import { Input } from "@oxtrail/ui/components/input";
import { Label } from "@oxtrail/ui/components/label";
import { NativeSelect, NativeSelectOption } from "@oxtrail/ui/components/native-select";
import { Textarea } from "@oxtrail/ui/components/textarea";
import { Link, createFileRoute, useNavigate } from "@tanstack/react-router";
import { CircleAlert } from "lucide-react";
import { type FormEvent, useId, useState } from "react";

import { annotationsChanged } from "@/components/annotations";
import { Labelled } from "@/components/field";
import {
  type Annotation,
  type AnnotationDraft,
  type AnnotationField,
  type AnnotationScope,
  changesOf,
  draftBody,
  draftOf,
  editScopes,
  fieldOf,
  formatUtc,
  scopeInWords,
} from "@/lib/annotations";
import { ApiError, type CountedPage, api } from "@/lib/api";
import { oneOf } from "@/lib/insights";

const SCOPES = [
  ["all", "Every scope"],
  ["project", "This project"],
  ["organization", "Every project"],
  ["dashboard_item", "One insight"],
  ["dashboard", "One dashboard"],
] as const;

const NEW_SCOPES: [AnnotationScope, string][] = [
  ["project", "This project"],
  ["organization", "Every project"],
];

const PAGE = 100;

type AnnotationsSearch = { scope?: Exclude<(typeof SCOPES)[number][0], "all">; search?: string };

/** One page of the annotations the portal shows: hidden ones never. */
function page(project: string, search: AnnotationsSearch, offset: number) {
  return api.annotations(project, {
    scope: search.scope,
    search: search.search,
    hidden_in_user_interface: "false",
    limit: String(PAGE),
    offset: offset ? String(offset) : undefined,
  });
}

export const Route = createFileRoute("/_app/project/$projectId/annotations")({
  head: () => ({ meta: [{ title: "Annotations · Oxtrail" }] }),
  validateSearch: (search: Record<string, unknown>): AnnotationsSearch => {
    const scope = oneOf(SCOPES, search.scope, "all");
    return {
      scope: scope === "all" ? undefined : scope,
      search: typeof search.search === "string" && search.search ? search.search : undefined,
    };
  },
  loaderDeps: ({ search }) => search,
  loader: async ({ params, deps }) => ({
    first: await page(params.projectId, deps, 0),
    loadedAt: Date.now(),
  }),
  component: Annotations,
});

function Annotations() {
  const { first, loadedAt } = Route.useLoaderData();
  const search = Route.useSearch();
  const navigate = useNavigate({ from: Route.fullPath });

  function find(form: FormEvent<HTMLFormElement>) {
    form.preventDefault();
    const value = new FormData(form.currentTarget).get("search");
    void navigate({
      search: (previous: AnnotationsSearch) => ({
        ...previous,
        search: typeof value === "string" && value.trim() ? value.trim() : undefined,
      }),
    });
  }

  return (
    <div className="grid gap-6">
      <div>
        <h2 className="text-lg font-semibold">Annotations</h2>
        <p className="text-sm text-muted-foreground">
          Notes pinned to a date, shown on the charts they belong to. Dates are in UTC, as the
          charts are.
        </p>
      </div>
      <div className="flex flex-wrap items-end gap-3">
        <div className="grid gap-1">
          <Label htmlFor="annotation-scope">Shows on</Label>
          <NativeSelect
            id="annotation-scope"
            value={search.scope ?? "all"}
            onChange={(change) => {
              const scope = oneOf(SCOPES, change.target.value, "all");
              void navigate({
                search: (previous: AnnotationsSearch) => ({
                  ...previous,
                  scope: scope === "all" ? undefined : scope,
                }),
              });
            }}
            className="w-44"
          >
            {SCOPES.map(([value, label]) => (
              <NativeSelectOption key={value} value={value}>
                {label}
              </NativeSelectOption>
            ))}
          </NativeSelect>
        </div>
        <form className="flex flex-wrap items-end gap-2" onSubmit={find} role="search">
          <div className="grid gap-1">
            <Label htmlFor="annotation-search">Search notes</Label>
            <Input
              id="annotation-search"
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
      <AnnotationList key={`${JSON.stringify(search)}-${loadedAt}`} first={first} search={search} />
    </div>
  );
}

function AnnotationList({
  first,
  search,
}: {
  first: CountedPage<Annotation>;
  search: AnnotationsSearch;
}) {
  const { projectId } = Route.useParams();
  const [annotations, setAnnotations] = useState(first.results);
  const [count, setCount] = useState(first.count);
  const [creating, setCreating] = useState(false);
  const [editing, setEditing] = useState<number>();
  const [deleting, setDeleting] = useState<number>();
  const [status, setStatus] = useState("");
  const [failure, setFailure] = useState("");
  const filtered = search.scope !== undefined || search.search !== undefined;

  async function showMore() {
    setStatus("Loading…");
    try {
      const more = await page(projectId, search, annotations.length);
      setAnnotations([...annotations, ...more.results]);
      setCount(more.count);
      setStatus(`${more.results.length} more annotations shown.`);
    } catch (error) {
      setStatus(error instanceof Error ? error.message : "Not loaded. Try again.");
    }
  }

  async function create(draft: AnnotationDraft) {
    const created = await api.createAnnotation(projectId, draftBody(draft));
    setAnnotations([created, ...annotations]);
    setCount(count + 1);
    setCreating(false);
    setStatus("Annotation added.");
    annotationsChanged();
  }

  async function save(annotation: Annotation, draft: AnnotationDraft) {
    const changes = changesOf(annotation, draft);
    const saved =
      Object.keys(changes).length === 0
        ? annotation
        : await api.updateAnnotation(projectId, annotation.id, changes);
    setAnnotations(annotations.map((other) => (other.id === saved.id ? saved : other)));
    setEditing(undefined);
    setStatus("Annotation saved.");
    annotationsChanged();
  }

  async function remove(annotation: Annotation) {
    setFailure("");
    try {
      await api.updateAnnotation(projectId, annotation.id, { deleted: true });
      setAnnotations(annotations.filter((other) => other.id !== annotation.id));
      setCount(count - 1);
      setDeleting(undefined);
      setStatus("Annotation deleted.");
      annotationsChanged();
    } catch (error) {
      setFailure(
        error instanceof ApiError
          ? error.message
          : "Oxtrail can't be reached. Check your connection and try again.",
      );
    }
  }

  return (
    <div className="grid gap-4">
      {creating ? (
        <AnnotationForm
          label="New annotation"
          initial={{ date: new Date().toISOString().slice(0, 16), content: "", scope: "project" }}
          scopes={NEW_SCOPES}
          submit="Add annotation"
          onSubmit={create}
          onCancel={() => setCreating(false)}
        />
      ) : (
        <div>
          <Button onClick={() => setCreating(true)}>New annotation</Button>
        </div>
      )}

      {annotations.length === 0 ? (
        filtered ? (
          <p className="text-sm text-muted-foreground">No annotations match these filters.</p>
        ) : (
          <Empty className="rounded-lg border">
            <EmptyHeader>
              <EmptyTitle>No annotations yet</EmptyTitle>
              <EmptyDescription>
                Mark a release, a campaign or an outage on a date, and it shows on the charts. Add
                one here, or from a chart with "Add annotation".
              </EmptyDescription>
            </EmptyHeader>
          </Empty>
        )
      ) : (
        <div className="overflow-x-auto">
          <table className="w-full text-sm">
            <caption className="sr-only">Annotations, undated first, then newest first</caption>
            <thead>
              <tr className="border-b text-left">
                <th scope="col" className="py-2 pr-4 font-medium">
                  Date
                </th>
                <th scope="col" className="py-2 pr-4 font-medium">
                  Note
                </th>
                <th scope="col" className="py-2 pr-4 font-medium">
                  Shows on
                </th>
                <th scope="col" className="py-2 pr-4 font-medium">
                  By
                </th>
                <th scope="col" className="py-2 font-medium">
                  <span className="sr-only">Actions</span>
                </th>
              </tr>
            </thead>
            <tbody>
              {annotations.map((annotation) =>
                editing === annotation.id ? (
                  <tr key={annotation.id} className="border-b last:border-0">
                    <td colSpan={5} className="py-2">
                      <AnnotationForm
                        label="Edit annotation"
                        initial={draftOf(annotation)}
                        scopes={editScopes(annotation)}
                        submit="Save"
                        onSubmit={(draft) => save(annotation, draft)}
                        onCancel={() => setEditing(undefined)}
                      />
                    </td>
                  </tr>
                ) : (
                  <Row
                    key={annotation.id}
                    annotation={annotation}
                    confirming={deleting === annotation.id}
                    onEdit={() => {
                      setEditing(annotation.id);
                      setDeleting(undefined);
                      setStatus("");
                    }}
                    onDelete={() => {
                      setDeleting(annotation.id);
                      setStatus("");
                    }}
                    onConfirm={() => void remove(annotation)}
                    onKeep={() => setDeleting(undefined)}
                  />
                ),
              )}
            </tbody>
          </table>
        </div>
      )}
      {annotations.length > 0 ? (
        <p className="text-sm text-muted-foreground">
          {annotations.length} of {count} annotations
        </p>
      ) : null}
      {annotations.length < count ? (
        <div>
          <Button variant="outline" onClick={() => void showMore()}>
            Show more
          </Button>
        </div>
      ) : null}
      {failure ? (
        <p role="alert" className="flex items-center gap-1 text-sm text-destructive">
          <CircleAlert aria-hidden className="size-4 shrink-0" />
          {failure}
        </p>
      ) : null}
      <p role="status" className="text-sm text-muted-foreground">
        {status}
      </p>
    </div>
  );
}

function Row({
  annotation,
  confirming,
  onEdit,
  onDelete,
  onConfirm,
  onKeep,
}: {
  annotation: Annotation;
  confirming: boolean;
  onEdit: () => void;
  onDelete: () => void;
  onConfirm: () => void;
  onKeep: () => void;
}) {
  const { projectId } = Route.useParams();
  const text = annotation.content?.trim() || "(no text)";
  const date = annotation.date_marker ? Date.parse(annotation.date_marker) : null;
  return (
    <tr className="border-b align-top last:border-0">
      <td className="py-2 pr-4 whitespace-nowrap">
        {date === null ? <span className="text-muted-foreground">No date</span> : formatUtc(date)}
      </td>
      <th scope="row" className="max-w-md py-2 pr-4 text-left font-normal whitespace-pre-wrap">
        {annotation.emoji ? `${annotation.emoji} ` : ""}
        {text}
      </th>
      <td className="py-2 pr-4">
        {annotation.scope === "dashboard_item" && annotation.insight_short_id ? (
          <Link
            to="/project/$projectId/insights/$shortId"
            params={{ projectId, shortId: annotation.insight_short_id }}
            className="underline underline-offset-4"
          >
            {scopeInWords(annotation)}
          </Link>
        ) : annotation.scope === "dashboard" && annotation.dashboard_id !== null ? (
          <Link
            to="/project/$projectId/dashboards/$dashboardId"
            params={{ projectId, dashboardId: String(annotation.dashboard_id) }}
            className="underline underline-offset-4"
          >
            {scopeInWords(annotation)}
          </Link>
        ) : (
          scopeInWords(annotation)
        )}
      </td>
      <td className="py-2 pr-4">
        {annotation.created_by?.first_name ||
          (annotation.creation_type === "GIT" ? "A deploy" : "—")}
      </td>
      <td className="py-2">
        {confirming ? (
          <div role="group" aria-label={`Delete ${text}?`} className="flex flex-wrap gap-2">
            <Button size="sm" variant="destructive" onClick={onConfirm}>
              Yes, delete
            </Button>
            <Button size="sm" variant="outline" onClick={onKeep}>
              Keep it
            </Button>
          </div>
        ) : (
          <div className="flex flex-wrap gap-2">
            <Button size="sm" variant="outline" onClick={onEdit}>
              Edit<span className="sr-only"> {text}</span>
            </Button>
            <Button size="sm" variant="outline" onClick={onDelete}>
              Delete<span className="sr-only"> {text}</span>
            </Button>
          </div>
        )}
      </td>
    </tr>
  );
}

/** A date, a note and a scope; the server's 400 is placed at the field its `attr` names. */
function AnnotationForm({
  label,
  initial,
  scopes,
  submit,
  onSubmit,
  onCancel,
}: {
  label: string;
  initial: AnnotationDraft;
  scopes: [AnnotationScope, string][];
  submit: string;
  onSubmit: (draft: AnnotationDraft) => Promise<void>;
  onCancel: () => void;
}) {
  const id = useId();
  const [draft, setDraft] = useState(initial);
  const [errors, setErrors] = useState<Partial<Record<AnnotationField, string>>>({});
  const [busy, setBusy] = useState(false);

  async function send(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    setBusy(true);
    setErrors({});
    try {
      await onSubmit(draft);
    } catch (error) {
      setErrors(
        error instanceof ApiError
          ? { [fieldOf(error.attr)]: error.message }
          : { form: "Oxtrail can't be reached. Check your connection and try again." },
      );
    } finally {
      setBusy(false);
    }
  }

  return (
    <form
      aria-label={label}
      onSubmit={(event) => void send(event)}
      className="grid gap-3 rounded-lg border p-4"
    >
      <h3 className="font-medium">{label}</h3>
      <div className="grid gap-3 sm:grid-cols-[auto_auto_1fr]">
        <Labelled id={`${id}-date`} label="Date (UTC)" error={errors.date}>
          {(described) => (
            <Input
              id={`${id}-date`}
              type="datetime-local"
              value={draft.date}
              onChange={(change) => setDraft({ ...draft, date: change.target.value })}
              {...described}
            />
          )}
        </Labelled>
        <Labelled id={`${id}-scope`} label="Shows on" error={errors.scope}>
          {(described) => (
            <NativeSelect
              id={`${id}-scope`}
              value={draft.scope}
              onChange={(change) =>
                setDraft({ ...draft, scope: change.target.value as AnnotationScope })
              }
              {...described}
            >
              {scopes.map(([value, name]) => (
                <NativeSelectOption key={value} value={value}>
                  {name}
                </NativeSelectOption>
              ))}
            </NativeSelect>
          )}
        </Labelled>
        <Labelled id={`${id}-content`} label="Note" error={errors.content}>
          {(described) => (
            <Textarea
              id={`${id}-content`}
              value={draft.content}
              onChange={(change) => setDraft({ ...draft, content: change.target.value })}
              rows={2}
              {...described}
            />
          )}
        </Labelled>
      </div>
      {errors.form ? (
        <p role="alert" className="flex items-center gap-1 text-sm text-destructive">
          <CircleAlert aria-hidden className="size-4 shrink-0" />
          {errors.form}
        </p>
      ) : null}
      <div className="flex gap-2">
        <Button type="submit" disabled={busy}>
          {submit}
        </Button>
        <Button type="button" variant="outline" onClick={onCancel}>
          Cancel
        </Button>
      </div>
    </form>
  );
}
