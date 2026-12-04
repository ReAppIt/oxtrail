import { execFile, spawnSync } from "node:child_process";
import { randomUUID } from "node:crypto";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { type APIRequestContext, expect } from "@playwright/test";

import { createProject, signIn, test } from "./admin.ts";
import { expectFlagsReachApp } from "./flags.ts";
import { expectShop, tab, unreachableAtFirst } from "./mobile-shop.ts";

test.skip(process.platform !== "darwin", "posthog-ios runs on macOS: this runs in CI's macOS job");

const example = fileURLToPath(new URL("../../examples/ios/", import.meta.url));
const exec = promisify(execFile);

/** Runs PostHog's CLI, pinned in examples/react, failing the test unless it exits 0. */
function posthogCli(args: string[], env: NodeJS.ProcessEnv) {
  const result = spawnSync("vp", ["exec", "posthog-cli", ...args], {
    cwd: fileURLToPath(new URL("../../examples/react/", import.meta.url)),
    env: { ...process.env, ...env },
    encoding: "utf8",
  });
  expect(result.status, `posthog-cli ${args.join(" ")}\n${result.stdout}${result.stderr}`).toBe(0);
}

/** Sends `$exception` probes at `main` until the uploaded dSYM resolves one: Oxtrail indexes it after the upload. */
async function untilIndexed(
  request: APIRequestContext,
  {
    token,
    projectId,
    debugId,
    main,
  }: { token: string; projectId: string; debugId: string; main: bigint },
) {
  const image = 0x1_0000_0000n;
  await expect(async () => {
    const frame = {
      platform: "apple",
      module: "shop-runner",
      image_addr: `0x${image.toString(16)}`,
      instruction_addr: `0x${(image + main + 4n).toString(16)}`,
    };
    const sent = await request.post("/batch/", {
      data: {
        api_key: token,
        batch: [
          {
            event: "$exception",
            distinct_id: "dsym-probe",
            uuid: randomUUID(),
            properties: {
              $debug_images: [{ debug_id: debugId, image_addr: frame.image_addr, type: "macho" }],
              $exception_list: [
                { type: "DsymProbe", value: "probe", stacktrace: { type: "raw", frames: [frame] } },
              ],
            },
          },
        ],
      },
    });
    expect(sent.ok()).toBe(true);
    const records = await request.post(
      `/api/projects/${projectId}/error_tracking/stack_frames/batch_get/`,
      {
        data: { symbol_set: debugId },
      },
    );
    expect(((await records.json()) as { results: unknown[] }).results.length).toBeGreaterThan(0);
  }).toPass({ timeout: 120_000 });
}

type Frame = { resolved_name?: string; source?: string; line?: number };
type IssueEvent = {
  properties: { $lib: string; $exception_list: { stacktrace: { frames: Frame[] } }[] };
};

