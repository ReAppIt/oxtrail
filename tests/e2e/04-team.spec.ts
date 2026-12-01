import { expect, test } from "@playwright/test";

import { admin, signIn } from "./admin.ts";

test("an admin invites someone, who joins through the link", async ({ page, browser }) => {
  await signIn(page);
  await page.getByRole("link", { name: "Account" }).click();
  await expect(page.getByRole("heading", { name: "Invite someone" })).toBeVisible();
  await page.getByLabel("Email").fill("bob@example.com");
  await page.getByRole("button", { name: "Create invitation link" }).click();
  const link = (await page.locator("code").first().textContent())?.trim() ?? "";
  expect(link).toContain("/signup?invite=");
  await expect(page.getByText("Pending invitations")).toBeVisible();

  // Bob, in his own browser.
  const bobContext = await browser.newContext();
  const bob = await bobContext.newPage();
  await bob.goto(link);
  await expect(bob.getByRole("heading", { name: "Join Oxtrail" })).toBeVisible();
  await expect(bob.getByLabel("Email")).toHaveValue("bob@example.com");
  await bob.getByLabel("Name").fill("Bob");
  await bob.getByLabel("Password").fill("another long passphrase");
  await bob.getByRole("button", { name: "Create account" }).click();
  await expect(bob.getByRole("banner")).toContainText("Bob");

  // The link worked once.
  const again = await bobContext.newPage();
  await bobContext.clearCookies();
  await again.goto(link);
  await expect(again.getByRole("heading", { name: "This invitation can't be used" })).toBeVisible();
  await bobContext.close();

  await page.reload();
  await expect(page.getByRole("listitem").filter({ hasText: "bob@example.com" })).toBeVisible();
  await expect(page.getByText("Pending invitations")).toHaveCount(0);
});

test("a personal API key signs API requests in", async ({ page, request }) => {
  await signIn(page);
  await page.goto("/settings/api-keys");
  await page.getByLabel("Label").fill("E2E");
  await page.getByRole("button", { name: "Create key" }).click();
  const key =
    (await page.locator("code").filter({ hasText: /^phx_/ }).first().textContent())?.trim() ?? "";
  expect(key).toMatch(/^phx_/);

  const me = await request.get("/api/users/@me/", { headers: { Authorization: `Bearer ${key}` } });
  expect(me.status()).toBe(200);
  expect((await me.json()).email).toBe(admin.email);

  await page.getByRole("button", { name: "Delete the key E2E" }).click();
  await expect(page.getByText("No keys yet.")).toBeVisible();
  const after = await request.get("/api/users/@me/", {
    headers: { Authorization: `Bearer ${key}` },
  });
  expect(after.status()).toBe(401);
});
