import { createFileRoute } from "@tanstack/react-router";

export const Route = createFileRoute("/")({
  component: HomeComponent,
});

function HomeComponent() {
  return (
    <div className="mx-auto max-w-3xl px-4 py-8">
      <h1 className="text-2xl font-semibold">Send events to Oxtrail</h1>
      <p className="mt-2 text-muted-foreground">
        Set your PostHog SDK's host to this address and its API key to a project token from{" "}
        <code>oxtrail project create</code>. Browsing the events here comes next.
      </p>
    </div>
  );
}
