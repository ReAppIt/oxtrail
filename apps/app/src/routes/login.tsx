import { Button } from "@oxtrail/ui/components/button";
import { Link, createFileRoute, redirect, useNavigate } from "@tanstack/react-router";

import { AuthPage, Field, text, useAuthSubmit } from "@/components/auth-form";
import { api } from "@/lib/api";

export const Route = createFileRoute("/login")({
  head: () => ({ meta: [{ title: "Sign in · Oxtrail" }] }),
  beforeLoad: async () => {
    const state = await api.authState();
    if (state.user) throw redirect({ to: "/" });
    if (!state.has_users) throw redirect({ to: "/signup" });
    return { signUpOpen: state.sign_up_open };
  },
  component: LogIn,
});

function LogIn() {
  const { signUpOpen } = Route.useRouteContext();
  const navigate = useNavigate();
  const { pending, onSubmit, errorSummary } = useAuthSubmit(
    (form) => api.logIn({ email: text(form, "email"), password: text(form, "password") }),
    () => navigate({ to: "/" }),
  );

  return (
    <AuthPage title="Sign in to Oxtrail">
      {errorSummary}
      <form className="grid gap-6" onSubmit={onSubmit} noValidate>
        <Field id="email" label="Email" type="email" autoComplete="username" required />
        <Field
          id="password"
          label="Password"
          type="password"
          autoComplete="current-password"
          required
        />
        <Button type="submit" aria-disabled={pending}>
          {pending ? "Signing in…" : "Sign in"}
        </Button>
      </form>
      {signUpOpen ? (
        <p className="mt-6 text-sm">
          No account yet?{" "}
          <Link to="/signup" className="underline underline-offset-4">
            Create one
          </Link>
        </p>
      ) : null}
    </AuthPage>
  );
}
