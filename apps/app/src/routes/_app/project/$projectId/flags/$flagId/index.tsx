import { Button, buttonVariants } from "@oxtrail/ui/components/button";
import { Input } from "@oxtrail/ui/components/input";
import { Label } from "@oxtrail/ui/components/label";
import { NativeSelect, NativeSelectOption } from "@oxtrail/ui/components/native-select";
import { Link, createFileRoute, getRouteApi, useRouter } from "@tanstack/react-router";
import { CircleAlert } from "lucide-react";
import { type FormEvent, type ReactNode, useState } from "react";

import { CopyButton } from "@/components/copy-button";
import { ApiError, type FeatureFlag, type GroupType, api } from "@/lib/api";
import { formatTime } from "@/lib/format";
import { filterInWords, kindOf, rolloutInWords, snippets, who } from "@/lib/flags";

const project = getRouteApi("/_app/project/$projectId");

export const Route = createFileRoute("/_app/project/$projectId/flags/$flagId/")({
  head: () => ({ meta: [{ title: "Feature flag · Oxtrail" }] }),
  loader: async ({ params }) => {
    const [flag, groupTypes] = await Promise.all([
      api.featureFlag(params.projectId, params.flagId),
      api.groupTypes(params.projectId),
    ]);
    const readsFlags = (flag.filters.groups ?? []).some((group) =>
      (group.properties ?? []).some((filter) => filter.type === "flag"),
    );
    const [dependents, others] = await Promise.all([
      flag.deleted ? [] : api.dependentFlags(params.projectId, flag.id),
      readsFlags
        ? api.featureFlags(params.projectId, { limit: "1000" }).then((page) => page.results)
        : [],
    ]);
    return { flag, groupTypes, dependents, others };
  },
  component: FlagPage,
});

const UNREACHABLE = "Oxtrail can't be reached. Check your connection and try again.";

/** The flag's state as one sentence. */
function stateOf(flag: FeatureFlag, types: GroupType[]) {
  if (flag.deleted) return "Deleted: no app gets it. Restore it to use it again.";
  if (flag.archived) return "Archived: no app gets it, and the list hides it.";
  if (!flag.active) return "Disabled: no app gets it, whatever its conditions.";
  const reach = rolloutInWords(flag, types);
  return `Enabled: ${reach.charAt(0).toLowerCase()}${reach.slice(1)}.`;
}

function FlagPage() {
  const { flag, groupTypes, dependents, others } = Route.useLoaderData();
  const { projectId } = Route.useParams();
  const kind = kindOf(flag);
  const keyOf = (id: string) => others.find((other) => String(other.id) === id)?.key;

  return (
    <article className="grid grid-cols-[minmax(0,1fr)] gap-8">
      <div className="flex flex-wrap items-start justify-between gap-4">
        <div className="min-w-0">
          <p className="text-sm">
            <Link
              to="/project/$projectId/flags"
              params={{ projectId }}
              className="text-muted-foreground underline-offset-4 hover:underline"
            >
              Feature flags
            </Link>
          </p>
          <h2 className="font-mono text-lg font-semibold break-all">{flag.key}</h2>
          {flag.name ? <p className="break-words text-muted-foreground">{flag.name}</p> : null}
          <p className="mt-1 text-sm font-medium">{stateOf(flag, groupTypes)}</p>
          <p className="text-sm text-muted-foreground">
            {kind === "multivariate"
              ? "Multiple variants"
              : kind === "remote_config"
                ? "Remote config"
                : "Boolean"}{" "}
            · Version {flag.version} · Changed {formatTime(flag.updated_at)}
            {flag.last_modified_by ? ` by ${flag.last_modified_by.email}` : ""}
          </p>
        </div>
        {flag.deleted ? null : (
          <Link
            to="/project/$projectId/flags/$flagId/edit"
            params={{ projectId, flagId: String(flag.id) }}
            className={buttonVariants({ variant: "outline" })}
          >
            Edit
          </Link>
        )}
      </div>

      <Actions flag={flag} dependents={dependents.length} />

      {kind === "remote_config" || flag.deleted ? null : (
        <Rollout flag={flag} groupTypes={groupTypes} keyOf={keyOf} />
      )}

      <Serves flag={flag} />

      <section aria-labelledby="dependents-heading" className="grid gap-2">
        <h2 id="dependents-heading" className="text-lg font-semibold">
          Flags that depend on it
        </h2>
        {dependents.length === 0 ? (
          <p className="text-sm text-muted-foreground">
            No enabled flag's conditions read this flag.
          </p>
        ) : (
          <ul className="grid gap-1 text-sm">
            {dependents.map((dependent) => (
              <li key={dependent.id}>
                <Link
                  to="/project/$projectId/flags/$flagId"
                  params={{ projectId, flagId: String(dependent.id) }}
                  className="font-mono underline underline-offset-4"
                >
                  {dependent.key}
                </Link>
                {dependent.name && dependent.name !== dependent.key ? (
                  <span className="text-muted-foreground"> · {dependent.name}</span>
                ) : null}
              </li>
            ))}
          </ul>
        )}
      </section>

      <Snippets flag={flag} groupTypes={groupTypes} />

      <section aria-labelledby="usage-heading" className="grid gap-2">
        <h2 id="usage-heading" className="text-lg font-semibold">
          Usage
        </h2>
        <p className="text-sm text-muted-foreground">
          Oxtrail doesn't chart a flag's calls yet, nor when it was last called. Each call an SDK
          reports is a{" "}
          <Link
            to="/project/$projectId/events"
            params={{ projectId }}
            search={{ event: "$feature_flag_called" }}
            className="underline underline-offset-4"
          >
            $feature_flag_called event
          </Link>
          .
        </p>
      </section>

      <section aria-labelledby="test-heading" className="grid gap-2">
        <h2 id="test-heading" className="text-lg font-semibold">
          Test for a user
        </h2>
        <p className="text-sm text-muted-foreground">
          Not in Oxtrail yet: what this flag gives one user, and why.
        </p>
      </section>
    </article>
  );
}

