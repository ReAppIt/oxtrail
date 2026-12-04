import { type Page, expect } from "@playwright/test";

import { admin, signIn, test } from "./admin.ts";

/** Failed sign-ins that lock an address out (PostHog's `AXES_FAILURE_LIMIT`). */
const LIMIT = 30;
/** The longest one answer may take: each failure waits on Argon2, which a busy host slows down. */
const ANSWER_MS = 60_000;

/** Submits the sign-in form as `email` with `password`; returns the status of the server's answer. */
async function submit(form: Page, email: string, password: string) {
  await form.getByLabel("Email").fill(email);
  await form.getByLabel("Password").fill(password);
  const answered = form.waitForResponse((response) => response.url().endsWith("/api/login"), {
    timeout: ANSWER_MS,
  });
  await form.getByRole("button", { name: "Sign in" }).click();
  return (await answered).status();
}

test("an address that keeps guessing is locked out, and the account it guessed is not", async ({
  browser,
  page,
}) => {
  // Decided by the count of answers, each with its own bound, not by how many Argon2 runs fit a fixed budget.
  test.setTimeout((LIMIT + 2) * ANSWER_MS);
  // A proxy on this machine forwarding a guesser's requests: Oxtrail trusts the address it appends.
  const guesser = await browser.newContext({
    extraHTTPHeaders: { "X-Forwarded-For": "203.0.113.77" },
  });
  for (let attempt = 0; attempt < LIMIT - 1; attempt++) {
    const answer = await guesser.request.post("/api/login", {
      data: { email: admin.email, password: `not the password ${attempt}` },
      timeout: ANSWER_MS,
    });
    expect(answer.status()).toBe(401);
  }
  const form = await guesser.newPage();
  await form.goto("/login");
  const lockedOut = "Too many failed login attempts. Please try again in 10 minutes.";
  expect(await submit(form, "mallory@example.com", "not the password")).toBe(403);
  await expect(form.getByRole("alert")).toHaveText(lockedOut);
  // Even the right password is refused from there until the lockout ends.
  expect(await submit(form, admin.email, admin.password)).toBe(403);
  await expect(form.getByRole("alert")).toHaveText(lockedOut);
  await guesser.close();

  // Oxtrail locks addresses only, as PostHog does, so the owner still signs in from elsewhere.
  await signIn(page);
});
