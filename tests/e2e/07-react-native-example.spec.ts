import { execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { expect, test } from "@playwright/test";

import { createProject, signIn, waitForEvent, waitForLog } from "./admin.ts";

test("posthog-react-native: events, the identified person and a log show in the dashboard", async ({
  page,
  baseURL,
}) => {
  await signIn(page);
  const token = await createProject(page, "React Native example");

  const run = Date.now().toString(36);
  execFileSync(process.execPath, ["node_modules/jest/bin/jest.js", "--runInBand", "--ci"], {
    cwd: fileURLToPath(new URL("../../examples/react-native/", import.meta.url)),
    env: { ...process.env, OXTRAIL_HOST: baseURL, OXTRAIL_TOKEN: token, RUN_ID: run },
    stdio: "pipe",
    timeout: 120_000,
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
});
