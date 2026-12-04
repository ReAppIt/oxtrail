import { Button } from "@oxtrail/ui/components/button";
import { Checkbox } from "@oxtrail/ui/components/checkbox";
import { Empty, EmptyDescription, EmptyHeader, EmptyTitle } from "@oxtrail/ui/components/empty";
import { Label } from "@oxtrail/ui/components/label";
import { NativeSelect, NativeSelectOption } from "@oxtrail/ui/components/native-select";
import { Link, createFileRoute, useNavigate, useRouter } from "@tanstack/react-router";
import { useState } from "react";

import { type User, api } from "@/lib/api";
import { formatTime } from "@/lib/format";
import { oneOf } from "@/lib/insights";

export const STATUSES = [
  ["active", "Active"],
  ["resolved", "Resolved"],
  ["suppressed", "Suppressed"],
  ["all", "All"],
] as const;

export const ERROR_RANGES = [
  ["-24h", "Last 24 hours"],
  ["-7d", "Last 7 days"],
  ["-30d", "Last 30 days"],
  ["-90d", "Last 90 days"],
] as const;

type Status = (typeof STATUSES)[number][0];
type ErrorRange = (typeof ERROR_RANGES)[number][0];
/** `assignee` is a user's id; left out for anyone. */
type ErrorsSearch = { status: Status; range: ErrorRange; assignee?: string };

export const Route = createFileRoute("/_app/project/$projectId/errors/")({
  head: () => ({ meta: [{ title: "Errors · Oxtrail" }] }),
  validateSearch: (search: Record<string, unknown>): ErrorsSearch => ({
    status: oneOf(STATUSES, search.status, "active"),
    range: oneOf(ERROR_RANGES, search.range, "-7d"),
    assignee: typeof search.assignee === "string" && search.assignee ? search.assignee : undefined,
  }),
  loaderDeps: ({ search }) => search,
  loader: async ({ params, deps }) => {
    const [issues, users] = await Promise.all([
      api.issues(params.projectId, {
        status: deps.status,
        dateRange: { date_from: deps.range },
        orderBy: "last_seen",
        limit: 100,
        assignee: deps.assignee ? { type: "user", id: deps.assignee } : undefined,
      }),
      api.users(),
    ]);
    return { results: issues.results, users: users.results };
  },
  component: Errors,
});

/** A user's name, or their email when they have none. */
export function userName(users: User[], id: string | undefined) {
  const user = users.find((candidate) => candidate.id === id);
  return user ? user.name || user.email : "Unknown user";
}

const numberFormat = new Intl.NumberFormat();