/** A button that asks once more before its children act. */
function Confirm({
  question,
  children,
  onCancel,
}: {
  question: ReactNode;
  children: ReactNode;
  onCancel: () => void;
}) {
  return (
    <div role="group" aria-label="Delete this flag?" className="grid gap-3 rounded-lg border p-4">
      <div className="grid gap-1 text-sm">{question}</div>
      <div className="flex flex-wrap gap-2">
        {children}
        <Button variant="outline" onClick={onCancel}>
          Cancel
        </Button>
      </div>
    </div>
  );
}

/** What a failed action says: a stale version is told as such. */
function failureOf(error: unknown) {
  if (!(error instanceof ApiError)) return UNREACHABLE;
  if (error.status === 409)
    return "Someone changed this flag since the page loaded; it shows the saved flag now. Try again.";
  return error.message;
}

/** Enable, disable, archive, delete and restore, as the flag's state allows. */
function Actions({ flag, dependents }: { flag: FeatureFlag; dependents: number }) {
  const { projectId } = Route.useParams();
  const router = useRouter();
  const [asking, setAsking] = useState(false);
  const [note, setNote] = useState("");
  const [failure, setFailure] = useState("");

  async function act(action: () => Promise<FeatureFlag>, done: (flag: FeatureFlag) => string) {
    setNote("");
    setFailure("");
    try {
      const saved = await action();
      setAsking(false);
      await router.invalidate();
      setNote(done(saved));
    } catch (error) {
      setFailure(failureOf(error));
      await router.invalidate();
    }
  }

  const lifecycle = (action: "enable" | "disable" | "archive" | "unarchive", done: string) =>
    void act(
      () => api.flagAction(projectId, flag.id, action, flag.version),
      () => done,
    );
  const setDeleted = (deleted: boolean) =>
    void act(
      () => api.updateFeatureFlag(projectId, flag.id, { deleted }),
      () => (deleted ? "Deleted." : "Restored."),
    );

  return (
    <section aria-label="Flag actions" className="grid gap-3">
      <div className="flex flex-wrap gap-2">
        {flag.deleted ? (
          <Button onClick={() => setDeleted(false)}>Restore</Button>
        ) : (
          <>
            {flag.archived ? null : flag.active ? (
              <Button variant="outline" onClick={() => lifecycle("disable", "Disabled.")}>
                Disable
              </Button>
            ) : (
              <Button onClick={() => lifecycle("enable", "Enabled.")}>Enable</Button>
            )}
            {flag.archived ? (
              <Button
                variant="outline"
                onClick={() => lifecycle("unarchive", "Unarchived. Enable it to serve it again.")}
              >
                Unarchive
              </Button>
            ) : (
              <Button
                variant="outline"
                onClick={() => lifecycle("archive", "Archived: it's disabled and out of the list.")}
              >
                Archive
              </Button>
            )}
            <Button variant="outline" onClick={() => setAsking(true)} aria-expanded={asking}>
              Delete
            </Button>
          </>
        )}
      </div>

      {asking ? (
        <Confirm
          question={
            <>
              <p className="font-medium">Delete this flag?</p>
              <p>
                No app gets it once it's deleted: code that reads it gets nothing.
                {dependents > 0
                  ? ` ${dependents} ${dependents === 1 ? "flag depends" : "flags depend"} on it: it can't be deleted until they no longer read it.`
                  : ""}{" "}
                A deleted flag can be restored from the list's Deleted filter.
              </p>
            </>
          }
          onCancel={() => setAsking(false)}
        >
          <Button variant="destructive" onClick={() => setDeleted(true)}>
            Yes, delete the flag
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

/** The condition sets in words, each with its own rollout to set, and "roll out to everyone". */
function Rollout({
  flag,
  groupTypes,
  keyOf,
}: {
  flag: FeatureFlag;
  groupTypes: GroupType[];
  keyOf: (id: string) => string | undefined;
}) {
  const { projectId } = Route.useParams();
  const router = useRouter();
  const [note, setNote] = useState("");
  const [failure, setFailure] = useState("");
  const variants = flag.filters.multivariate?.variants ?? [];
  const [variant, setVariant] = useState(variants[0]?.key ?? "");
  const groups = flag.filters.groups ?? [];

  async function act(action: () => Promise<FeatureFlag>, done: string) {
    setNote("");
    setFailure("");
    try {
      await action();
      await router.invalidate();
      setNote(done);
    } catch (error) {
      setFailure(failureOf(error));
      await router.invalidate();
    }
  }

  function setRollout(index: number, form: FormEvent<HTMLFormElement>) {
    form.preventDefault();
    const value = new FormData(form.currentTarget).get("rollout");
    const text = typeof value === "string" ? value.trim() : "";
    const number = Number(text);
    void act(
      () =>
        api.setConditionRollout(projectId, flag.id, {
          condition_index: index,
          rollout_percentage: text !== "" && Number.isFinite(number) ? number : text,
          version: flag.version,
        }),
      `Condition set ${index + 1} rolls out to ${text}%.`,
    );
  }

  return (
    <section aria-labelledby="rollout-heading" className="grid gap-4">
      <div>
        <h2 id="rollout-heading" className="text-lg font-semibold">
          Release conditions
        </h2>
        <p className="mt-1 text-sm text-muted-foreground">
          Tried in order; the first set that matches decides.
        </p>
      </div>
      {groups.length === 0 ? (
        <p className="text-sm text-muted-foreground">No condition sets: it reaches no one.</p>
      ) : (
        <ol className="grid gap-3">
          {groups.map((group, index) => {
            const number = index + 1;
            const filters = group.properties ?? [];
            const target = who(
              group.aggregation_group_type_index ?? flag.filters.aggregation_group_type_index,
              groupTypes,
            );
            return (
              <li key={index} className="grid gap-3 rounded-lg border p-4 text-sm">
                <div>
                  <h3 className="font-medium">
                    Condition set {number}
                    {group.description ? (
                      <span className="font-normal text-muted-foreground">
                        {" "}
                        · {group.description}
                      </span>
                    ) : null}
                  </h3>
                  <p>
                    {filters.length === 0
                      ? `All ${target}`
                      : `${target.charAt(0).toUpperCase()}${target.slice(1)} where ${filters
                          .map((filter) => filterInWords(filter, keyOf))
                          .join(", and ")}`}
                    : {group.rollout_percentage ?? 100}% of them
                    {group.variant ? `, all get ${group.variant}` : ""}.
                  </p>
                </div>
                <form
                  className="flex flex-wrap items-end gap-2"
                  onSubmit={(form) => setRollout(index, form)}
                >
                  <div className="grid gap-1">
                    <Label htmlFor={`rollout-${index}`}>
                      Rollout, %<span className="sr-only"> of condition set {number}</span>
                    </Label>
                    <Input
                      id={`rollout-${index}`}
                      name="rollout"
                      inputMode="decimal"
                      defaultValue={String(group.rollout_percentage ?? 100)}
                      key={`${flag.version}-${index}`}
                      className="w-24"
                    />
                  </div>
                  <Button type="submit" variant="outline">
                    Set rollout<span className="sr-only"> of condition set {number}</span>
                  </Button>
                </form>
              </li>
            );
          })}
        </ol>
      )}
      <div className="flex flex-wrap items-end gap-2">
        {variants.length > 0 ? (
          <div className="grid gap-1">
            <Label htmlFor="everyone-variant">Variant everyone gets</Label>
            <NativeSelect
              id="everyone-variant"
              value={variant}
              onChange={(change) => setVariant(change.target.value)}
              className="w-56"
            >
              {variants.map((option) => (
                <NativeSelectOption key={option.key} value={option.key}>
                  {option.key}
                </NativeSelectOption>
              ))}
            </NativeSelect>
          </div>
        ) : null}
        <Button
          variant="outline"
          onClick={() =>
            void act(
              () =>
                api.rollOutToEveryone(projectId, flag.id, {
                  version: flag.version,
                  variant_key: variants.length > 0 ? variant : undefined,
                }),
              variants.length > 0
                ? `Everyone it reaches gets ${variant}.`
                : "Rolled out to everyone.",
            )
          }
        >
          Roll out to everyone
        </Button>
      </div>
      <p className="text-xs text-muted-foreground">
        Rolling out puts a set for everyone at 100% first
        {variants.length > 0 ? " and gives the chosen variant 100% of the split" : ""}. A disabled
        flag stays disabled.
      </p>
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

/** What a match gets: true and its payload, or the variants and theirs. */
function Serves({ flag }: { flag: FeatureFlag }) {
  const variants = flag.filters.multivariate?.variants ?? [];
  const payloads = flag.filters.payloads ?? {};
  return (
    <section aria-labelledby="serves-heading" className="grid gap-3">
      <h2 id="serves-heading" className="text-lg font-semibold">
        What it serves
      </h2>
      {variants.length > 0 ? (
        <div className="overflow-x-auto">
          <table className="w-full text-sm">
            <caption className="sr-only">Variants and their payloads</caption>
            <thead>
              <tr className="border-b text-left">
                <th scope="col" className="py-2 pr-4 font-medium">
                  Variant
                </th>
                <th scope="col" className="py-2 pr-4 font-medium">
                  Description
                </th>
                <th scope="col" className="py-2 pr-4 text-right font-medium">
                  Share
                </th>
                <th scope="col" className="py-2 pr-4 font-medium">
                  Payload
                </th>
              </tr>
            </thead>
            <tbody>
              {variants.map((variant) => (
                <tr key={variant.key} className="border-b align-top last:border-0">
                  <th scope="row" className="py-2 pr-4 text-left font-mono font-normal">
                    {variant.key}
                  </th>
                  <td className="py-2 pr-4">{variant.name}</td>
                  <td className="py-2 pr-4 text-right tabular-nums">
                    {variant.rollout_percentage}%
                  </td>
                  <td className="py-2 pr-4 font-mono text-xs break-all">
                    {payloads[variant.key] ?? <span className="text-muted-foreground">None</span>}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      ) : (
        <p className="text-sm">
          {flag.is_remote_configuration
            ? "Everyone gets true and the payload"
            : "A match gets true"}
          {payloads.true ? ":" : ", with no payload."}
        </p>
      )}
      {variants.length === 0 && payloads.true ? (
        <pre className="overflow-x-auto rounded-lg bg-muted p-3 font-mono text-xs">
          {payloads.true}
        </pre>
      ) : null}
    </section>
  );
}

/** posthog-js and posthog-node reading the flag, with the project's token and this host. */
function Snippets({ flag, groupTypes }: { flag: FeatureFlag; groupTypes: GroupType[] }) {
  const { project: current } = project.useLoaderData();
  const code = snippets(
    flag,
    { token: current.api_token, host: window.location.origin },
    groupTypes,
  );
  const blocks = [
    ["In the browser, with posthog-js", code.js],
    ["On a server, with posthog-node", code.node],
  ] as const;
  return (
    <section aria-labelledby="snippets-heading" className="grid gap-4">
      <h2 id="snippets-heading" className="text-lg font-semibold">
        Read it in your app
      </h2>
      {blocks.map(([title, text]) =>
        text ? (
          <div key={title} className="grid gap-2">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <h3 className="text-sm font-medium">{title}</h3>
              <CopyButton text={text} label={`Copy: ${title}`} />
            </div>
            <pre className="overflow-x-auto rounded-lg bg-muted p-3 font-mono text-xs">{text}</pre>
          </div>
        ) : (
          <p key={title} className="text-sm text-muted-foreground">
            {title}: not served, as its evaluation runtime is{" "}
            {flag.evaluation_runtime === "server" ? "server only" : "client only"}.
          </p>
        ),
      )}
    </section>
  );
}
