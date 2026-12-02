import { Link, Outlet, createFileRoute } from "@tanstack/react-router";

const TABS = [
  { to: "/settings/team", label: "Team" },
  { to: "/settings/api-keys", label: "API keys" },
  { to: "/settings/password", label: "Password" },
] as const;

export const Route = createFileRoute("/_app/settings")({
  loader: async () => ({ rustLicenses: await hasRustLicenses() }),
  // The binary's files don't change while it runs.
  staleTime: Infinity,
  component: SettingsLayout,
});

/** Whether the binary embeds the Rust crates' notices: the image does, a native build doesn't. */
async function hasRustLicenses() {
  const response = await fetch("/rust-licenses.md", { method: "HEAD" }).catch(() => undefined);
  return !!response?.ok && !!response.headers.get("content-type")?.startsWith("text/plain");
}

function SettingsLayout() {
  const { rustLicenses } = Route.useLoaderData();
  const linkClass = "underline-offset-4 hover:underline";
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
      <div className="mt-10 space-y-1 text-xs text-muted-foreground">
        <p>
          <a href="/licenses.md" target="_blank" rel="noreferrer" className={linkClass}>
            Open-source licenses
          </a>{" "}
          of the packages in this dashboard
        </p>
        {rustLicenses && (
          <p>
            <a href="/rust-licenses.md" target="_blank" rel="noreferrer" className={linkClass}>
              Rust crate licenses
            </a>{" "}
            of the Oxtrail server
          </p>
        )}
      </div>
    </div>
  );
}
