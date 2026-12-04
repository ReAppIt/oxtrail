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
import { Switch } from "@oxtrail/ui/components/switch";
import { Link, createFileRoute, useNavigate } from "@tanstack/react-router";
import { CircleAlert } from "lucide-react";
import { type FormEvent, useState } from "react";

import {
  ApiError,
  type CountedPage,
  type FeatureFlag,
  type FlagListFilters,
  type GroupType,
  api,
} from "@/lib/api";
import { formatTime } from "@/lib/format";
import { rolloutInWords } from "@/lib/flags";
import { oneOf } from "@/lib/insights";

const STATUSES = [
  ["all", "All but archived"],
  ["enabled", "Enabled"],
  ["disabled", "Disabled"],
  ["archived", "Archived"],
  ["deleted", "Deleted"],
] as const;

const TYPES = [
  ["all", "Any type"],
  ["boolean", "Boolean"],
  ["multivariant", "Multiple variants"],
  ["remote_config", "Remote config"],
] as const;

const PAGE = 100;

type ListStatus = (typeof STATUSES)[number][0];
type ListType = (typeof TYPES)[number][0];
type FlagsSearch = {
  status?: Exclude<ListStatus, "all">;
  type?: Exclude<ListType, "all">;
  search?: string;
};

/** The list's filters as the API takes them. */
function filtersOf({ status, type, search }: FlagsSearch): FlagListFilters {
  return {
    active: status === "enabled" ? "true" : status === "disabled" ? "false" : undefined,
    archived: status === "archived" ? "true" : undefined,
    deleted: status === "deleted" ? "true" : undefined,
    type,
    search,
  };
}

/** A value for the address: none for the default. */
function shown<T extends string>(value: T) {
  return value === "all" ? undefined : (value as Exclude<T, "all">);
}

/** One page of the list; the server's `next` drops the filters, so pages go by offset. */
function page(project: string, search: FlagsSearch, offset: number) {
  return api.featureFlags(project, {
    ...filtersOf(search),
    limit: String(PAGE),
    offset: offset ? String(offset) : undefined,
  });
}

export const Route = createFileRoute("/_app/project/$projectId/flags/")({
  head: () => ({ meta: [{ title: "Feature flags · Oxtrail" }] }),
  validateSearch: (search: Record<string, unknown>): FlagsSearch => ({
    status: shown(oneOf(STATUSES, search.status, "all")),
    type: shown(oneOf(TYPES, search.type, "all")),
    search: typeof search.search === "string" && search.search ? search.search : undefined,
  }),
  loaderDeps: ({ search }) => search,
  loader: async ({ params, deps }) => {
    const [first, groupTypes] = await Promise.all([
      page(params.projectId, deps, 0),
      api.groupTypes(params.projectId),
    ]);
    return { first, groupTypes, loadedAt: Date.now() };
  },
  component: Flags,
});

const numberFormat = new Intl.NumberFormat();

