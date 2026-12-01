import { Button } from "@oxtrail/ui/components/button";
import { createFileRoute } from "@tanstack/react-router";
import { useRef, useState } from "react";

import { Field, text, useAuthSubmit } from "@/components/auth-form";
import { api } from "@/lib/api";

export const Route = createFileRoute("/_app/settings/password")({
  head: () => ({ meta: [{ title: "Password · Oxtrail" }] }),
  component: Password,
});

function Password() {
  const form = useRef<HTMLFormElement>(null);
  const [changed, setChanged] = useState(false);
  const { pending, onSubmit, errorSummary, fieldError } = useAuthSubmit(
    async (data) => {
      setChanged(false);
      await api.changePassword({
        current_password: text(data, "current_password"),
        password: text(data, "password"),
      });
    },
    async () => {
      form.current?.reset();
      setChanged(true);
    },
  );

  return (
    <section aria-labelledby="change-password" className="grid max-w-md gap-4">
      <div>
        <h2 id="change-password" className="text-lg font-semibold">
          Change your password
        </h2>
        <p className="mt-1 text-sm text-muted-foreground">
          Every other browser signed in as you is signed out. Your personal API keys keep working.
        </p>
      </div>
      {errorSummary}
      <form ref={form} className="grid gap-4" onSubmit={onSubmit} noValidate>
        <Field
          id="current_password"
          label="Current password"
          type="password"
          autoComplete="current-password"
          required
          error={fieldError("current_password")}
        />
        <Field
          id="password"
          label="New password"
          hint="12 to 128 characters."
          type="password"
          autoComplete="new-password"
          required
          error={fieldError("password")}
        />
        <Button type="submit" className="justify-self-start" aria-disabled={pending}>
          {pending ? "Changing…" : "Change password"}
        </Button>
      </form>
      <p role="status" className="text-sm text-muted-foreground">
        {changed ? "Password changed. Other browsers are signed out." : ""}
      </p>
    </section>
  );
}
