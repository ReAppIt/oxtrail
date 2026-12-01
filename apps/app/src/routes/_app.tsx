import { Outlet, createFileRoute, redirect } from "@tanstack/react-router";

import Header from "@/components/header";
import { api } from "@/lib/api";

/** Everything behind sign-in. */
export const Route = createFileRoute("/_app")({
  beforeLoad: async () => {
    const state = await api.authState();
    if (!state.user) throw redirect({ to: state.has_users ? "/login" : "/signup" });
    return { user: state.user };
  },
  component: AppLayout,
});

function AppLayout() {
  const { user } = Route.useRouteContext();
  return (
    <div className="grid min-h-svh grid-cols-[minmax(0,1fr)] grid-rows-[auto_1fr]">
      <Header user={user} />
      <main>
        <Outlet />
      </main>
    </div>
  );
}