test("posthog-ios and sentry-cocoa: the shop's events, person, group, screens, logs and the failed checkout show in the dashboard", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(600_000); // the first `swift build` builds the package
  await signIn(page);
  const token = await createProject(page, "iOS example");
  const dsn =
    (await page.getByRole("region", { name: "Sentry DSN" }).locator("code").textContent()) ?? "";

  const projectId = /\/project\/(\d+)\//.exec(page.url())?.[1] ?? "";
  expect(projectId).toMatch(/^\d+$/);
  const created = await page.request.post("/api/personal_api_keys/", {
    data: { label: "posthog-cli" },
  });
  const { value: key } = (await created.json()) as { value: string };

  // shop-runner built, its dSYM made by dsymutil and uploaded by PostHog's CLI, as an app's Xcode build would.
  const build = { cwd: example, maxBuffer: 64 * 1024 * 1024, timeout: 540_000 };
  await exec("swift", ["build", "--package-path", ".", "--product", "shop-runner"], build);
  const bin = (
    await exec("swift", ["build", "--package-path", ".", "--show-bin-path"], build)
  ).stdout.trim();
  const dsyms = mkdtempSync(join(tmpdir(), "oxtrail-dsym-"));
  const dsym = join(dsyms, "shop-runner.dSYM");
  let debugId = "";
  try {
    await exec("xcrun", ["dsymutil", join(bin, "shop-runner"), "-o", dsym], build);
    posthogCli(["dsym", "upload", "--directory", dsyms], {
      POSTHOG_CLI_HOST: baseURL ?? "",
      POSTHOG_CLI_API_KEY: key,
      POSTHOG_CLI_PROJECT_ID: projectId,
    });
    debugId =
      /UUID: ([0-9A-F-]{36})/.exec(
        (await exec("xcrun", ["dwarfdump", "--uuid", dsym], build)).stdout,
      )?.[1] ?? "";
  } finally {
    rmSync(dsyms, { recursive: true, force: true });
  }
  const main = /^([0-9a-f]+) T _main$/m.exec(
    (await exec("xcrun", ["nm", join(bin, "shop-runner")], build)).stdout,
  )?.[1];
  expect(debugId).not.toBe("");
  expect(main).toBeDefined();
  await untilIndexed(page.request, {
    token,
    projectId,
    debugId,
    main: BigInt(`0x${main}`) - 0x1_0000_0000n,
  });

  const run = Date.now().toString(36);
  const oxtrail = await unreachableAtFirst(baseURL ?? "");
  try {
    await exec("swift", ["run", "--package-path", ".", "shop-runner"], {
      ...build,
      env: {
        ...process.env,
        OXTRAIL_HOST: oxtrail.url,
        OXTRAIL_TOKEN: token,
        SENTRY_DSN: dsn.trim(),
        RUN_ID: run,
        OXTRAIL_DELIVERED: oxtrail.delivered,
      },
    });
  } finally {
    await oxtrail.close();
  }
  expect(oxtrail.refused()).toBeGreaterThan(0);

  await expectShop(page, {
    platform: "ios",
    run,
    email: `ios-${run}@example.com`,
    lib: "posthog-ios",
    // shop-runner is posthog-ios built for macOS.
    os: "macOS",
    deviceProperties: [
      "$lib_version",
      "$os_version",
      "$device_model",
      "$device_type",
      "$locale",
      "$timezone",
    ],
    sendsNull: false,
    screens: { Cart: 1 },
    service: "ios-shop",
    late: oxtrail.late(),
  });

  // With the dSYM both reports resolve to the same frames: one issue, one user (errors.md §1).
  await tab(page, "Errors").click();
  const issue = page.getByRole("row").filter({ hasText: "Payment provider unreachable" });
  await expect(async () => {
    await page.reload();
    await expect(issue.getByRole("cell").first()).toHaveText("2", { timeout: 1_000 });
  }).toPass({ timeout: 30_000 });
  await expect(issue).toHaveCount(1);
  await expect(issue.getByRole("cell").nth(1)).toHaveText("1");
  await issue.getByRole("link").click();
  await expect(page.getByRole("heading", { name: "PaymentError", exact: true })).toBeVisible();
  await expect(page.getByRole("list", { name: "PaymentError stack trace" })).toContainText(
    /Shop\.checkOut\(\) Shop\.swift:9[78]/,
  );
  const issueId = /\/errors\/([0-9a-f-]{36})/.exec(page.url())?.[1] ?? "";
  const events = await page.request.post(
    `/api/projects/${projectId}/error_tracking/query/issue_events/`,
    {
      data: { issueId, dateRange: { date_from: "-7d" }, limit: 10 },
    },
  );
  const lines = ((await events.json()) as { results: IssueEvent[] }).results.map(
    ({ properties }) => {
      const frame = properties.$exception_list[0].stacktrace.frames.find(
        (found) => found.resolved_name === "Shop.checkOut()",
      );
      return `${properties.$lib} ${frame?.source}:${frame?.line}`;
    },
  );
  expect(lines.sort()).toEqual(["posthog-ios Shop.swift:97", "sentry.cocoa Shop.swift:98"]);
});

test("posthog-ios: flags made in the portal reach the app, and one turned off there goes off", async ({
  page,
  baseURL,
}) => {
  test.setTimeout(600_000); // `swift build` links flags-runner, and builds the package when the shop's run didn't
  await signIn(page);
  const build = { cwd: example, maxBuffer: 64 * 1024 * 1024, timeout: 540_000 };
  await exec("swift", ["build", "--package-path", ".", "--product", "flags-runner"], build);
  await expectFlagsReachApp(page, baseURL ?? "", {
    name: "iOS",
    property: "plan",
    value: "pro",
    run: async (env) => {
      await exec("swift", ["run", "--package-path", ".", "flags-runner"], {
        ...build,
        env: { ...process.env, ...env },
      });
    },
  });
});
