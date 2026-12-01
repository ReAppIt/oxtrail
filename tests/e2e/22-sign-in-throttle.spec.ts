import { expect } from "@playwright/test";

import { admin, signIn, test } from "./admin.ts";

test("an address that keeps guessing is locked out, and the account it guessed is not", async ({
  browser,
  page,
}) => {
  // A proxy on this machine forwarding a guesser's requests: Oxtrail trusts the address it appends.
  const guesser = await browser.newContext({
    extraHTTPHeaders: { "X-Forwarded-For": "203.0.113.77" },
  });
  for (let attempt = 0; attempt < 29; attempt++) {
    const answer = await guesser.request.post("/api/login", {
      data: { email: admin.email, password: `not the password ${attempt}` },
    });
    expect(answer.status()).toBe(401);
  }
  const form = await guesser.newPage();
  await form.goto("/login");
  await form.getByLabel("Email").fill("mallory@example.com");
  await form.getByLabel("Password").fill("not the password");
  await form.getByRole("button", { name: "Sign in" }).click();
  const lockedOut = "Too many failed login attempts. Please try again in 10 minutes.";
  await expect(form.getByRole("alert")).toHaveText(lockedOut);
  // Even the right password is refused from there until the lockout ends.
  await form.getByLabel("Email").fill(admin.email);
  await form.getByLabel("Password").fill(admin.password);
  await form.getByRole("button", { name: "Sign in" }).click();
  await expect(form.getByRole("alert")).toHaveText(lockedOut);
  await guesser.close();

  // Oxtrail locks addresses only, as PostHog does, so the owner still signs in from elsewhere.
  await signIn(page);
});
