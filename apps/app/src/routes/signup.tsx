import { Button } from "@oxtrail/ui/components/button";
import { Link, createFileRoute, redirect, useNavigate } from "@tanstack/react-router";

import { AuthPage, Field, text, useAuthSubmit } from "@/components/auth-form";
import { api } from "@/lib/api";

export const Route = createFileRoute("/signup")({
  head: () => ({ meta: [{ title: "Create an account · Oxtrail" }] }),
  beforeLoad: async () => {
    const state = await api.authState();
    if (state.user) throw redirect({ to: "/" });
    return { first: !state.has_users, open: state.sign_up_open };
  },
  component: SignUp,
});

function SignUp() {
  const { first, open } = Route.useRouteContext();
  const navigate = useNavigate();
  const { pending, onSubmit, errorSummary, fieldError } = useAuthSubmit(
    (form) =>
      api.signUp({
        name: text(form, "name"),
        email: text(form, "email"),
        password: text(form, "password"),
      }),
    () => navigate({ to: "/" }),
  );

  if (!open) {
    return (
      <AuthPage title="Sign-up is closed" intro="Ask an admin of this Oxtrail for an invitation.">
        <Link to="/login" className="text-sm underline underline-offset-4">
          Sign in instead
        </Link>
      </AuthPage>
    );
  }

  return (
    <AuthPage
      title={first ? "Create the admin account" : "Create your account"}
      intro={
        first ? "You're the first person here, so this account will manage Oxtrail." : undefined
      }
    >
      {errorSummary}
      <form className="grid gap-6" onSubmit={onSubmit} noValidate>
        <Field id="name" label="Name" autoComplete="name" required error={fieldError("name")} />
        <Field
          id="email"
          label="Email"
          type="email"
          autoComplete="email"
          required
          error={fieldError("email")}
        />
        <Field
          id="password"
          label="Password"
          type="password"
          autoComplete="new-password"
          hint="12 to 128 characters."
          required
          error={fieldError("password")}
        />
        <Button type="submit" aria-disabled={pending}>
          {pending ? "Creating the account…" : "Create account"}
        </Button>
      </form>
      {first ? null : (
        <p className="mt-6 text-sm">
          Already have an account?{" "}
          <Link to="/login" className="underline underline-offset-4">
            Sign in
          </Link>
        </p>
      )}
    </AuthPage>
  );
}
