import { execFileSync, spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { expect, test } from "@playwright/test";

import { createProject, signIn, waitForEvent } from "./admin.ts";

test.skip(!!spawnSync("flutter", ["--version"]).error, "needs Flutter on the PATH");

test("posthog_flutter: events and the identified person show in the dashboard", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(300_000); // the first run fetches packages and compiles the test
  await signIn(page);
  const token = await createProject(page, "Flutter example");

  const run = Date.now().toString(36);
  execFileSync("flutter", ["test", "test/shop_runner_test.dart"], {
    cwd: fileURLToPath(new URL("../../examples/flutter/", import.meta.url)),
    env: { ...process.env, OXTRAIL_HOST: baseURL, OXTRAIL_TOKEN: token, RUN_ID: run },
    stdio: "pipe",
    timeout: 240_000,
  });
  const email = `flutter-${run}@example.com`;

  await page.getByRole("link", { name: "Events" }).click();
  await waitForEvent(page, "add_to_cart");
  await waitForEvent(page, "$identify");
  await expect(page.getByRole("row", { name: /add_to_cart/ })).toContainText(email);
  await page.getByRole("button", { name: "add_to_cart" }).click();
  await expect(page.getByText("posthog-flutter", { exact: true })).toBeVisible();

  await page.getByRole("link", { name: email }).first().click();
  await expect(page.getByRole("heading", { name: email })).toBeVisible();
  await expect(page.getByText("Identified")).toBeVisible();
});
