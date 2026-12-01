import { Button } from "@oxtrail/ui/components/button";
import { Label } from "@oxtrail/ui/components/label";
import { NativeSelect, NativeSelectOption } from "@oxtrail/ui/components/native-select";
import { useNavigate } from "@tanstack/react-router";

import { Field, text, useAuthSubmit } from "@/components/auth-form";
import { type Dashboard, api } from "@/lib/api";
import { describeQuery } from "@/lib/insights";

/** Saves the query on screen as an insight, optionally on a dashboard, then opens it. */
export function SaveInsight({
  projectId,
  query,
  dashboards,
}: {
  projectId: string;
  query: Record<string, unknown>;
  dashboards: Dashboard[];
}) {
  const navigate = useNavigate();
  let saved = "";
  const { pending, onSubmit, errorSummary, fieldError } = useAuthSubmit(
    async (form) => {
      const dashboard = Number(text(form, "dashboard"));
      const insight = await api.createInsight(projectId, {
        name: text(form, "insight-name").trim() || describeQuery(query),
        query,
        dashboards: dashboard ? [dashboard] : [],
      });
      saved = insight.short_id;
    },
    () =>
      navigate({
        to: "/project/$projectId/insights/$shortId",
        params: { projectId, shortId: saved },
      }),
  );

  return (
    <section aria-labelledby="save-heading" className="grid gap-3 rounded-lg border p-4">
      <h2 id="save-heading" className="font-medium">
        Save as an insight
      </h2>
      {errorSummary}
      <form className="flex flex-wrap items-end gap-3" onSubmit={onSubmit} noValidate>
        <div className="w-64">
          <Field
            id="insight-name"
            label="Name"
            placeholder={describeQuery(query)}
            error={fieldError("name")}
          />
        </div>
        <div className="grid gap-1">
          <Label htmlFor="dashboard">Add to dashboard</Label>
          <NativeSelect id="dashboard" name="dashboard" className="w-56">
            <NativeSelectOption value="">None</NativeSelectOption>
            {dashboards.map((dashboard) => (
              <NativeSelectOption key={dashboard.id} value={String(dashboard.id)}>
                {dashboard.name ?? `Dashboard ${dashboard.id}`}
              </NativeSelectOption>
            ))}
          </NativeSelect>
        </div>
        <Button type="submit" aria-disabled={pending}>
          {pending ? "Saving…" : "Save insight"}
        </Button>
      </form>
    </section>
  );
}
