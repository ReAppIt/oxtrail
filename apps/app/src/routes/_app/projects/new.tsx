import { Button } from "@oxtrail/ui/components/button";
import { createFileRoute, useNavigate } from "@tanstack/react-router";

import { Field, text, useAuthSubmit } from "@/components/auth-form";
import { api } from "@/lib/api";

export const Route = createFileRoute("/_app/projects/new")({
  head: () => ({ meta: [{ title: "New project · Oxtrail" }] }),
  component: NewProject,
});

function NewProject() {
  const navigate = useNavigate();
  let created = "";
  const { pending, onSubmit, errorSummary, fieldError } = useAuthSubmit(
    async (form) => {
      created = String((await api.createProject(text(form, "name"))).id);
    },
    () => navigate({ to: "/project/$projectId/settings", params: { projectId: created } }),
  );

  return (
    <div className="mx-auto max-w-sm px-4 py-8">
      <h1 className="text-2xl font-semibold">Create a project</h1>
      <p className="mt-2 text-sm text-muted-foreground">
        A project gets its own token: each app or website you track sends with one.
      </p>
      <div className="mt-6">
        {errorSummary}
        <form className="grid gap-6" onSubmit={onSubmit} noValidate>
          <Field id="name" label="Name" required error={fieldError("name")} />
          <Button type="submit" aria-disabled={pending}>
            {pending ? "Creating…" : "Create project"}
          </Button>
        </form>
      </div>
    </div>
  );
}
