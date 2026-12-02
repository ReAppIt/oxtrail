import { execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { type Page, expect, test } from "@playwright/test";

import { createProject, signIn, waitForEvent } from "./admin.ts";

const project = fileURLToPath(new URL("../../examples/android/", import.meta.url));

test.skip(
  process.env.OXTRAIL_DEVICE !== "android",
  "needs an Android emulator: CI's devices workflow sets OXTRAIL_DEVICE=android",
);

function tab(page: Page, name: string) {
  return page.getByRole("navigation", { name: "Project" }).getByRole("link", { name });
}

test("posthog-android and Sentry's Android SDK on an emulator: a recording, and the failed checkout as one issue", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(900_000); // the first build downloads Gradle and the SDK's dependencies
  await signIn(page);
  const token = await createProject(page, "Android replay");
  const shown = await page
    .getByRole("region", { name: "Sentry DSN" })
    .locator("code")
    .textContent();
  await page.getByRole("checkbox", { name: "Record sessions" }).click();
  await expect(page.getByRole("status")).toHaveText("Saved.");

  // The emulator reaches the machine running it at 10.0.2.2.
  const port = new URL(baseURL ?? "http://127.0.0.1:8199").port;
  const dsn = new URL(shown?.trim() ?? "");
  dsn.host = `10.0.2.2:${port}`;
  execFileSync(
    "./gradlew",
    [
      "--quiet",
      ":app:installDebug",
      `-PoxtrailHost=http://10.0.2.2:${port}`,
      `-PoxtrailToken=${token}`,
      `-PsentryDsn=${dsn.href}`,
    ],
    { cwd: project, stdio: "inherit", timeout: 840_000 },
  );
  execFileSync("maestro", ["test", "maestro/shop.yaml"], {
    cwd: project,
    stdio: "inherit",
    timeout: 300_000,
  });

  await tab(page, "Events").click();
  await waitForEvent(page, "add_to_cart");
  await waitForEvent(page, "$identify");

  await tab(page, "Replays").click();
  const row = page.getByRole("row").filter({ hasText: "com.oxtrail.shop.MainActivity" });
  await expect(async () => {
    await page.reload();
    await expect(row).toBeVisible({ timeout: 1_000 });
  }).toPass({ timeout: 120_000 });
  // The recording started anonymously; identify made it the person's.
  await expect(row).toContainText("android-device@example.com");
  await row.getByRole("link").click();
  await expect(page.getByText("posthog-android", { exact: true })).toBeVisible();
  await expect(page.frameLocator(".replay-screen iframe").locator("img").first()).toBeVisible();

  // Both SDKs send the Throwable's own frames, class as module and method as function: one fingerprint.
  await tab(page, "Errors").click();
  const issue = page.getByRole("row", { name: /Payment provider unreachable/ });
  await expect(async () => {
    await page.reload();
    await expect(issue.getByRole("cell").first()).toHaveText("2", { timeout: 1_000 });
  }).toPass({ timeout: 60_000 });
  await issue.getByRole("link").click();
  await expect(
    page.getByRole("heading", { name: "IllegalStateException", exact: true }),
  ).toBeVisible();
  await expect(page.getByRole("list", { name: "IllegalStateException stack trace" })).toContainText(
    "chargeCard",
  );
});
