import { Link, Outlet, createFileRoute } from "@tanstack/react-router";

const TABS = [
  { to: "/settings/team", label: "Team" },
  { to: "/settings/api-keys", label: "API keys" },
  { to: "/settings/password", label: "Password" },
] as const;

export const Route = createFileRoute("/_app/settings")({
  component: SettingsLayout,
});

function SettingsLayout() {
  return (
    <div className="mx-auto max-w-4xl px-4 py-6">
      <h1 className="text-xl font-semibold">Account</h1>
      <nav aria-label="Account" className="mt-4 flex gap-4 border-b text-sm">
        {TABS.map((tab) => (
          <Link
            key={tab.to}
            to={tab.to}
            className="-mb-px border-b-2 border-transparent pb-2 whitespace-nowrap text-muted-foreground"
            activeProps={{ className: "border-primary text-foreground", "aria-current": "page" }}
          >
            {tab.label}
          </Link>
        ))}
      </nav>
      <div className="mt-6">
        <Outlet />
      </div>
    </div>
  );
}
