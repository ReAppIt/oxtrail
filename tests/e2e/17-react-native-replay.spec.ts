import { execFileSync } from "node:child_process";
import { delimiter, dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { type Locator, type Page, expect, test } from "@playwright/test";

import { createProject, signIn, waitForEvent, waitForLog } from "./admin.ts";

const project = fileURLToPath(new URL("../../examples/react-native/", import.meta.url));
const email = "react-native-device@example.com";

test.skip(
  process.env.OXTRAIL_DEVICE !== "react-native-android",
  "needs an Android emulator: CI's devices workflow sets OXTRAIL_DEVICE=react-native-android",
);

function tab(page: Page, name: string) {
  return page.getByRole("navigation", { name: "Project" }).getByRole("link", { name });
}

/** Each row's occurrences and users, as the Errors tab lists them. */
function issueCounts(rows: Locator) {
  return rows.evaluateAll((found) =>
    found.map((row) => {
      const cells = row.querySelectorAll("td");
      return { occurrences: Number(cells[0]?.textContent), users: Number(cells[1]?.textContent) };
    }),
  );
}

test("posthog-react-native and Sentry's React Native SDK on an emulator: events, a log, a recording and the failed checkout", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(1_200_000); // a cold build downloads the SDK, the NDK and the dependencies, and compiles C++
  await signIn(page);
  const token = await createProject(page, "React Native replay");
  const shown = await page
    .getByRole("region", { name: "Sentry DSN" })
    .locator("code")
    .textContent();
  await page.getByRole("checkbox", { name: "Record sessions" }).click();
  await expect(page.getByRole("status")).toHaveText("Saved.");

  // The emulator reaches the machine running it at 10.0.2.2; the bundler inlines these values.
  const port = new URL(baseURL ?? "http://127.0.0.1:8199").port;
  const dsn = new URL(shown?.trim() ?? "");
  dsn.host = `10.0.2.2:${port}`;
  const env = {
    ...process.env,
    PATH: `${dirname(process.execPath)}${delimiter}${process.env.PATH}`,
    EXPO_PUBLIC_OXTRAIL_HOST: `http://10.0.2.2:${port}`,
    EXPO_PUBLIC_OXTRAIL_TOKEN: token,
    EXPO_PUBLIC_SENTRY_DSN: dsn.href,
  };
  const sdk = process.env.ANDROID_HOME;
  const adb = sdk ? join(sdk, "platform-tools", "adb") : "adb";
  const abi = execFileSync(adb, ["shell", "getprop", "ro.product.cpu.abi"], { encoding: "utf8" });
  execFileSync(
    process.execPath,
    ["node_modules/expo/bin/cli", "prebuild", "--platform", "android", "--no-install"],
    { cwd: project, env, stdio: "inherit", timeout: 120_000 },
  );
  // Gradle doesn't see the variables change, so the JS bundle is made again every time.
  execFileSync(
    "./gradlew",
    [
      "--quiet",
      ":app:createBundleReleaseJsAndAssets",
      "--rerun",
      ":app:assembleRelease",
      `-PreactNativeArchitectures=${abi.trim()}`,
    ],
    { cwd: join(project, "android"), env, stdio: "inherit", timeout: 1_080_000 },
  );
  execFileSync(adb, ["install", "-r", "android/app/build/outputs/apk/release/app-release.apk"], {
    cwd: project,
    stdio: "inherit",
    timeout: 120_000,
  });
  execFileSync("maestro", ["test", "maestro/shop.yaml"], {
    cwd: project,
    stdio: "inherit",
    timeout: 300_000,
  });

  await tab(page, "Events").click();
  await waitForEvent(page, "add_to_cart");
  await waitForEvent(page, "$identify");
  await waitForLog(page, "Added to cart", "react-native-shop");

  // The recording started anonymously; identify, which has arrived, made it the person's.
  await tab(page, "Replays").click();
  const row = page.getByRole("row").filter({ hasText: email }).first();
  await expect(async () => {
    await page.reload();
    await expect(row).toBeVisible({ timeout: 1_000 });
  }).toPass({ timeout: 120_000 });
  await row.getByRole("link").click();
  // posthog-android records; @posthog/react-native-plugin names posthog-react-native as the sender.
  await expect(page.locator("dt:text-is('Sent by') + dd")).toHaveText("posthog-react-native");
  await expect(page.frameLocator(".replay-screen iframe").locator("img").first()).toBeVisible();

  // Same parser on the same error.stack, Sentry's frames folded at intake: count both reports, in one issue or two.
  await tab(page, "Errors").click();
  const issues = page.getByRole("row").filter({ hasText: "Payment provider unreachable" });
  await expect(async () => {
    await page.reload();
    const counts = await issueCounts(issues);
    expect(counts.reduce((sum, issue) => sum + issue.occurrences, 0)).toBe(2);
    expect(counts.map((issue) => issue.users)).toEqual(counts.map(() => 1));
  }).toPass({ timeout: 60_000 });
  console.log(
    `React Native: the failed checkout's reports are in ${await issues.count()} issue(s)`,
  );
  await issues.first().getByRole("link").click();
  await expect(page.getByRole("heading", { name: "Error", exact: true })).toBeVisible();
  await expect(page.getByRole("list", { name: "Error stack trace" })).toBeVisible();
});
