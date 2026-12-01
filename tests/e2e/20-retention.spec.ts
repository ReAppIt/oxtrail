import { type Page, expect } from "@playwright/test";

import { createProject, signIn, test } from "./admin.ts";

/** Waits for the settings page to save the project, as each control saves on change. */
async function saved(page: Page, projectId: string, change: () => Promise<unknown>) {
  const response = page.waitForResponse(
    (response) =>
      response.request().method() === "PATCH" &&
      response.url().endsWith(`/api/projects/${projectId}/`),
  );
  await change();
  expect((await response).status()).toBe(200);
  await expect(page.getByRole("status")).toHaveText("Saved.");
}

test("retention: the project's settings choose how long recordings and logs are kept", async ({
  page,
}) => {
  await signIn(page);
  await createProject(page, "Retention");
  const projectId = new URL(page.url()).pathname.split("/")[2] ?? "";
  const recordings = page.getByLabel("Keep recordings for");
  const logs = page.getByLabel("Keep logs for");
  // PostHog's defaults.
  await expect(recordings).toHaveValue("30d");
  await expect(logs).toHaveValue("14");

  await saved(page, projectId, () => recordings.selectOption({ label: "90 days" }));
  await saved(page, projectId, () => logs.selectOption({ label: "1 year (360 days)" }));

  await page.reload();
  await expect(recordings).toHaveValue("90d");
  await expect(logs).toHaveValue("360");
  const project = await (await page.request.get(`/api/projects/${projectId}/`)).json();
  expect(project.session_recording_retention_period).toBe("90d");
  expect(project.logs_settings).toEqual({ retention_days: 360 });
});
