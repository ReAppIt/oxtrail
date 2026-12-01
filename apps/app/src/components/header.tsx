import { Link } from "@tanstack/react-router";

import { ModeToggle } from "./mode-toggle";

export default function Header() {
  return (
    <header className="flex items-center justify-between border-b px-4 py-2">
      <Link to="/" className="text-lg font-semibold">
        Oxtrail
      </Link>
      <ModeToggle />
    </header>
  );
}
