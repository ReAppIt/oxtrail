import * as Sentry from "@sentry/react-native";
import { render, screen, userEvent } from "@testing-library/react-native";

import App from "../App";
import { connect, startSentry } from "../src/shop";

const host = process.env.OXTRAIL_HOST;
const token = process.env.OXTRAIL_TOKEN;

/**
 * Taps through the shop in Node (Jest with React Native's preset, no emulator) as maestro/shop.yaml does on a
 * device, sending to OXTRAIL_HOST tagged with RUN_ID, and its error to SENTRY_DSN through Sentry's JavaScript transport.
 */
(host && token ? test : test.skip)(
  "the shop, tapped through",
  async () => {
    const run = process.env.RUN_ID ?? Date.now().toString(36);
    const email = `react-native-${run}@example.com`;
    const client = connect(host!, token!, { run });
    await startSentry(process.env.SENTRY_DSN ?? "", client);
    const user = userEvent.setup();
    await render(<App client={client} />);
    const tap = (name: string) => user.press(screen.getByRole("button", { name }));

    await tap("Add to cart");
    await tap("View cart");
    await tap("Check out");
    await screen.findByText("The payment failed: it was reported.");
    await user.type(screen.getByLabelText("Email"), email);
    await tap("Sign in");
    await screen.findByText(`Signed in as ${email}.`);
    await tap("Link loyalty card");
    await tap("Shop for a company");
    await tap("Add to cart");
    await tap("Sign out");
    await screen.findByText("Signed out.");
    await tap("Add to cart");
    await screen.findByText("3 in your cart.");

    await client.flush();
    await client.flushLogs();
    await client.shutdown();
    await Sentry.close();
  },
  60_000,
);
