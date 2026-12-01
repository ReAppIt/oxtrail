import { execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { expect, test } from "@playwright/test";

import { createProject, signIn, waitForEvent, waitForLog } from "./admin.ts";

test.skip(process.platform !== "darwin", "posthog-ios runs on macOS: this runs in CI's macOS job");

test("posthog-ios: events, the identified person and a log show in the dashboard", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(600_000); // the first `swift run` builds the package
  await signIn(page);
  const token = await createProject(page, "iOS example");

  const run = Date.now().toString(36);
  execFileSync("swift", ["run", "--package-path", ".", "shop-runner"], {
    cwd: fileURLToPath(new URL("../../examples/ios/", import.meta.url)),
    env: { ...process.env, OXTRAIL_HOST: baseURL, OXTRAIL_TOKEN: token, RUN_ID: run },
    stdio: "pipe",
    timeout: 540_000,
  });
  const email = `ios-${run}@example.com`;

  await page.getByRole("link", { name: "Events" }).click();
  await waitForEvent(page, "add_to_cart");
  await waitForEvent(page, "$identify");
  // add_to_cart came before identify, anonymously, and now belongs to the person.
  await expect(page.getByRole("row", { name: /add_to_cart/ })).toContainText(email);
  await page.getByRole("button", { name: "add_to_cart" }).click();
  await expect(page.getByText("$lib", { exact: true })).toBeVisible();
  await expect(page.getByText("posthog-ios", { exact: true })).toBeVisible();

  await page.getByRole("link", { name: email }).first().click();
  await expect(page.getByRole("heading", { name: email })).toBeVisible();
  await expect(page.getByText("Identified")).toBeVisible();

  await waitForLog(page, "Added to cart", "ios-shop");
});
