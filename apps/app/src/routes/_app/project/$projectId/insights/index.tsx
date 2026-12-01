import { Empty, EmptyDescription, EmptyHeader, EmptyTitle } from "@oxtrail/ui/components/empty";
import { Link, createFileRoute } from "@tanstack/react-router";

import { api } from "@/lib/api";
import { formatTime } from "@/lib/format";
import { KIND_NAMES, describeQuery, kindOf } from "@/lib/insights";

export const Route = createFileRoute("/_app/project/$projectId/insights/")({
  head: () => ({ meta: [{ title: "Insights · Oxtrail" }] }),
  loader: async ({ params }) => (await api.insights(params.projectId)).results,
  component: SavedInsights,
});

function SavedInsights() {
  const insights = Route.useLoaderData();
  const { projectId } = Route.useParams();

  if (insights.length === 0) {
    return (
      <Empty className="border">
        <EmptyHeader>
          <EmptyTitle>No saved insights yet</EmptyTitle>
          <EmptyDescription>
            Build one under Trends, Funnels or Retention, then save it. Insights made through
            PostHog's API or MCP server show here too.
          </EmptyDescription>
        </EmptyHeader>
      </Empty>
    );
  }

  return (
    <div className="overflow-x-auto">
      <table className="w-full text-sm">
        <caption className="sr-only">Saved insights</caption>
        <thead>
          <tr className="border-b text-left">
            <th scope="col" className="py-2 pr-4 font-medium">
              Name
            </th>
            <th scope="col" className="py-2 pr-4 font-medium">
              Kind
            </th>
            <th scope="col" className="py-2 pr-4 font-medium">
              Changed
            </th>
            <th scope="col" className="py-2 pr-4 font-medium">
              By
            </th>
          </tr>
        </thead>
        <tbody>
          {insights.map((insight) => {
            const kind = kindOf(insight.query);
            return (
              <tr key={insight.id} className="border-b last:border-0">
                <th scope="row" className="py-2 pr-4 text-left font-normal">
                  <Link
                    to="/project/$projectId/insights/$shortId"
                    params={{ projectId, shortId: insight.short_id }}
                    className="underline underline-offset-4"
                  >
                    {insight.name ?? insight.derived_name ?? describeQuery(insight.query)}
                  </Link>
                </th>
                <td className="py-2 pr-4">{KIND_NAMES[kind] ?? kind}</td>
                <td className="py-2 pr-4 whitespace-nowrap">
                  {formatTime(insight.last_modified_at)}
                </td>
                <td className="py-2 pr-4">{insight.created_by?.first_name ?? "—"}</td>
              </tr>
            );
          })}
        </tbody>
      </table>
    </div>
  );
}
