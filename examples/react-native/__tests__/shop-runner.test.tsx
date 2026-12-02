import * as Sentry from "@sentry/react-native";
import { render, screen, userEvent } from "@testing-library/react-native";

import App from "../App";
import { connect, startSentry } from "../src/shop";

const host = process.env.OXTRAIL_HOST;
const token = process.env.OXTRAIL_TOKEN;

/**
 * Taps through the shop in Node (Jest with React Native's preset, no emulator), sending to OXTRAIL_HOST,
 * and its error to SENTRY_DSN through Sentry's JavaScript transport.
 */
(host && token ? test : test.skip)(
  "the shop, tapped through",
  async () => {
    const run = process.env.RUN_ID ?? Date.now().toString(36);
    const client = connect(host!, token!);
    await startSentry(process.env.SENTRY_DSN ?? "", client);
    const user = userEvent.setup();
    await render(<App client={client} />);

    await user.press(screen.getByRole("button", { name: "Add to cart" }));
    await user.press(screen.getByRole("button", { name: "Check out" }));
    await screen.findByText("The payment failed: it was reported.");
    await user.type(screen.getByLabelText("Email"), `react-native-${run}@example.com`);
    await user.press(screen.getByRole("button", { name: "Sign in" }));
    await screen.findByText(`Signed in as react-native-${run}@example.com.`);

    await client.flush();
    await client.flushLogs();
    await client.shutdown();
    await Sentry.close();
  },
  30_000,
);
