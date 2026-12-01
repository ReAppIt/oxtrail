import { type Page, expect } from "@playwright/test";

import { createProject, signIn, test } from "./admin.ts";

function tab(page: Page, name: string) {
  return page.getByRole("navigation", { name: "Project" }).getByRole("link", { name });
}

test("logs: posthog-js captureLog and an OTLP exporter, read in the Logs tab", async ({
  page,
  context,
  baseURL,
}) => {
  await signIn(page);
  const token = await createProject(page, "Logs");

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

  // OTLP/JSON with a Bearer token, as Convex's PostHog log stream sends.
  const nanos = `${BigInt(Date.now()) * 1_000_000n}`;
  const exported = await page.request.post("/i/v1/logs", {
    headers: { Authorization: `Bearer ${token}` },
    data: {
      resourceLogs: [
        {
          resource: { attributes: [{ key: "service.name", value: { stringValue: "convex" } }] },
          scopeLogs: [
            {
              logRecords: [
                {
                  timeUnixNano: nanos,
                  severityText: "WARN",
                  body: { stringValue: "Order queue is slow" },
                  attributes: [{ key: "function", value: { stringValue: "orders:place" } }],
                },
              ],
            },
          ],
        },
      ],
    },
  });
  expect(exported.status()).toBe(200);

  await tab(page, "Logs").click();
  const logs = page.getByRole("list", { name: "Logs" });
  await expect(async () => {
    await page.reload();
    await expect(logs).toContainText("Payment failed", { timeout: 1_000 });
  }).toPass({ timeout: 30_000 });
  await expect(logs).toContainText("Order queue is slow");

  await page.getByLabel("Level").selectOption("error");
  await expect(logs).toContainText("Payment failed");
  await expect(logs).not.toContainText("Order queue is slow");

  await page.getByLabel("Level").selectOption("");
  await page.getByLabel("Service").selectOption("convex");
  await expect(logs.getByRole("listitem")).toHaveCount(1);
  await logs.getByText("Order queue is slow").click();
  await expect(logs).toContainText("orders:place");

  await shop.close();
});
