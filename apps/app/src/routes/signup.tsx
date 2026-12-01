import { Button } from "@oxtrail/ui/components/button";
import { Link, createFileRoute, redirect, useNavigate } from "@tanstack/react-router";

import { AuthPage, Field, text, useAuthSubmit } from "@/components/auth-form";
import { ApiError, api } from "@/lib/api";

export const Route = createFileRoute("/signup")({
  head: () => ({ meta: [{ title: "Create an account · Oxtrail" }] }),
  validateSearch: (search: Record<string, unknown>): { invite?: string } => ({
    invite: typeof search.invite === "string" && search.invite ? search.invite : undefined,
  }),
  beforeLoad: async ({ search }) => {
    const state = await api.authState();
    if (state.user) throw redirect({ to: "/" });
    let invitedEmail: string | undefined;
    let inviteProblem: string | undefined;
    if (search.invite) {
      try {
        invitedEmail = (await api.checkInvite(search.invite)).email;
      } catch (error) {
        if (!(error instanceof ApiError)) throw error;
        inviteProblem = error.message;
      }
    }
    return { first: !state.has_users, open: state.sign_up_open, invitedEmail, inviteProblem };
  },
  component: SignUp,
});

function SignUp() {
  const { first, open, invitedEmail, inviteProblem } = Route.useRouteContext();
  const { invite } = Route.useSearch();
  const navigate = useNavigate();
  const { pending, onSubmit, errorSummary, fieldError } = useAuthSubmit(
    (form) =>
      api.signUp({
        name: text(form, "name"),
        email: invitedEmail ?? text(form, "email"),
        password: text(form, "password"),
        invite: invitedEmail ? invite : undefined,
      }),
    () => navigate({ to: "/" }),
  );

  if (inviteProblem) {
    return (
      <AuthPage title="This invitation can't be used" intro={inviteProblem}>
        <Link to="/login" className="text-sm underline underline-offset-4">
          Sign in instead
        </Link>
      </AuthPage>
    );
  }

  if (!open && !invitedEmail) {
    return (
      <AuthPage title="Sign-up is closed" intro="Ask an admin of this Oxtrail for an invitation.">
        <Link to="/login" className="text-sm underline underline-offset-4">
          Sign in instead
        </Link>
      </AuthPage>
    );
  }

  const title = invitedEmail
    ? "Join Oxtrail"
    : first
      ? "Create the admin account"
      : "Create your account";
  const intro = invitedEmail
    ? `You were invited as ${invitedEmail}.`
    : first
      ? "You're the first person here, so this account will manage Oxtrail."
      : undefined;

  return (
    <AuthPage title={title} intro={intro}>
      {errorSummary}
      <form className="grid gap-6" onSubmit={onSubmit} noValidate>
        <Field id="name" label="Name" autoComplete="name" required error={fieldError("name")} />
        <Field
          id="email"
          label="Email"
          type="email"
          autoComplete="email"
          required
          readOnly={Boolean(invitedEmail)}
          defaultValue={invitedEmail}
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
