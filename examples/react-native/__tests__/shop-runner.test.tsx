import { render, screen, userEvent } from "@testing-library/react-native";

import App from "../App";
import { connect } from "../src/shop";

const host = process.env.OXTRAIL_HOST;
const token = process.env.OXTRAIL_TOKEN;

/** Taps through the shop in Node (Jest with React Native's preset, no emulator), sending to OXTRAIL_HOST. */
(host && token ? test : test.skip)(
  "the shop, tapped through",
  async () => {
    const run = process.env.RUN_ID ?? Date.now().toString(36);
    const client = connect(host!, token!);
    const user = userEvent.setup();
    await render(<App client={client} />);

    await user.press(screen.getByRole("button", { name: "Add to cart" }));
    await user.type(screen.getByLabelText("Email"), `react-native-${run}@example.com`);
    await user.press(screen.getByRole("button", { name: "Sign in" }));
    await screen.findByText(`Signed in as react-native-${run}@example.com.`);

    await client.flush();
    await client.flushLogs();
    await client.shutdown();
  },
  30_000,
);
