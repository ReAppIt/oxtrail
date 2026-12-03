import { type Page, expect } from "@playwright/test";

import { createProject, signIn, test } from "./admin.ts";

const WEB_QUERIES = ["WebOverviewQuery", "WebStatsTableQuery"];
const TABLES = ["Pages", "Entry pages", "Referrers", "Browsers", "Devices", "Countries"];
const DETAIL =
  "Web analytics is being rebuilt: 42% of stored events read. It answers again when that is done.";

/** The server's answer to both web queries while it fills its tables: `Failure::Rebuilding` in src/query/mod.rs. */
const REBUILDING = {
  status: 503,
  headers: { "Retry-After": "10" },
  json: { type: "server_error", code: "web_analytics_rebuilding", detail: DETAIL, attr: null },
};

function tab(page: Page, name: string) {
  return page.getByRole("navigation", { name: "Project", exact: true }).getByRole("link", { name });
}

function view(page: Page, name: string) {
  return page.getByRole("navigation", { name: "Web analytics" }).getByRole("link", { name });
}

test("web analytics while its tables are rebuilt: the page says how far, asks every 10 s until they answer, then shows them", async ({
  page,
}) => {
  await signIn(page);
  const token = await createProject(page, "Web rebuilding");
  const project = /\/project\/(\d+)\//.exec(page.url())?.[1];
  const sent = await page.request.post("/i/v0/e/", {
    data: {
      api_key: token,
      event: "$pageview",
      distinct_id: "visitor",
      properties: {
        $current_url: "https://shop.example/cart",
        $pathname: "/cart",
        $session_id: "web-rebuilding-session",
        $browser: "Chrome",
        $device_type: "Desktop",
      },
    },
  });
  expect(sent.ok()).toBe(true);
  // The writer stores events in batches: the real answer has the view before the page is checked.
  await expect
    .poll(
      async () => {
        const answer = await page.request.post(`/api/projects/${project}/query/`, {
          data: {
            query: {
              kind: "WebStatsTableQuery",
              breakdownBy: "Page",
              dateRange: { date_from: "-7d" },
            },
          },
        });
        return JSON.stringify(await answer.json());
      },
      { timeout: 20_000 },
    )
    .toContain('"/cart"');

  let rebuilding = true;
  let asked = 0;
  await page.route(`**/api/projects/${project}/query/`, async (route) => {
    const body = route.request().postDataJSON() as { query?: { kind?: string } } | null;
    if (!WEB_QUERIES.includes(body?.query?.kind ?? "")) return route.fallback();
    asked += 1;
    if (!rebuilding) return route.fallback();
    await route.fulfill(REBUILDING);
  });
  await page.clock.install();
  await page.goto(`/project/${project}/web`);

  // The overview and six tables ask at once; the first 503 is the page's answer.
  const status = page.getByRole("status").filter({ hasText: "being rebuilt" });
  await expect(status).toHaveText(DETAIL);
  await expect(page.getByRole("region", { name: "Overview" })).toHaveCount(0);
  await expect(page.getByRole("table")).toHaveCount(0);
  await expect.poll(() => asked).toBe(7);
  await page.clock.pauseAt((await page.evaluate(() => Date.now())) + 1_000);

  // The same percent twice keeps it asking.
  for (const round of [2, 3]) {
    await page.clock.runFor(10_000);
    await expect.poll(() => asked).toBe(7 * round);
    await expect(status).toHaveText(DETAIL);
  }

  await tab(page, "Events").click();
  await expect(status).toHaveCount(0);
  await page.clock.runFor(30_000);
  expect(asked, "web queries after leaving the page").toBe(21);

  await tab(page, "Web analytics").click();
  await expect(status).toHaveText(DETAIL);
  await expect.poll(() => asked).toBe(28);
  await view(page, "Web vitals").click();
  await expect(page.getByRole("region", { name: "Web vitals" })).toBeVisible();
  await expect(status).toHaveCount(0);
  await page.clock.runFor(30_000);
  expect(asked, "web queries on the Web vitals tab").toBe(28);

  await view(page, "Overview").click();
  await expect(status).toHaveText(DETAIL);
  await expect.poll(() => asked).toBe(35);
  rebuilding = false;
  await page.clock.runFor(10_000);
  await expect.poll(() => asked).toBe(42);
  const overview = page.getByRole("region", { name: "Overview" });
  await expect(overview.getByText("Visitors").locator("..")).toContainText("1");
  for (const table of TABLES) {
    await expect(page.getByRole("heading", { level: 2, name: table, exact: true })).toBeVisible();
  }
  await expect(
    page.getByRole("region", { name: "Pages" }).getByRole("row", { name: /^\/cart/ }),
  ).toBeVisible();
  await expect(status).toHaveCount(0);
  await page.clock.runFor(30_000);
  expect(asked, "web queries once they answered").toBe(42);
});
