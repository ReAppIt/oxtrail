import { execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { type Page, expect, test } from "@playwright/test";

import { createProject, signIn, waitForEvent, waitForLog } from "./admin.ts";

const example = fileURLToPath(new URL("../../examples/ios/", import.meta.url));
const email = "ios-device@example.com";

test.skip(
  process.env.OXTRAIL_DEVICE !== "ios",
  "needs a booted iOS simulator: CI's devices workflow sets OXTRAIL_DEVICE=ios",
);

function tab(page: Page, name: string) {
  return page.getByRole("navigation", { name: "Project" }).getByRole("link", { name });
}

/** Opens the Errors tab's issue of the failed checkout whose latest report came from `library`. */
async function openPaymentIssue(page: Page, library: string) {
  await tab(page, "Errors").click();
  const issue = page
    .getByRole("row")
    .filter({ hasText: "Payment provider unreachable" })
    .filter({ hasText: library });
  await expect(async () => {
    await page.reload();
    await expect(issue).toBeVisible({ timeout: 1_000 });
  }).toPass({ timeout: 60_000 });
  await expect(issue.getByRole("cell").first()).toHaveText("1");
  await issue.getByRole("link").click();
}

test("posthog-ios and sentry-cocoa on a simulator: events, a log, a recording and the failed checkout", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(1_200_000); // a cold build, and Maestro installing its driver on a fresh simulator
  await signIn(page);
  const token = await createProject(page, "iOS replay");
  const dsn =
    (await page.getByRole("region", { name: "Sentry DSN" }).locator("code").textContent()) ?? "";
  await page.getByRole("checkbox", { name: "Record sessions" }).click();
  await expect(page.getByRole("status")).toHaveText("Saved.");

  // The same build as CI's devices workflow, so there it only checks that the app is up to date.
  execFileSync(
    "xcodebuild",
    [
      "build",
      "-quiet",
      "-project",
      "App/Shop.xcodeproj",
      "-scheme",
      "Shop",
      "-destination",
      "generic/platform=iOS Simulator",
      "-derivedDataPath",
      ".build/xcode",
      `ARCHS=${process.arch === "x64" ? "x86_64" : "arm64"}`,
    ],
    { cwd: example, stdio: "inherit", timeout: 600_000 },
  );
  execFileSync(
    "xcrun",
    ["simctl", "install", "booted", ".build/xcode/Build/Products/Debug-iphonesimulator/Shop.app"],
    { cwd: example, stdio: "inherit", timeout: 120_000 },
  );
  // The simulator shares this machine's network: the app reaches Oxtrail where the browser does.
  execFileSync(
    "maestro",
    [
      "test",
      "-e",
      `OXTRAIL_HOST=${baseURL ?? "http://127.0.0.1:8199"}`,
      "-e",
      `OXTRAIL_TOKEN=${token}`,
      "-e",
      `SENTRY_DSN=${dsn.trim()}`,
      "maestro/shop.yaml",
    ],
    { cwd: example, stdio: "inherit", timeout: 600_000 },
  );

  await tab(page, "Events").click();
  await waitForEvent(page, "add_to_cart");
  await waitForEvent(page, "$identify");
  await waitForLog(page, "Added to cart", "ios-shop");

  // The recording started anonymously; identify, which has arrived, made it the person's.
  await tab(page, "Replays").click();
  const row = page.getByRole("row").filter({ hasText: email }).first();
  await expect(async () => {
    await page.reload();
    await expect(row).toBeVisible({ timeout: 1_000 });
  }).toPass({ timeout: 120_000 });
  await row.getByRole("link").click();
  await expect(page.locator("dt:text-is('Sent by') + dd")).toHaveText("posthog-ios");
  await expect(page.frameLocator(".replay-screen iframe").locator("img").first()).toBeVisible();

  // sentry-cocoa types the error by its domain and sends no exception frames; posthog-ios sends the call stack: two issues.
  await openPaymentIssue(page, "posthog-ios");
  await expect(page.getByRole("heading", { name: "PaymentError", exact: true })).toBeVisible();
  await expect(page.getByRole("list", { name: "PaymentError stack trace" })).toContainText(
    "checkOut",
  );
  await openPaymentIssue(page, "sentry.cocoa");
  await expect(
    page.getByRole("heading", { name: "ShopFeatures.PaymentError", exact: true }),
  ).toBeVisible();
});