function Errors() {
  const { results, users } = Route.useLoaderData();
  const search = Route.useSearch();
  const { projectId } = Route.useParams();
  const navigate = useNavigate({ from: Route.fullPath });
  const router = useRouter();
  const [selected, setSelected] = useState<string[]>([]);
  const chosen = results.filter((issue) => selected.includes(issue.id));

  async function merge() {
    const [target, ...sources] = chosen;
    await api.mergeIssues(
      projectId,
      target.id,
      sources.map((issue) => issue.id),
    );
    setSelected([]);
    await router.invalidate();
  }

  return (
    <div className="grid gap-6">
      <div className="flex flex-wrap items-end gap-3">
        <div className="grid gap-1">
          <Label htmlFor="status">Status</Label>
          <NativeSelect
            id="status"
            value={search.status}
            onChange={(change) =>
              void navigate({
                search: (previous: ErrorsSearch) => ({
                  ...previous,
                  status: oneOf(STATUSES, change.target.value, "active"),
                }),
              })
            }
            className="w-36"
          >
            {STATUSES.map(([value, label]) => (
              <NativeSelectOption key={value} value={value}>
                {label}
              </NativeSelectOption>
            ))}
          </NativeSelect>
        </div>
        <div className="grid gap-1">
          <Label htmlFor="errors-range">Seen in</Label>
          <NativeSelect
            id="errors-range"
            value={search.range}
            onChange={(change) =>
              void navigate({
                search: (previous: ErrorsSearch) => ({
                  ...previous,
                  range: oneOf(ERROR_RANGES, change.target.value, "-7d"),
                }),
              })
            }
            className="w-40"
          >
            {ERROR_RANGES.map(([value, label]) => (
              <NativeSelectOption key={value} value={value}>
                {label}
              </NativeSelectOption>
            ))}
          </NativeSelect>
        </div>
        <div className="grid gap-1">
          <Label htmlFor="errors-assignee">Assignee</Label>
          <NativeSelect
            id="errors-assignee"
            value={search.assignee ?? ""}
            onChange={(change) =>
              void navigate({
                search: (previous: ErrorsSearch) => ({
                  ...previous,
                  assignee: change.target.value || undefined,
                }),
              })
            }
            className="w-48"
          >
            <NativeSelectOption value="">Anyone</NativeSelectOption>
            {users.map((user) => (
              <NativeSelectOption key={user.id} value={user.id}>
                {user.name || user.email}
              </NativeSelectOption>
            ))}
          </NativeSelect>
        </div>
        <Button
          variant="outline"
          disabled={chosen.length < 2}
          onClick={() => void merge()}
          title="Moves the other selected issues into the first one"
        >
          {chosen.length < 2 ? "Merge" : `Merge ${chosen.length} issues`}
        </Button>
      </div>

      {results.length === 0 ? (
        <Empty className="border">
          <EmptyHeader>
            <EmptyTitle>No errors here</EmptyTitle>
            <EmptyDescription>
              Exceptions captured by PostHog's SDKs (`captureException`) and errors from Sentry's
              SDKs, with the DSN from{" "}
              <Link to="/project/$projectId/settings" params={{ projectId }}>
                Settings
              </Link>
              , show here grouped into issues.
            </EmptyDescription>
          </EmptyHeader>
        </Empty>
      ) : (
        <div className="overflow-x-auto">
          <table className="w-full text-sm">
            <caption className="sr-only">Error issues</caption>
            <thead>
              <tr className="border-b text-left">
                <th scope="col" className="py-2 pr-4 font-medium">
                  Issue
                </th>
                <th scope="col" className="py-2 pr-4 text-right font-medium">
                  Occurrences
                </th>
                <th scope="col" className="py-2 pr-4 text-right font-medium">
                  Users
                </th>
                <th scope="col" className="py-2 pr-4 font-medium">
                  Assignee
                </th>
                <th scope="col" className="py-2 pr-4 font-medium">
                  Last seen
                </th>
              </tr>
            </thead>
            <tbody>
              {results.map((issue) => (
                <tr key={issue.id} className="border-b align-top last:border-0">
                  <th scope="row" className="max-w-md py-2 pr-4 text-left font-normal">
                    <div className="flex items-start gap-3">
                      <div className="pt-0.5">
                        <Checkbox
                          aria-label={`Select ${issue.name ?? "Error"}: ${issue.description ?? ""}`}
                          checked={selected.includes(issue.id)}
                          onCheckedChange={(checked) =>
                            setSelected((previous) =>
                              checked
                                ? [...previous, issue.id]
                                : previous.filter((id) => id !== issue.id),
                            )
                          }
                        />
                      </div>
                      <div className="min-w-0">
                        <Link
                          to="/project/$projectId/errors/$issueId"
                          params={{ projectId, issueId: issue.id }}
                          search={{ range: search.range }}
                          className="font-medium underline underline-offset-4"
                        >
                          {issue.name ?? "Error"}
                        </Link>
                        <p className="truncate text-muted-foreground">{issue.description}</p>
                        <p className="text-xs text-muted-foreground">
                          {[issue.function, issue.source].filter(Boolean).join(" in ")}
                          {issue.library ? ` · ${issue.library}` : ""}
                        </p>
                      </div>
                    </div>
                  </th>
                  <td className="py-2 pr-4 text-right tabular-nums">
                    {numberFormat.format(issue.aggregations.occurrences)}
                  </td>
                  <td className="py-2 pr-4 text-right tabular-nums">
                    {numberFormat.format(issue.aggregations.users)}
                  </td>
                  <td className="py-2 pr-4 whitespace-nowrap">
                    {issue.assignee ? userName(users, issue.assignee.id) : "—"}
                  </td>
                  <td className="py-2 pr-4 whitespace-nowrap">{formatTime(issue.last_seen)}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
    </div>
  );
}
