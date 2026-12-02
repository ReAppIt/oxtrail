import { type Page, expect } from "@playwright/test";

import { createProject, signIn, test } from "./admin.ts";

/** One OTLP/JSON line from the `convex` service, `secondsAgo` before now. */
function line(body: string, level: string, secondsAgo: number) {
  return {
    timeUnixNano: `${BigInt(Date.now() - secondsAgo * 1_000) * 1_000_000n}`,
    severityText: level,
    body: { stringValue: body },
  };
}

/** Counts the dashboard's log queries from now on. */
function countQueries(page: Page) {
  const counter = { count: 0 };
  page.on("request", (request) => {
    if (request.url().includes("/logs/query/")) counter.count += 1;
  });
  return counter;
}

async function setHidden(page: Page, hidden: boolean) {
  await page.evaluate((value) => {
    Object.defineProperty(document, "hidden", { configurable: true, get: () => value });
    document.dispatchEvent(new Event("visibilitychange"));
  }, hidden);
}

test("logs: live tail shows new lines as they arrive, filtered, without a reload", async ({
  page,
  context,
  baseURL,
}) => {
  await page.setViewportSize({ width: 540, height: 900 });
  await signIn(page);
  const token = await createProject(page, "Live logs");
  await page
    .getByRole("navigation", { name: "Project", exact: true })
    .getByRole("link", { name: "Logs" })
    .click();
  await expect(page.getByText("No logs here")).toBeVisible();

  await page.getByLabel("Level").selectOption("error");
  const live = page.getByRole("button", { name: "Live tail" });
  await live.click();
  await expect(live).toHaveAttribute("aria-pressed", "true");
  const status = page
    .getByRole("status")
    .filter({ hasText: "Live: new lines appear as they arrive" });
  await expect(status).toBeVisible();
  // Gone if the page reloads.
  await page.evaluate(() => Object.assign(window, { liveTailCheck: "same page" }));

  // examples/react logs its failed checkout with posthog-js's captureLog.
  const shop = await context.newPage();
  await shop.addInitScript(() => {
    Object.defineProperty(navigator, "webdriver", { get: () => false });
    Object.defineProperty(navigator, "userAgentData", { get: () => undefined });
  });
  await shop.goto(
    `http://127.0.0.1:5174/?host=${encodeURIComponent(baseURL ?? "")}&token=${token}`,
  );
  await shop.getByRole("button", { name: "Check out" }).click();
  await expect(shop.getByRole("alert")).toHaveText("The payment failed: it was reported.");

  // An exporter's late batch: an error timed ten minutes ago, and a warning the level filter leaves out.
  const exported = await page.request.post("/i/v1/logs", {
    headers: { Authorization: `Bearer ${token}` },
    data: {
      resourceLogs: [
        {
          resource: { attributes: [{ key: "service.name", value: { stringValue: "convex" } }] },
          scopeLogs: [
            {
              logRecords: [
                line("Retry budget exhausted", "ERROR", 600),
                line("Order queue is slow", "WARN", 0),
              ],
            },
          ],
        },
      ],
    },
  });
  expect(exported.status()).toBe(200);

  const logs = page.getByRole("list", { name: "Logs" });
  await expect(logs).toContainText("Payment failed", { timeout: 30_000 });
  await expect(logs).toContainText("Retry budget exhausted", { timeout: 10_000 });
  // Placed by its time, below the checkout's line.
  await expect(logs.getByRole("listitem").last()).toContainText("Retry budget exhausted");
  await expect(logs).not.toContainText("Order queue is slow");
  expect(await page.evaluate(() => Reflect.get(window, "liveTailCheck"))).toBe("same page");
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(
    true,
  );

  // A hidden tab doesn't poll; it picks up again once shown.
  const queries = countQueries(page);
  await setHidden(page, true);
  const hiddenAt = queries.count;
  await page.waitForTimeout(6_000);
  expect(queries.count - hiddenAt).toBeLessThanOrEqual(1);
  const shownAt = queries.count;
  await setHidden(page, false);
  await expect.poll(() => queries.count, { timeout: 10_000 }).toBeGreaterThan(shownAt);

  // Stopping ends the polls; a new search stops a running tail too, as in PostHog.
  await live.click();
  await expect(live).toHaveAttribute("aria-pressed", "false");
  await expect(status).toHaveCount(0);
  const stoppedAt = queries.count;
  await page.waitForTimeout(6_000);
  expect(queries.count).toBe(stoppedAt);
  await live.click();
  await expect(live).toHaveAttribute("aria-pressed", "true");
  await page.getByLabel("Level").selectOption("");
  await expect(live).toHaveAttribute("aria-pressed", "false");
  await expect(logs).toContainText("Order queue is slow");

  await shop.close();
});
