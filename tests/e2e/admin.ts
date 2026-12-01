import { type Page, test as base, expect } from "@playwright/test";

/** Playwright's `test`; a page that logs a Content-Security-Policy violation fails it. */
export const test = base.extend<{ cspViolations: string[] }>({
  cspViolations: [
    async ({ context }, use) => {
      const violations: string[] = [];
      context.on("console", (message) => {
        if (message.text().includes("Content Security Policy")) violations.push(message.text());
      });
      await use(violations);
      expect(violations, "Content-Security-Policy violations").toEqual([]);
    },
    { auto: true },
  ],
});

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

/** Opens the Logs tab and reloads until `body` shows from `service`: SDKs send logs in batches. */
export async function waitForLog(page: Page, body: string, service: string) {
  await page
    .getByRole("navigation", { name: "Project" })
    .getByRole("link", { name: "Logs" })
    .click();
  const row = page
    .getByRole("list", { name: "Logs" })
    .getByRole("listitem")
    .filter({ hasText: body })
    .first();
  await expect(async () => {
    await page.reload();
    await expect(row).toContainText(service, { timeout: 1_000 });
  }).toPass({ timeout: 20_000 });
}
