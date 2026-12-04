import { connect, loadFlags, reportFlags } from "../src/shop";

const host = process.env.OXTRAIL_HOST;
const token = process.env.OXTRAIL_TOKEN;
const user = process.env.DISTINCT_ID;

/** posthog-react-native in Node: the flags tests/e2e/flags.ts makes, read from OXTRAIL_HOST as DISTINCT_ID. */
(host && token && user ? test : test.skip)(
  "the flags, read as one user and reported",
  async () => {
    const client = connect(host!, token!, { run: "flags" });
    await loadFlags(client, user!);
    reportFlags(client);
    await client.shutdown();
  },
  60_000,
);
