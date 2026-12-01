import { registerRootComponent } from "expo";

import App from "./App";
import { connect } from "./src/shop";

// An Android emulator reaches the host's localhost at 10.0.2.2.
const client = connect(
  process.env.EXPO_PUBLIC_OXTRAIL_HOST ?? "http://10.0.2.2:8000",
  process.env.EXPO_PUBLIC_OXTRAIL_TOKEN ?? "",
  { replay: true },
);

registerRootComponent(() => <App client={client} />);
