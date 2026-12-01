import { expect } from "@playwright/test";

import { createProject, signIn, waitForEvent, test } from "./admin.ts";

test("posthog-js in a React app: pageview, a click, a custom event and identify", async ({
  page,
  context,
  baseURL,
}) => {
  await signIn(page);
  const token = await createProject(page, "React example");
  const email = `react-${Date.now().toString(36)}@example.com`;

  // A visitor in examples/react, which sends with posthog-js from npm. posthog-js drops automated
  // browsers as bots (navigator.webdriver, a HeadlessChrome brand), so this one looks like a person's.
  const shop = await context.newPage();
  await shop.addInitScript(() => {
    Object.defineProperty(navigator, "webdriver", { get: () => false });
    Object.defineProperty(navigator, "userAgentData", { get: () => undefined });
  });
  await shop.goto(
    `http://127.0.0.1:5174/?host=${encodeURIComponent(baseURL ?? "")}&token=${token}`,
  );
  await shop.getByRole("button", { name: "Add to cart" }).click();
  await expect(shop.getByText("1 in your cart.")).toBeVisible();
  await shop.getByLabel("Email").fill(email);
  await shop.getByRole("button", { name: "Sign in" }).click();
  await expect(shop.getByText(`Signed in as ${email}.`)).toBeVisible();

  await page.getByRole("link", { name: "Events" }).click();
  for (const event of ["$pageview", "$autocapture", "add_to_cart", "$identify"]) {
    await waitForEvent(page, event);
  }
  // add_to_cart came before identify, anonymously, and now belongs to the person.
  await expect(page.getByRole("row", { name: /add_to_cart/ })).toContainText(email);

  await page.getByRole("link", { name: email }).first().click();
  await expect(page.getByRole("heading", { name: email })).toBeVisible();
  await expect(page.getByText("Identified")).toBeVisible();
  await expect(page.getByText("$initial_browser", { exact: true })).toBeVisible();
});
