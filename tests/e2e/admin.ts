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
