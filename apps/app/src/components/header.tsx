import { Button } from "@oxtrail/ui/components/button";
import { Link, useNavigate } from "@tanstack/react-router";

import { type User, api } from "@/lib/api";

import { ModeToggle } from "./mode-toggle";

export default function Header({ user }: { user: User }) {
  const navigate = useNavigate();

  async function signOut() {
    await api.logOut();
    await navigate({ to: "/login" });
  }

  return (
    <header className="flex items-center justify-between gap-4 border-b px-4 py-2">
      <Link to="/" className="text-lg font-semibold">
        Oxtrail
      </Link>
      <div className="flex items-center gap-2">
        <span className="truncate text-sm text-muted-foreground">{user.name}</span>
        <Link to="/settings" className="text-sm underline-offset-4 hover:underline">
          Account
        </Link>
        <Button variant="outline" onClick={signOut}>
          Sign out
        </Button>
        <ModeToggle />
      </div>
    </header>
  );
}
