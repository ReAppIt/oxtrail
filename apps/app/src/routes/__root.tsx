import { Toaster } from "@oxtrail/ui/components/sonner";
import { HeadContent, Link, Outlet, createRootRouteWithContext } from "@tanstack/react-router";
import { TanStackRouterDevtools } from "@tanstack/react-router-devtools";

import { ThemeProvider } from "@/components/theme-provider";

import "../index.css";

export interface RouterAppContext {}

export const Route = createRootRouteWithContext<RouterAppContext>()({
  component: RootComponent,
  notFoundComponent: NotFound,
  errorComponent: Unreachable,
  head: () => ({
    meta: [
      { title: "Oxtrail" },
      { name: "description", content: "Product analytics, errors and logs from PostHog's SDKs." },
    ],
  }),
});

function RootComponent() {
  return (
    <>
      <HeadContent />
      <ThemeProvider
        attribute="class"
        defaultTheme="system"
        disableTransitionOnChange
        storageKey="oxtrail-theme"
      >
        <Outlet />
        <Toaster richColors />
      </ThemeProvider>
      <TanStackRouterDevtools position="bottom-left" />
    </>
  );
}

function Unreachable() {
  return (
    <main className="mx-auto max-w-3xl px-4 py-8">
      <h1 className="text-2xl font-semibold">Oxtrail can't be reached</h1>
      <p className="mt-2">
        Check that the server is running, then{" "}
        <button
          type="button"
          onClick={() => window.location.reload()}
          className="underline underline-offset-4"
        >
          try again
        </button>
        .
      </p>
    </main>
  );
}

function NotFound() {
  return (
    <main className="mx-auto max-w-3xl px-4 py-8">
      <h1 className="text-2xl font-semibold">Page not found</h1>
      <p className="mt-2">
        <Link to="/" className="underline underline-offset-4">
          Go to the start page
        </Link>
      </p>
    </main>
  );
}
