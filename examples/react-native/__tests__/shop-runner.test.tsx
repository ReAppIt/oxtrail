import * as Sentry from "@sentry/react-native";
import { render, screen, userEvent } from "@testing-library/react-native";

import App from "../App";
import { connect, startSentry } from "../src/shop";

const host = process.env.OXTRAIL_HOST;
const token = process.env.OXTRAIL_TOKEN;

/** What the shop sends through PostHog's SDK at least, by event name. */
const SHOP_EVENTS = {
  add_to_cart: 3,
  $screen: 1,
  $exception: 1,
  $identify: 1,
  $create_alias: 1,
  $groupidentify: 1,
};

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
    // posthog-react-native reports every batch Oxtrail accepted, and every batch it gave up on.
    const sent: string[] = [];
    const errors: string[] = [];
    client.on("flush", (messages: { event: string }[]) =>
      sent.push(...messages.map((m) => m.event)),
    );
    client.on("error", (error: unknown) => errors.push(String(error)));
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

    // The e2e proxy at OXTRAIL_DELIVERED keeps Oxtrail unreachable until the shop has captured everything.
    if (process.env.OXTRAIL_DELIVERED) await fetch(process.env.OXTRAIL_DELIVERED);
    // Settles once the queue is sent, after the SDK's own retries; rejects when it gave up on a batch.
    await client.flush().catch((error: unknown) => errors.push(String(error)));
    const missing = Object.entries(SHOP_EVENTS)
      .map(([event, count]) => [event, sent.filter((one) => one === event).length, count] as const)
      .filter(([, got, count]) => got < count);
    if (missing.length > 0) {
      const counts = missing.map(([event, got, count]) => `${event} ${got}/${count}`).join(", ");
      throw new Error(`posthog-react-native delivered ${counts}; its errors: ${errors.join("; ")}`);
    }
    await client.flushLogs();
    await client.shutdown();
    await Sentry.close();
  },
  120_000,
);
