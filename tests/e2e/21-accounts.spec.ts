import { expect } from "@playwright/test";

import { createProject, signIn, test } from "./admin.ts";

const carol = {
  name: "Carol",
  email: "carol@example.com",
  password: "carol's first passphrase",
  newPassword: "carol's second passphrase",
};

test("a password change signs other browsers out; a removed member's sessions and keys end", async ({
  page,
  browser,
  request,
}) => {
  await signIn(page);
  await page.goto("/settings/team");
  await page.getByLabel("Email").fill(carol.email);
  await page.getByRole("button", { name: "Create invitation link" }).click();
  const link = (await page.locator("code").first().textContent())?.trim() ?? "";

  // Carol joins in her browser, then signs in on another one too.
  const desk = await browser.newContext();
  const here = await desk.newPage();
  await here.goto(link);
  await here.getByLabel("Name").fill(carol.name);
  await here.getByLabel("Password").fill(carol.password);
  await here.getByRole("button", { name: "Create account" }).click();
  await expect(here.getByRole("banner")).toContainText(carol.name);
  const laptop = await browser.newContext();
  const there = await laptop.newPage();
  await there.goto("/login");
  await there.getByLabel("Email").fill(carol.email);
  await there.getByLabel("Password").fill(carol.password);
  await there.getByRole("button", { name: "Sign in" }).click();
  await expect(there.getByRole("banner")).toContainText(carol.name);

  await here.goto("/settings/api-keys");
  await here.getByLabel("Label").fill("Carol's agent");
  await here.getByRole("button", { name: "Create key" }).click();
  const key =
    (await here.locator("code").filter({ hasText: /^phx_/ }).first().textContent())?.trim() ?? "";
  const asCarol = { headers: { Authorization: `Bearer ${key}` } };

  // A wrong current password is named by its field, as PostHog names it.
  await here
    .getByRole("navigation", { name: "Account" })
    .getByRole("link", { name: "Password" })
    .click();
  await here.getByLabel("Current password").fill("not my password at all");
  await here.getByLabel("New password").fill(carol.newPassword);
  await here.getByRole("button", { name: "Change password" }).click();
  await expect(here.getByRole("alert")).toHaveText("Your current password is incorrect.");
  await expect(here.getByLabel("Current password")).toHaveAttribute("aria-invalid", "true");

  await here.getByLabel("Current password").fill(carol.password);
  await here.getByLabel("New password").fill(carol.newPassword);
  await here.getByRole("button", { name: "Change password" }).click();
  await expect(here.getByRole("status")).toHaveText(
    "Password changed. Other browsers are signed out.",
  );
  await expect(here.getByRole("alert")).toHaveCount(0);
  await there.goto("/");
  await expect(there).toHaveURL(/\/login$/);
  await here.goto("/");
  await expect(here.getByRole("banner")).toContainText(carol.name);
  expect((await request.get("/api/users/@me/", asCarol)).status()).toBe(200);

  // The admin removes Carol: every session and key of hers stops at once.
  await page.reload();
  const row = page.getByRole("listitem").filter({ hasText: carol.email });
  await row.getByRole("button", { name: `Remove ${carol.email}` }).click();
  await row.getByRole("button", { name: `Yes, remove ${carol.email}` }).click();
  await expect(page.getByRole("listitem").filter({ hasText: carol.email })).toHaveCount(0);
  await expect(
    page.getByRole("listitem").filter({ hasText: "ann@example.com" }).getByRole("button"),
  ).toHaveCount(0);

  await here.goto("/");
  await expect(here).toHaveURL(/\/login$/);
  expect((await request.get("/api/users/@me/", asCarol)).status()).toBe(401);
  await here.getByLabel("Email").fill(carol.email);
  await here.getByLabel("Password").fill(carol.newPassword);
  await here.getByRole("button", { name: "Sign in" }).click();
  await expect(here.getByRole("alert")).toHaveText("Wrong email or password.");
  await desk.close();
  await laptop.close();
});

test("resetting a project token stops the old one at once", async ({ page, request }) => {
  await signIn(page);
  const old = await createProject(page, "Token reset");
  const flags = (token: string) =>
    request.post("/flags/?v=2", { data: { token, distinct_id: "visitor" } });
  expect((await flags(old)).status()).toBe(200);

  await page.getByRole("button", { name: "Reset token" }).click();
  await page.getByRole("button", { name: "Cancel" }).click();
  await expect(page.locator("code").first()).toHaveText(old);
  await page.getByRole("button", { name: "Reset token" }).click();
  await page.getByRole("button", { name: "Yes, reset the token" }).click();
  await expect(page.getByText("The token was reset.")).toBeVisible();
  await expect(page.locator("code").first()).not.toHaveText(old);
  const fresh = (await page.locator("code").first().textContent())?.trim() ?? "";
  expect(fresh).toMatch(/^phc_/);
  expect(fresh).not.toBe(old);
  // The Sentry DSN carries the token too.
  await expect(page.locator("code").filter({ hasText: `${fresh}@` })).toBeVisible();

  expect((await flags(old)).status()).toBe(401);
  expect((await flags(fresh)).status()).toBe(200);
});
