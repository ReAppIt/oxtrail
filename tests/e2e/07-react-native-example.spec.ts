import { execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { expect } from "@playwright/test";

import { createProject, signIn, waitForEvent, waitForLog, test } from "./admin.ts";

test("posthog-react-native and Sentry's React Native SDK: events, the person, a log and one error issue show in the dashboard", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(180_000); // a cold run compiles React Native, Expo and both SDKs for Jest
  await signIn(page);
  const token = await createProject(page, "React Native example");
  const dsn =
    (await page.getByRole("region", { name: "Sentry DSN" }).locator("code").textContent()) ?? "";

  const run = Date.now().toString(36);
  execFileSync(process.execPath, ["node_modules/jest/bin/jest.js", "--runInBand", "--ci"], {
    cwd: fileURLToPath(new URL("../../examples/react-native/", import.meta.url)),
    env: {
      ...process.env,
      OXTRAIL_HOST: baseURL,
      OXTRAIL_TOKEN: token,
      SENTRY_DSN: dsn.trim(),
      RUN_ID: run,
    },
    stdio: "pipe",
    timeout: 150_000,
  });
  const email = `react-native-${run}@example.com`;

  await page.getByRole("link", { name: "Events" }).click();
  await waitForEvent(page, "add_to_cart");
  await waitForEvent(page, "$identify");
  await expect(page.getByRole("row", { name: /add_to_cart/ })).toContainText(email);
  await page.getByRole("button", { name: "add_to_cart" }).click();
  await expect(page.getByText("posthog-react-native", { exact: true })).toBeVisible();

  await page.getByRole("link", { name: email }).first().click();
  await expect(page.getByRole("heading", { name: email })).toBeVisible();
  await expect(page.getByText("Identified")).toBeVisible();

  await waitForLog(page, "Added to cart", "react-native-shop");

  // The same error.stack, parsed alike, and Sentry's user is PostHog's distinct ID: one issue, one user.
  await page
    .getByRole("navigation", { name: "Project" })
    .getByRole("link", { name: "Errors" })
    .click();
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
