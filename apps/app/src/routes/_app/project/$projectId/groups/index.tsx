import { Button, buttonVariants } from "@oxtrail/ui/components/button";
import { Empty, EmptyDescription, EmptyHeader, EmptyTitle } from "@oxtrail/ui/components/empty";
import { Input } from "@oxtrail/ui/components/input";
import { Label } from "@oxtrail/ui/components/label";
import { Link, createFileRoute, useNavigate } from "@tanstack/react-router";
import { type FormEvent, useState } from "react";

import { type Group, type GroupType, type Page, api } from "@/lib/api";
import { formatTime, formatValue } from "@/lib/format";
import { plural } from "@/lib/groups";

type GroupsSearch = { type?: number; search?: string };

export const Route = createFileRoute("/_app/project/$projectId/groups/")({
  head: () => ({ meta: [{ title: "Groups · Oxtrail" }] }),
  validateSearch: (search: Record<string, unknown>): GroupsSearch => ({
    type:
      typeof search.type === "number" && Number.isInteger(search.type) ? search.type : undefined,
    search: typeof search.search === "string" && search.search ? search.search : undefined,
  }),
  loaderDeps: ({ search }) => search,
  loader: async ({ params, deps }) => {
    const types = await api.groupTypes(params.projectId);
    const type = types.find((item) => item.group_type_index === deps.type) ?? types[0];
    const groups = type
      ? await api.groups(params.projectId, {
          group_type_index: type.group_type_index,
          search: deps.search,
        })
      : null;
    return { types, type, groups };
  },
  component: Groups,
});

function Groups() {
  const { types, type, groups } = Route.useLoaderData();
  const { search } = Route.useSearch();
  const { projectId } = Route.useParams();
  const navigate = useNavigate({ from: Route.fullPath });

  if (!type || !groups) {
    return (
      <Empty className="border">
        <EmptyHeader>
          <EmptyTitle>No groups yet</EmptyTitle>
          <EmptyDescription>
            Groups appear when events name them, as posthog.group("company", "acme") does.
          </EmptyDescription>
        </EmptyHeader>
      </Empty>
    );
  }

  function find(form: FormEvent<HTMLFormElement>) {
    form.preventDefault();
    const value = new FormData(form.currentTarget).get("search");
    void navigate({
      search: (previous: GroupsSearch) => ({
        ...previous,
        search: typeof value === "string" && value ? value : undefined,
      }),
    });
  }

  return (
    <div className="grid gap-6">
      <nav aria-label="Group types" className="flex flex-wrap gap-2">
        {types.map((item) => {
          const current = item.group_type_index === type.group_type_index;
          return (
            <Link
              key={item.group_type_index}
              to="/project/$projectId/groups"
              params={{ projectId }}
              search={{ type: item.group_type_index }}
              aria-current={current ? "page" : undefined}
              className={`${buttonVariants({ variant: current ? "secondary" : "ghost" })} capitalize`}
            >
              {plural(item)}
            </Link>
          );
        })}
      </nav>
      <form className="flex flex-wrap items-end gap-2" onSubmit={find} role="search">
        <div className="grid gap-1">
          <Label htmlFor="search">Key or property value</Label>
          <Input id="search" name="search" type="search" defaultValue={search} className="w-64" />
        </div>
        <Button type="submit" variant="outline">
          Search
        </Button>
      </form>
      <GroupList key={`${type.group_type_index}:${search ?? ""}`} type={type} first={groups} />
    </div>
  );
}

function GroupList({ type, first }: { type: GroupType; first: Page<Group> }) {
  const { projectId } = Route.useParams();
  const [rows, setRows] = useState(first.results);
  const [next, setNext] = useState(first.next);
  const [loading, setLoading] = useState(false);

  async function loadMore() {
    if (!next || loading) return;
    setLoading(true);
    try {
      const page = await api.next<Group>(next);
      setRows((current) => [...current, ...page.results]);
      setNext(page.next);
    } finally {
      setLoading(false);
    }
  }

  if (rows.length === 0) {
    return <p className="text-sm text-muted-foreground">No {plural(type)} found.</p>;
  }

  return (
    <div className="grid gap-4">
      <div className="overflow-x-auto">
        <table className="w-full text-left text-sm">
          <caption className="sr-only">{plural(type)}</caption>
          <thead className="border-b text-xs text-muted-foreground">
            <tr>
              <th scope="col" className="py-2 pr-4 font-medium">
                Key
              </th>
              <th scope="col" className="py-2 pr-4 font-medium">
                Name
              </th>
              <th scope="col" className="py-2 font-medium">
                First seen
              </th>
            </tr>
          </thead>
          <tbody>
            {rows.map((group) => (
              <tr key={group.group_key} className="border-b align-top">
                <th scope="row" className="py-2 pr-4 font-normal">
                  <Link
                    to="/project/$projectId/groups/$groupTypeIndex/$groupKey"
                    params={{
                      projectId,
                      groupTypeIndex: String(group.group_type_index),
                      groupKey: group.group_key,
                    }}
                    className="font-medium break-all underline-offset-4 hover:underline"
                  >
                    {group.group_key}
                  </Link>
                </th>
                <td className="py-2 pr-4 break-all text-muted-foreground">
                  {group.group_properties.name === undefined
                    ? ""
                    : formatValue(group.group_properties.name)}
                </td>
                <td className="py-2 whitespace-nowrap text-muted-foreground">
                  <time dateTime={group.created_at}>{formatTime(group.created_at)}</time>
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
      {next ? (
        <Button
          variant="outline"
          className="justify-self-start"
          onClick={loadMore}
          aria-disabled={loading}
        >
          {loading ? "Loading…" : "Load more"}
        </Button>
      ) : null}
    </div>
  );
}
