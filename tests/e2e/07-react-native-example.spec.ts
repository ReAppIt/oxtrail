import { execFile } from "node:child_process";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { expect } from "@playwright/test";

import { createProject, signIn, test } from "./admin.ts";
import { expectFlagsReachApp } from "./flags.ts";
import { expectShop, launchedSurvey, tab, unreachableAtFirst } from "./mobile-shop.ts";

test("posthog-react-native and Sentry's React Native SDK: the shop's events, person, group, screens, logs and one error issue show in the dashboard", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(300_000); // a cold run compiles React Native, Expo and both SDKs for Jest
  await signIn(page);
  const token = await createProject(page, "React Native example");
  const dsn =
    (await page.getByRole("region", { name: "Sentry DSN" }).locator("code").textContent()) ?? "";

  const run = Date.now().toString(36);
  const oxtrail = await unreachableAtFirst(baseURL ?? "");
  try {
    await promisify(execFile)(
      process.execPath,
      ["node_modules/jest/bin/jest.js", "--runInBand", "--ci"],
      {
        cwd: fileURLToPath(new URL("../../examples/react-native/", import.meta.url)),
        env: {
          ...process.env,
          OXTRAIL_HOST: oxtrail.url,
          OXTRAIL_TOKEN: token,
          SENTRY_DSN: dsn.trim(),
          RUN_ID: run,
          OXTRAIL_DELIVERED: oxtrail.delivered,
        },
        maxBuffer: 64 * 1024 * 1024,
        timeout: 240_000,
      },
    );
  } finally {
    await oxtrail.close();
  }
  expect(oxtrail.refused()).toBeGreaterThan(0);

  await expectShop(page, {
    platform: "react-native",
    run,
    email: `react-native-${run}@example.com`,
    lib: "posthog-react-native",
    // Jest runs on jest-expo's mocks of expo-device and expo-application.
    os: "mock",
    deviceProperties: [
      "$lib_version",
      "$app_version",
      "$app_build",
      "$os_version",
      "$device_type",
      "$screen_width",
      "$screen_height",
      "$locale",
      "$timezone",
    ],
    sendsNull: true,
    screens: { Cart: 1 },
    service: "react-native-shop",
    late: oxtrail.late(),
  });

  // The same error.stack, parsed alike, and Sentry's user is PostHog's distinct ID: one issue, one user.
  await tab(page, "Errors").click();
  const issue = page.getByRole("row", { name: /Payment provider unreachable/ });
  await expect(async () => {
    await page.reload();
    await expect(issue.getByRole("cell").first()).toHaveText("2", { timeout: 1_000 });
  }).toPass({ timeout: 30_000 });
  await expect(issue.getByRole("cell").nth(1)).toHaveText("1");
  await issue.getByRole("link").click();
  await expect(page.getByRole("heading", { name: "Error", exact: true })).toBeVisible();
  await expect(page.getByRole("list", { name: "Error stack trace" })).toContainText("chargeCard");
});

test("posthog-react-native: a launched survey comes with the remote config", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(180_000); // Jest compiles React Native and the SDK again when its cache is cold
  await signIn(page);
  const token = await createProject(page, "React Native survey");
  const { id } = await launchedSurvey(page);
  await promisify(execFile)(
    process.execPath,
    ["node_modules/jest/bin/jest.js", "--runInBand", "--ci", "--testPathPatterns", "survey-runner"],
    {
      cwd: fileURLToPath(new URL("../../examples/react-native/", import.meta.url)),
      env: { ...process.env, OXTRAIL_HOST: baseURL, OXTRAIL_TOKEN: token, SURVEY_ID: id },
      maxBuffer: 64 * 1024 * 1024,
      timeout: 150_000,
    },
  );
});

test("posthog-react-native: flags made in the portal reach the app, and one turned off there goes off", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(300_000); // two Jest runs, each compiling React Native and the SDK when its cache is cold
  await signIn(page);
  await expectFlagsReachApp(page, baseURL ?? "", {
    name: "React Native",
    property: "plan",
    value: "pro",
    run: async (env) => {
      await promisify(execFile)(
        process.execPath,
        [
          "node_modules/jest/bin/jest.js",
          "--runInBand",
          "--ci",
          "--testPathPatterns",
          "flags-runner",
        ],
        {
          cwd: fileURLToPath(new URL("../../examples/react-native/", import.meta.url)),
          env: { ...process.env, ...env },
          maxBuffer: 64 * 1024 * 1024,
          timeout: 120_000,
        },
      );
    },
  });
});
