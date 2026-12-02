import { type Page, expect } from "@playwright/test";

import { createProject, signIn, test, waitForEvent } from "./admin.ts";

function tab(page: Page, name: string) {
  return page.getByRole("navigation", { name: "Project", exact: true }).getByRole("link", { name });
}

test("web vitals: turned on in Settings, measured by posthog-js, shown in web analytics", async ({
  page,
  context,
  baseURL,
}) => {
  await signIn(page);
  const token = await createProject(page, "Web vitals");
  await page.getByRole("checkbox", { name: "Capture web vitals" }).click();
  await expect(page.getByRole("status").filter({ hasText: "Saved." })).toBeVisible();

  // A visitor whose browser doesn't look automated, as posthog-js drops automated ones.
  const visitor = await context.browser()!.newContext();
  const shop = await visitor.newPage();
  await shop.addInitScript(() => {
    Object.defineProperty(navigator, "webdriver", { get: () => false });
    Object.defineProperty(navigator, "userAgentData", { get: () => undefined });
  });
  await shop.goto(
    `http://127.0.0.1:5174/?host=${encodeURIComponent(baseURL ?? "")}&token=${token}`,
  );
  await expect(shop.getByRole("heading", { name: "Example shop" })).toBeVisible();
  // posthog-js sends the vitals 5 seconds after they arrive, or when the page is left.
  await shop.waitForTimeout(6_000);
  await shop.goto("about:blank");

  await tab(page, "Events").click();
  await waitForEvent(page, "$web_vitals");

  await tab(page, "Web analytics").click();
  await page
    .getByRole("navigation", { name: "Web analytics" })
    .getByRole("link", { name: "Web vitals" })
    .click();
  const cards = page.getByRole("region", { name: "Web vitals" });
  const fcp = cards.getByRole("button", { name: /^FCP/ });
  await expect(fcp).toContainText(/\d+(\.\d+)? (ms|s)/);
  await fcp.click();
  await expect(fcp).toHaveAttribute("aria-pressed", "true");
  const paths = page.getByRole("region", { name: "FCP by path" });
  await expect(paths.getByRole("row", { name: /^\// })).toContainText(/\d/);

  await visitor.close();
});
