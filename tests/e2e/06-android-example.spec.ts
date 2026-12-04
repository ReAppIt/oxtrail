import { execFile } from "node:child_process";
import { existsSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { expect } from "@playwright/test";

import { createProject, signIn, test } from "./admin.ts";
import { expectFlagsReachApp } from "./flags.ts";
import { expectShop, launchedSurvey, tab, unreachableAtFirst } from "./mobile-shop.ts";

const androidProject = fileURLToPath(new URL("../../examples/android/", import.meta.url));

test.skip(
  !process.env.ANDROID_HOME && !existsSync(`${androidProject}local.properties`),
  "needs the Android SDK: set ANDROID_HOME",
);

test(
  "posthog-android and Sentry's Android SDK: the shop's events, person, group, screens, logs and one error issue show in the dashboard",
  { tag: "@robolectric" },
  async ({ page, baseURL }) => {
    test.setTimeout(900_000); // the first run downloads Gradle, the SDK's dependencies and Robolectric's Android
    await signIn(page);
    const token = await createProject(page, "Android example");
    const dsn =
      (await page.getByRole("region", { name: "Sentry DSN" }).locator("code").textContent()) ?? "";

    const run = Date.now().toString(36);
    const oxtrail = await unreachableAtFirst(baseURL ?? "");
    try {
      await promisify(execFile)(
        process.platform === "win32" ? "gradlew.bat" : "./gradlew",
        ["--quiet", ":app:testDebugUnitTest", "--tests", "com.oxtrail.shop.ShopRunner"],
        {
          cwd: androidProject,
          env: {
            ...process.env,
            OXTRAIL_HOST: oxtrail.url,
            OXTRAIL_TOKEN: token,
            SENTRY_DSN: dsn.trim(),
            RUN_ID: run,
            OXTRAIL_DELIVERED: oxtrail.delivered,
          },
          maxBuffer: 64 * 1024 * 1024,
          timeout: 840_000,
        },
      );
    } finally {
      await oxtrail.close();
    }
    expect(oxtrail.refused()).toBeGreaterThan(0);

    await expectShop(page, {
      platform: "android",
      run,
      email: `android-${run}@example.com`,
      lib: "posthog-android",
      os: "Android",
      deviceProperties: [
        "$lib_version",
        "$app_version",
        "$app_build",
        "$os_version",
        "$device_model",
        "$screen_width",
        "$screen_height",
        "$locale",
        "$timezone",
      ],
      sendsNull: false,
      // Robolectric starts the activity, which posthog-android names as a screen.
      screens: { Cart: 1, MainActivity: 1 },
      service: "android-shop",
      late: oxtrail.late(),
    });

    // Both SDKs send the Throwable's own frames, and Sentry's user is PostHog's distinct ID: one issue, one user.
    await tab(page, "Errors").click();
    const issue = page.getByRole("row", { name: /Payment provider unreachable/ });
    await expect(async () => {
      await page.reload();
      await expect(issue.getByRole("cell").first()).toHaveText("2", { timeout: 1_000 });
    }).toPass({ timeout: 30_000 });
    await expect(issue.getByRole("cell").nth(1)).toHaveText("1");
    await issue.getByRole("link").click();
    await expect(
      page.getByRole("heading", { name: "IllegalStateException", exact: true }),
    ).toBeVisible();
    await expect(
      page.getByRole("list", { name: "IllegalStateException stack trace" }),
    ).toContainText("chargeCard");
  },
);

test(
  "posthog-android: a launched survey reaches a surveys delegate, and its answers show in the survey's results",
  { tag: "@robolectric" },
  async ({ page, baseURL }) => {
    test.setTimeout(600_000); // a Gradle run, warm after the shop's, cold without it
    await signIn(page);
    const token = await createProject(page, "Android survey");
    const { project, id } = await launchedSurvey(page);

    const oxtrail = await unreachableAtFirst(baseURL ?? "", {
      logs: false,
      sends: { "survey shown": 1, "survey sent": 1 },
    });
    try {
      await promisify(execFile)(
        process.platform === "win32" ? "gradlew.bat" : "./gradlew",
        ["--quiet", ":app:testDebugUnitTest", "--tests", "com.oxtrail.shop.SurveyRunner"],
        {
          cwd: androidProject,
          env: {
            ...process.env,
            OXTRAIL_HOST: oxtrail.url,
            OXTRAIL_TOKEN: token,
            SURVEY_ID: id,
            SURVEY_ANSWER: "A darker mug",
            OXTRAIL_DELIVERED: oxtrail.delivered,
          },
          maxBuffer: 64 * 1024 * 1024,
          timeout: 540_000,
        },
      );
    } finally {
      await oxtrail.close();
    }

    await page.goto(`/project/${project}/surveys/${id}`);
    const total = (term: string) =>
      page
        .locator("dl > div")
        .filter({ has: page.getByRole("term").getByText(term, { exact: true }) });
    await expect(async () => {
      await page.reload();
      await expect(total("Sent")).toContainText("1 person", { timeout: 1_000 });
    }).toPass({ timeout: 30_000 });
    await expect(total("Shown")).toContainText("1 person");
    await expect(
      page
        .getByRole("region", { name: "Answers to question 1" })
        .getByRole("row", { name: /^4 / })
        .getByRole("cell"),
    ).toHaveText(["", "1", "100%"]);
    await expect(
      page.getByRole("list", { name: "Answers to question 2, newest first" }),
    ).toContainText("A darker mug");
  },
);

test(
  "posthog-android: flags made in the portal reach the app, and one turned off there goes off",
  { tag: "@robolectric" },
  async ({ page, baseURL }) => {
    test.setTimeout(900_000); // two Gradle runs, warm after the shop's, cold without it
    await signIn(page);
    await expectFlagsReachApp(page, baseURL ?? "", {
      name: "Android",
      property: "plan",
      value: "pro",
      run: async (env) => {
        await promisify(execFile)(
          process.platform === "win32" ? "gradlew.bat" : "./gradlew",
          ["--quiet", ":app:testDebugUnitTest", "--tests", "com.oxtrail.shop.FlagsRunner"],
          {
            cwd: androidProject,
            env: { ...process.env, ...env },
            maxBuffer: 64 * 1024 * 1024,
            timeout: 420_000,
          },
        );
      },
    });
  },
);
