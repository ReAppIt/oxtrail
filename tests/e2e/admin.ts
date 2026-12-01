import { type Page, expect } from "@playwright/test";

/** The first user, whom 01-sign-in.spec.ts signs up. */
export const admin = {
  name: "Ann Admin",
  email: "ann@example.com",
  password: "correct horse battery",
};

export async function signIn(page: Page) {
  await page.goto("/login");
  await page.getByLabel("Email").fill(admin.email);
  await page.getByLabel("Password").fill(admin.password);
  await page.getByRole("button", { name: "Sign in" }).click();
  await expect(page.getByRole("banner")).toContainText(admin.name);
}

/** Creates a project in the dashboard; returns its token, left on its settings page. */
export async function createProject(page: Page, name: string) {
  await page.goto("/projects/new");
  await page.getByLabel("Name").fill(name);
  await page.getByRole("button", { name: "Create project" }).click();
  await expect(page).toHaveURL(/\/settings$/);
  const token = (await page.locator("code").first().textContent())?.trim() ?? "";
  expect(token).toMatch(/^phc_/);
  return token;
}

/** Reloads the events page until `event` shows: the writer stores events in batches. */
export async function waitForEvent(page: Page, event: string) {
  await expect(async () => {
    await page.reload();
    await expect(page.getByRole("button", { name: event, exact: true }).first()).toBeVisible({
      timeout: 1_000,
    });
  }).toPass({ timeout: 20_000 });
}
