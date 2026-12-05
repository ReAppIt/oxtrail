import { registerRootComponent } from "expo";

import App from "./App";
import { connect, startSentry } from "./src/shop";

// An Android emulator reaches the host's localhost at 10.0.2.2.
const client = connect(
  process.env.EXPO_PUBLIC_OXTRAIL_HOST ?? "http://10.0.2.2:8000",
  process.env.EXPO_PUBLIC_OXTRAIL_TOKEN ?? "",
  { run: process.env.EXPO_PUBLIC_RUN_ID ?? "manual", replay: true },
);

void startSentry(process.env.EXPO_PUBLIC_SENTRY_DSN ?? "", client);

registerRootComponent(() => <App client={client} flagsUser={process.env.EXPO_PUBLIC_FLAGS_USER} />);
