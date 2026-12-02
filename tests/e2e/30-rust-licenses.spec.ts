import { type Page, expect } from "@playwright/test";

import { signIn, test } from "./admin.ts";

/** CI's image job sets OXTRAIL_E2E_URL; only the image embeds the Rust crates' notices. */
const image = !!process.env.OXTRAIL_E2E_URL;

/** Opens Account and returns the status of the page's check for the notices. */
async function openAccount(page: Page) {
  await signIn(page);
  const checked = page.waitForResponse(
    (response) => new URL(response.url()).pathname === "/rust-licenses.md",
  );
  await page.goto("/settings/password");
  await expect(page.getByRole("link", { name: "Open-source licenses" })).toBeVisible();
  return (await checked).status();
}

test("account: the image's dashboard opens the Rust crates' licenses", async ({ page }) => {
  test.skip(!image, "a native build embeds no Rust notices: the next test covers it");
  expect(await openAccount(page)).toBe(200);
  const [notices] = await Promise.all([
    page.waitForEvent("popup"),
    page.getByRole("link", { name: "Rust crate licenses" }).click(),
  ]);
  await expect(notices).toHaveURL(/\/rust-licenses\.md$/);
  const text = await notices.locator("body").innerText();
  expect(text).toMatch(/^# Rust crate licenses\n/);
  expect(text).toMatch(/^- axum \d+\.\d+\.\d+: /m);
});

test("account: a native build links no Rust crates' licenses", async ({ page, request }) => {
  test.skip(image, "the image embeds the Rust notices: the test before covers it");
  expect(await openAccount(page)).toBe(404);
  await expect(page.getByRole("link", { name: "Rust crate licenses" })).toHaveCount(0);
  expect((await request.get("/rust-licenses.md")).status()).toBe(404);
});
