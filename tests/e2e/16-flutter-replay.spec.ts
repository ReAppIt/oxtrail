import { execFileSync } from "node:child_process";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { type Page, expect, test } from "@playwright/test";

import { createProject, signIn, waitForEvent, waitForLog } from "./admin.ts";

const project = fileURLToPath(new URL("../../examples/flutter/", import.meta.url));
const email = "flutter-device@example.com";

test.skip(
  process.env.OXTRAIL_DEVICE !== "flutter-android",
  "needs an Android emulator: CI's devices workflow sets OXTRAIL_DEVICE=flutter-android",
);

function tab(page: Page, name: string) {
  return page.getByRole("navigation", { name: "Project" }).getByRole("link", { name });
}

test("posthog_flutter on an emulator: its events, its log, and its screenshots as a recording", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(900_000); // a cold build downloads Gradle, the SDK's dependencies and Flutter's engine
  await signIn(page);
  const token = await createProject(page, "Flutter replay");
  await page.getByRole("checkbox", { name: "Record sessions" }).click();
  await expect(page.getByRole("status")).toHaveText("Saved.");

  // The emulator reaches the machine running it at 10.0.2.2.
  const port = new URL(baseURL ?? "http://127.0.0.1:8199").port;
  execFileSync(
    "flutter",
    [
      "build",
      "apk",
      "--debug",
      "--target-platform=android-x64",
      `--dart-define=OXTRAIL_HOST=http://10.0.2.2:${port}`,
      `--dart-define=OXTRAIL_TOKEN=${token}`,
    ],
    { cwd: project, stdio: "inherit", timeout: 840_000 },
  );
  const sdk = process.env.ANDROID_HOME;
  execFileSync(
    sdk ? join(sdk, "platform-tools", "adb") : "adb",
    ["install", "-r", "build/app/outputs/flutter-apk/app-debug.apk"],
    { cwd: project, stdio: "inherit", timeout: 120_000 },
  );
  execFileSync("maestro", ["test", "maestro/shop.yaml"], {
    cwd: project,
    stdio: "inherit",
    timeout: 300_000,
  });

  await tab(page, "Events").click();
  await waitForEvent(page, "add_to_cart");
  await waitForEvent(page, "$identify");
  await waitForLog(page, "Added to cart", "flutter-shop");

  // The recording started anonymously; identify, which has arrived, made it the person's.
  await tab(page, "Replays").click();
  const row = page.getByRole("row").filter({ hasText: email }).first();
  await expect(async () => {
    await page.reload();
    await expect(row).toBeVisible({ timeout: 1_000 });
  }).toPass({ timeout: 120_000 });
  await row.getByRole("link").click();
  await expect(page.locator("dt:text-is('Sent by') + dd")).toHaveText(/^posthog-/);
  await expect(page.frameLocator(".replay-screen iframe").locator("img").first()).toBeVisible();
});
