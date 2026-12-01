import { Button } from "@oxtrail/ui/components/button";
import { createFileRoute, useRouter } from "@tanstack/react-router";
import { useState } from "react";

import { Field, text, useAuthSubmit } from "@/components/auth-form";
import { CopyButton } from "@/components/copy-button";
import { api } from "@/lib/api";
import { formatTime } from "@/lib/format";

export const Route = createFileRoute("/_app/settings/api-keys")({
  head: () => ({ meta: [{ title: "API keys · Oxtrail" }] }),
  loader: async () => (await api.apiKeys()).results,
  component: ApiKeys,
});

function ApiKeys() {
  const keys = Route.useLoaderData();
  const router = useRouter();
  const [created, setCreated] = useState<string>();
  const { pending, onSubmit, errorSummary, fieldError } = useAuthSubmit(
    async (form) => {
      setCreated((await api.createApiKey(text(form, "label"))).value);
    },
    () => router.invalidate(),
  );

  async function remove(id: string) {
    await api.deleteApiKey(id);
    await router.invalidate();
  }

  return (
    <div className="grid gap-10">
      <section aria-labelledby="new-key" className="grid max-w-md gap-4">
        <div>
          <h2 id="new-key" className="text-lg font-semibold">
            Create a personal API key
          </h2>
          <p className="mt-1 text-sm text-muted-foreground">
            It signs API requests in as you, as PostHog's personal API keys do: send it as{" "}
            <code>Authorization: Bearer</code>.
          </p>
        </div>
        {errorSummary}
        <form className="grid gap-4" onSubmit={onSubmit} noValidate>
          <Field
            id="label"
            label="Label"
            hint="What it's for, such as “MCP”."
            required
            error={fieldError("label")}
          />
          <Button type="submit" className="justify-self-start" aria-disabled={pending}>
            {pending ? "Creating…" : "Create key"}
          </Button>
        </form>
        {created ? (
          <div className="grid gap-2 rounded-lg border p-3 text-sm">
            <p>Copy it now: it won't be shown again.</p>
            <code className="block bg-muted px-2 py-1 text-xs break-all">{created}</code>
            <div>
              <CopyButton text={created} label="Copy key" />
            </div>
          </div>
        ) : null}
      </section>

      <section aria-labelledby="keys">
        <h2 id="keys" className="text-lg font-semibold">
          Your keys
        </h2>
        {keys.length === 0 ? (
          <p className="mt-2 text-sm text-muted-foreground">No keys yet.</p>
        ) : (
          <ul className="mt-3 grid gap-3 text-sm">
            {keys.map((key) => (
              <li key={key.id} className="flex flex-wrap items-center gap-3">
                <span className="font-medium">{key.label}</span>
                <code className="text-xs text-muted-foreground">{key.mask_value}</code>
                <span className="text-muted-foreground">
                  {key.last_used_at ? (
                    <>
                      last used{" "}
                      <time dateTime={key.last_used_at}>{formatTime(key.last_used_at)}</time>
                    </>
                  ) : (
                    "never used"
                  )}
                </span>
                <Button variant="outline" onClick={() => remove(key.id)}>
                  Delete<span className="sr-only"> the key {key.label}</span>
                </Button>
              </li>
            ))}
          </ul>
        )}
      </section>
    </div>
  );
}
