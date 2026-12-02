import { execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { type Page, expect } from "@playwright/test";

import { createProject, signIn, test, waitForEvent } from "./admin.ts";

// Oxtrail must run with OXTRAIL_GEOIP_DB at tests/fixtures/geoip.mmdb, which places 203.0.113.0/24 in Milton, US.
test.skip(!process.env.OXTRAIL_GEOIP_DB, "OXTRAIL_GEOIP_DB is not set for this Oxtrail");

function tab(page: Page, name: string) {
  return page.getByRole("navigation", { name: "Project", exact: true }).getByRole("link", { name });
}

test("geoip: a server's user placed by the address it sends", async ({ page, baseURL }) => {
  await signIn(page);
  const token = await createProject(page, "GeoIP");
  await expect(page.getByRole("region", { name: "Geolocation" })).toContainText(
    "Oxtrail-Test-City",
  );

  const run = Date.now().toString(36);
  execFileSync(process.execPath, ["send.ts"], {
    cwd: fileURLToPath(new URL("../../examples/node/", import.meta.url)),
    env: {
      ...process.env,
      OXTRAIL_HOST: baseURL,
      OXTRAIL_TOKEN: token,
      RUN_ID: run,
      USER_IP: "203.0.113.7",
    },
    stdio: "pipe",
  });
  await tab(page, "Events").click();
  await waitForEvent(page, "order_placed");

  await page
    .getByRole("link", { name: `node-${run}@example.com` })
    .first()
    .click();
  const property = (name: string) => page.locator(`dt:text-is("${name}") + dd`);
  await expect(property("$geoip_country_code")).toHaveText("US");
  await expect(property("$initial_geoip_country_code")).toHaveText("US");
  await expect(property("$geoip_city_name")).toHaveText("Milton");

  await tab(page, "Web analytics").click();
  const countries = page.getByRole("region", { name: "Countries" });
  await expect(async () => {
    await page.reload();
    await expect(countries.getByRole("rowheader", { name: "US" })).toBeVisible({ timeout: 1_000 });
  }).toPass({ timeout: 20_000 });
});