function Flags() {
  const { first, groupTypes, loadedAt } = Route.useLoaderData();
  const search = Route.useSearch();
  const { projectId } = Route.useParams();
  const navigate = useNavigate({ from: Route.fullPath });

  function find(form: FormEvent<HTMLFormElement>) {
    form.preventDefault();
    const value = new FormData(form.currentTarget).get("search");
    void navigate({
      search: (previous: FlagsSearch) => ({
        ...previous,
        search: typeof value === "string" && value.trim() ? value.trim() : undefined,
      }),
    });
  }

  const filtered = Object.values(search).some((value) => value !== undefined);
  return (
    <div className="grid gap-6">
      <div className="flex flex-wrap items-end justify-between gap-3">
        <div className="flex flex-wrap items-end gap-3">
          <div className="grid gap-1">
            <Label htmlFor="flag-status">Status</Label>
            <NativeSelect
              id="flag-status"
              value={search.status ?? "all"}
              onChange={(change) =>
                void navigate({
                  search: (previous: FlagsSearch) => ({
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
          <div className="grid gap-1">
            <Label htmlFor="flag-type">Type</Label>
            <NativeSelect
              id="flag-type"
              value={search.type ?? "all"}
              onChange={(change) =>
                void navigate({
                  search: (previous: FlagsSearch) => ({
                    ...previous,
                    type: shown(oneOf(TYPES, change.target.value, "all")),
                  }),
                })
              }
              className="w-44"
            >
              {TYPES.map(([value, label]) => (
                <NativeSelectOption key={value} value={value}>
                  {label}
                </NativeSelectOption>
              ))}
            </NativeSelect>
          </div>
          <form className="flex flex-wrap items-end gap-2" onSubmit={find} role="search">
            <div className="grid gap-1">
              <Label htmlFor="flag-search">Key or description</Label>
              <Input
                id="flag-search"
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
          to="/project/$projectId/flags/new"
          params={{ projectId }}
          className={buttonVariants()}
        >
          New flag
        </Link>
      </div>

      {first.results.length === 0 ? (
        filtered ? (
          <p className="text-sm text-muted-foreground">No flags match these filters.</p>
        ) : (
          <Empty className="border">
            <EmptyHeader>
              <EmptyTitle>No feature flags yet</EmptyTitle>
              <EmptyDescription>
                A flag turns a feature on for some of your users, or serves them one of several
                variants. PostHog's SDKs read it from Oxtrail.
              </EmptyDescription>
            </EmptyHeader>
            <EmptyContent>
              <Link
                to="/project/$projectId/flags/new"
                params={{ projectId }}
                className={buttonVariants({ variant: "outline" })}
              >
                Create a flag
              </Link>
            </EmptyContent>
          </Empty>
        )
      ) : (
        <FlagTable
          key={`${JSON.stringify(search)}-${loadedAt}`}
          first={first}
          search={search}
          groupTypes={groupTypes}
        />
      )}
    </div>
  );
}

function FlagTable({
  first,
  search,
  groupTypes,
}: {
  first: CountedPage<FeatureFlag>;
  search: FlagsSearch;
  groupTypes: GroupType[];
}) {
  const { projectId } = Route.useParams();
  const [flags, setFlags] = useState(first.results);
  const [count, setCount] = useState(first.count);
  const [busy, setBusy] = useState<number>();
  const [status, setStatus] = useState("");
  const [failure, setFailure] = useState("");

  async function showMore() {
    setStatus("Loading…");
    try {
      const more = await page(projectId, search, flags.length);
      setFlags([...flags, ...more.results]);
      setCount(more.count);
      setStatus(`${more.results.length} more flags shown.`);
    } catch (error) {
      setStatus(error instanceof Error ? error.message : "Not loaded. Try again.");
    }
  }

  async function toggle(flag: FeatureFlag, active: boolean) {
    setBusy(flag.id);
    setStatus("");
    setFailure("");
    try {
      const saved = await api.flagAction(
        projectId,
        flag.id,
        active ? "enable" : "disable",
        flag.version,
      );
      setFlags((previous) => previous.map((other) => (other.id === saved.id ? saved : other)));
      setStatus(`${saved.key} is ${saved.active ? "enabled" : "disabled"}.`);
    } catch (error) {
      setFailure(
        error instanceof ApiError
          ? error.status === 409
            ? `${flag.key} was changed by someone else since this list loaded; reload the page and try again.`
            : error.message
          : "Oxtrail can't be reached. Check your connection and try again.",
      );
    } finally {
      setBusy(undefined);
    }
  }

  return (
    <div className="grid gap-3">
      <div className="overflow-x-auto">
        <table className="w-full text-sm">
          <caption className="sr-only">Feature flags, newest first</caption>
          <thead>
            <tr className="border-b text-left">
              <th scope="col" className="py-2 pr-4 font-medium">
                Key
              </th>
              <th scope="col" className="py-2 pr-4 font-medium">
                Who gets it
              </th>
              <th scope="col" className="py-2 pr-4 font-medium">
                Enabled
              </th>
              <th scope="col" className="py-2 pr-4 font-medium">
                Created
              </th>
            </tr>
          </thead>
          <tbody>
            {flags.map((flag) => (
              <tr key={flag.id} className="border-b align-top last:border-0">
                <th scope="row" className="max-w-md py-2 pr-4 text-left font-normal">
                  <Link
                    to="/project/$projectId/flags/$flagId"
                    params={{ projectId, flagId: String(flag.id) }}
                    className="font-mono font-medium break-all underline underline-offset-4"
                  >
                    {flag.key}
                  </Link>
                  {flag.name ? <p className="truncate text-muted-foreground">{flag.name}</p> : null}
                </th>
                <td className="py-2 pr-4">{rolloutInWords(flag, groupTypes)}</td>
                <td className="py-2 pr-4">
                  {flag.deleted || flag.archived ? (
                    <span className="text-muted-foreground">
                      {flag.deleted ? "Deleted" : "Archived"}
                    </span>
                  ) : (
                    <Switch
                      checked={flag.active}
                      aria-label={`Enabled: ${flag.key}`}
                      aria-disabled={busy === flag.id}
                      onCheckedChange={(checked) => {
                        if (busy !== flag.id) void toggle(flag, checked);
                      }}
                    />
                  )}
                </td>
                <td className="py-2 pr-4 whitespace-nowrap">{formatTime(flag.created_at)}</td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
      <p className="text-sm text-muted-foreground">
        {numberFormat.format(flags.length)} of {numberFormat.format(count)} flags
      </p>
      {flags.length < count ? (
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
