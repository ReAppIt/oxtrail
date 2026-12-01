import { Button } from "@oxtrail/ui/components/button";
import { createFileRoute, useRouter } from "@tanstack/react-router";
import { useState } from "react";

import { Field, text, useAuthSubmit } from "@/components/auth-form";
import { CopyButton } from "@/components/copy-button";
import { api } from "@/lib/api";
import { formatTime } from "@/lib/format";

export const Route = createFileRoute("/_app/settings/team")({
  head: () => ({ meta: [{ title: "Team · Oxtrail" }] }),
  loader: async ({ context }) => {
    const users = (await api.users()).results;
    const invites = context.user.is_admin ? (await api.invites()).results : [];
    return { users, invites };
  },
  component: Team,
});

function Team() {
  const { users, invites } = Route.useLoaderData();
  const { user } = Route.useRouteContext();
  const router = useRouter();
  const [link, setLink] = useState<{ email: string; url: string }>();
  const { pending, onSubmit, errorSummary, fieldError } = useAuthSubmit(
    async (form) => {
      const invite = await api.invite(text(form, "email"));
      setLink({ email: invite.email, url: `${window.location.origin}${invite.url ?? ""}` });
    },
    () => router.invalidate(),
  );

  async function revoke(id: string) {
    await api.revokeInvite(id);
    await router.invalidate();
  }

  return (
    <div className="grid gap-10">
      <section aria-labelledby="people">
        <h2 id="people" className="text-lg font-semibold">
          People
        </h2>
        <ul className="mt-3 grid gap-2 text-sm">
          {users.map((person) => (
            <li key={person.id}>
              <span className="font-medium">{person.name}</span>{" "}
              <span className="text-muted-foreground">{person.email}</span>
              {person.is_admin ? <span className="ml-2 text-xs text-primary">Admin</span> : null}
            </li>
          ))}
        </ul>
      </section>

      {user.is_admin ? (
        <section aria-labelledby="invite" className="grid max-w-md gap-4">
          <div>
            <h2 id="invite" className="text-lg font-semibold">
              Invite someone
            </h2>
            <p className="mt-1 text-sm text-muted-foreground">
              You get a link to send them. It works once, for 7 days, for this email only.
            </p>
          </div>
          {errorSummary}
          <form className="grid gap-4" onSubmit={onSubmit} noValidate>
            <Field id="email" label="Email" type="email" required error={fieldError("email")} />
            <Button type="submit" className="justify-self-start" aria-disabled={pending}>
              {pending ? "Creating the link…" : "Create invitation link"}
            </Button>
          </form>
          {link ? (
            <div className="grid gap-2 border p-3 text-sm">
              <p>Send this link to {link.email}. It won't be shown again.</p>
              <code className="block bg-muted px-2 py-1 text-xs break-all">{link.url}</code>
              <div>
                <CopyButton text={link.url} label="Copy link" />
              </div>
            </div>
          ) : null}
          {invites.length > 0 ? (
            <div>
              <h3 className="text-sm font-semibold">Pending invitations</h3>
              <ul className="mt-2 grid gap-2 text-sm">
                {invites.map((invite) => (
                  <li key={invite.id} className="flex flex-wrap items-center gap-3">
                    <span>{invite.email}</span>
                    <span className="text-muted-foreground">
                      until{" "}
                      <time dateTime={invite.expires_at}>{formatTime(invite.expires_at)}</time>
                    </span>
                    <Button variant="outline" onClick={() => revoke(invite.id)}>
                      Revoke<span className="sr-only"> the invitation for {invite.email}</span>
                    </Button>
                  </li>
                ))}
              </ul>
            </div>
          ) : null}
        </section>
      ) : null}
    </div>
  );
}
