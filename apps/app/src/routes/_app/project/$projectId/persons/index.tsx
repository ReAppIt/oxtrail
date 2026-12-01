import { Button } from "@oxtrail/ui/components/button";
import { Input } from "@oxtrail/ui/components/input";
import { Label } from "@oxtrail/ui/components/label";
import { Link, createFileRoute, useNavigate } from "@tanstack/react-router";
import { type FormEvent, useState } from "react";

import { type Person, api } from "@/lib/api";
import { formatTime } from "@/lib/format";

export const Route = createFileRoute("/_app/project/$projectId/persons/")({
  head: () => ({ meta: [{ title: "Persons · Oxtrail" }] }),
  validateSearch: (search: Record<string, unknown>): { search?: string } => ({
    search: typeof search.search === "string" && search.search ? search.search : undefined,
  }),
  loaderDeps: ({ search }) => ({ search: search.search }),
  loader: ({ params, deps }) => api.persons(params.projectId, { search: deps.search }),
  component: Persons,
});

function Persons() {
  const first = Route.useLoaderData();
  const { search } = Route.useSearch();
  const navigate = useNavigate({ from: Route.fullPath });

  function find(form: FormEvent<HTMLFormElement>) {
    form.preventDefault();
    const value = new FormData(form.currentTarget).get("search");
    void navigate({ search: { search: typeof value === "string" && value ? value : undefined } });
  }

  return (
    <div className="grid gap-6">
      <form className="flex flex-wrap items-end gap-2" onSubmit={find} role="search">
        <div className="grid gap-1">
          <Label htmlFor="search">Email, name or distinct ID</Label>
          <Input id="search" name="search" type="search" defaultValue={search} className="w-64" />
        </div>
        <Button type="submit" variant="outline">
          Search
        </Button>
      </form>
      <PersonList key={search ?? ""} first={first} />
    </div>
  );
}

function PersonList({ first }: { first: { results: Person[]; next: string | null } }) {
  const { projectId } = Route.useParams();
  const [rows, setRows] = useState(first.results);
  const [next, setNext] = useState(first.next);
  const [loading, setLoading] = useState(false);

  async function loadMore() {
    if (!next || loading) return;
    setLoading(true);
    try {
      const page = await api.next<Person>(next);
      setRows((current) => [...current, ...page.results]);
      setNext(page.next);
    } finally {
      setLoading(false);
    }
  }

  if (rows.length === 0) {
    return <p className="text-sm text-muted-foreground">No persons yet.</p>;
  }

  return (
    <div className="grid gap-4">
      <div className="overflow-x-auto">
        <table className="w-full text-left text-sm">
          <thead className="border-b text-xs text-muted-foreground">
            <tr>
              <th scope="col" className="py-2 pr-4 font-medium">
                Person
              </th>
              <th scope="col" className="py-2 pr-4 font-medium">
                Distinct IDs
              </th>
              <th scope="col" className="py-2 font-medium">
                First seen
              </th>
            </tr>
          </thead>
          <tbody>
            {rows.map((person) => (
              <tr key={person.id} className="border-b align-top">
                <td className="py-2 pr-4">
                  <Link
                    to="/project/$projectId/persons/$personId"
                    params={{ projectId, personId: person.id }}
                    className="font-medium underline-offset-4 hover:underline"
                  >
                    {person.name}
                  </Link>
                </td>
                <td className="py-2 pr-4 text-muted-foreground">{person.distinct_ids.length}</td>
                <td className="py-2 whitespace-nowrap text-muted-foreground">
                  <time dateTime={person.created_at}>{formatTime(person.created_at)}</time>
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
