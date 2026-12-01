import { HeadContent, Link, Outlet, Scripts, createRootRoute } from "@tanstack/react-router";
import { ThemeProvider } from "next-themes";
import type { ReactNode } from "react";

import appCss from "../index.css?url";
import { REPOSITORY } from "../site";

export const Route = createRootRoute({
  head: () => ({
    meta: [
      { charSet: "utf-8" },
      { name: "viewport", content: "width=device-width, initial-scale=1" },
      { title: "Oxtrail: product analytics, errors and logs in one binary" },
      {
        name: "description",
        content:
          "A self-hosted backend for PostHog's official SDKs: one Rust binary on an embedded database. MIT licensed.",
      },
    ],
    links: [{ rel: "stylesheet", href: appCss }],
  }),
  shellComponent: RootDocument,
  component: Outlet,
  notFoundComponent: NotFound,
});

function RootDocument({ children }: { children: ReactNode }) {
  return (
    // next-themes sets the theme class before the first paint, from the visitor's system setting.
    <html lang="en" suppressHydrationWarning>
      <head>
        <HeadContent />
      </head>
      <body>
        <ThemeProvider
          attribute="class"
          defaultTheme="system"
          enableSystem
          disableTransitionOnChange
        >
          <div className="flex min-h-svh flex-col">
            <header className="border-b">
              <div className="mx-auto flex max-w-5xl items-center justify-between px-4 py-3">
                <Link to="/" className="text-lg font-semibold">
                  Oxtrail
                </Link>
                <a href={REPOSITORY} className="text-sm underline-offset-4 hover:underline">
                  GitHub
                </a>
              </div>
            </header>
            <main className="flex-1">{children}</main>
            <footer className="border-t">
              <div className="mx-auto max-w-5xl px-4 py-6 text-sm text-muted-foreground">
                <p>
                  MIT licensed.{" "}
                  <a href={REPOSITORY} className="underline underline-offset-4">
                    Source on GitHub
                  </a>
                  .
                </p>
                <p className="mt-2">
                  Oxtrail is not affiliated with PostHog. “PostHog” is a trademark of PostHog Inc.
                </p>
              </div>
            </footer>
          </div>
        </ThemeProvider>
        <Scripts />
      </body>
    </html>
  );
}

function NotFound() {
  return (
    <div className="mx-auto max-w-5xl px-4 py-16">
      <h1 className="text-2xl font-semibold">Page not found</h1>
      <p className="mt-2">
        <Link to="/" className="underline underline-offset-4">
          Go to the start page
        </Link>
      </p>
    </div>
  );
}
