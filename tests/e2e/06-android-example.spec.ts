import { execFileSync } from "node:child_process";
import { existsSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { expect, test } from "@playwright/test";

import { createProject, signIn, waitForEvent, waitForLog } from "./admin.ts";

const project = fileURLToPath(new URL("../../examples/android/", import.meta.url));

test.skip(
  !process.env.ANDROID_HOME && !existsSync(`${project}local.properties`),
  "needs the Android SDK: set ANDROID_HOME",
);

test("posthog-android: events, the identified person and a log show in the dashboard", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(900_000); // the first run downloads Gradle, the SDK's dependencies and Robolectric's Android
  await signIn(page);
  const token = await createProject(page, "Android example");

  const run = Date.now().toString(36);
  const gradlew = process.platform === "win32" ? "gradlew.bat" : "./gradlew";
  execFileSync(
    gradlew,
    ["--quiet", ":app:testDebugUnitTest", "--tests", "com.oxtrail.shop.ShopRunner"],
    {
      cwd: project,
      env: { ...process.env, OXTRAIL_HOST: baseURL, OXTRAIL_TOKEN: token, RUN_ID: run },
      stdio: "pipe",
      timeout: 840_000,
    },
  );
  const email = `android-${run}@example.com`;

  await page.getByRole("link", { name: "Events" }).click();
  await waitForEvent(page, "add_to_cart");
  await waitForEvent(page, "$identify");
  await expect(page.getByRole("row", { name: /add_to_cart/ })).toContainText(email);
  await page.getByRole("button", { name: "add_to_cart" }).click();
  await expect(page.getByText("posthog-android", { exact: true })).toBeVisible();
  await expect(page.getByText("Android", { exact: true }).first()).toBeVisible();

  await page.getByRole("link", { name: email }).first().click();
  await expect(page.getByRole("heading", { name: email })).toBeVisible();
  await expect(page.getByText("Identified")).toBeVisible();

  await waitForLog(page, "Added to cart", "android-shop");
});
