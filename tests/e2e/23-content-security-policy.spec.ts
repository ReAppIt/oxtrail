import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { expect } from "@playwright/test";

import { createProject, signIn, test } from "./admin.ts";

test("a recording can't make the player load scripts, frames or plain-HTTP files", async ({
  page,
  request,
  cspViolations,
}) => {
  // What the recording points at: a server that notes every request it gets.
  const hits: string[] = [];
  const server = createServer((incoming, answer) => {
    hits.push(incoming.url ?? "");
    answer.end("<h1>Outside</h1>");
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const outside = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;

  const policy = (await page.goto("/login"))?.headers()["content-security-policy"] ?? "";
  expect(policy).toContain("script-src 'self'");
  expect(policy).toContain("frame-src 'none'");
  expect(policy).toContain("frame-ancestors 'none'");

  await signIn(page);
  const token = await createProject(page, "Crafted");
  const projectId = new URL(page.url()).pathname.split("/")[2];
  await page.getByRole("checkbox", { name: "Record sessions" }).click();
  await expect(page.getByRole("status")).toHaveText("Saved.");

  const element = (id: number, tagName: string, attributes = {}, childNodes: unknown[] = []) => ({
    type: 2,
    id,
    tagName,
    attributes,
    childNodes,
  });
  const document = {
    type: 0,
    id: 1,
    childNodes: [
      { type: 1, id: 2, name: "html", publicId: "", systemId: "" },
      element(3, "html", {}, [
        element(4, "head", {}, [
          element(5, "meta", { "http-equiv": "refresh", content: `1;url=${outside}/refresh` }),
          element(6, "link", { rel: "stylesheet", href: `${outside}/style.css` }),
          element(7, "script", { src: `${outside}/script.js` }),
        ]),
        element(8, "body", {}, [
          element(9, "h1", {}, [{ type: 3, id: 10, textContent: "Crafted page" }]),
          element(11, "img", { src: `${outside}/pixel.png`, alt: "" }),
          element(12, "iframe", { src: `${outside}/frame.html` }),
          element(13, "object", { data: `${outside}/object.html` }),
        ]),
      ]),
    ],
  };
  const now = Date.now();
  const snapshots = [
    { type: 4, timestamp: now - 3_000, data: { href: `${outside}/`, width: 800, height: 600 } },
    {
      type: 2,
      timestamp: now - 2_990,
      data: { node: document, initialOffset: { top: 0, left: 0 } },
    },
    { type: 3, timestamp: now - 1_000, data: { source: 1, positions: [] } },
  ];
  const sent = await request.post("/s/", {
    headers: { "Content-Type": "text/plain" },
    data: JSON.stringify([
      {
        event: "$snapshot",
        properties: {
          token,
          distinct_id: "crafted",
          $session_id: "crafted-session",
          $window_id: "crafted-window",
          $snapshot_data: snapshots,
        },
      },
    ]),
  });
  expect(sent.status()).toBe(200);

  await expect(async () => {
    await page.goto(`/project/${projectId}/replays/crafted-session`);
    await expect(
      page.frameLocator(".replay-screen iframe").getByRole("heading", { name: "Crafted page" }),
    ).toBeVisible({ timeout: 2_000 });
  }).toPass({ timeout: 20_000 });
  // Long enough for the meta refresh and any slow request to arrive.
  await page.waitForTimeout(3_000);
  await expect(
    page.frameLocator(".replay-screen iframe").getByRole("heading", { name: "Crafted page" }),
  ).toBeVisible();
  expect(hits).toEqual([]);

  // Each was refused by the policy, as the console says; the fixture lets these expected ones pass.
  expect(cspViolations.length).toBeGreaterThan(0);
  for (const violation of cspViolations) expect(violation).toContain(outside);
  cspViolations.length = 0;
  server.close();
});

test("another site can't frame the dashboard", async ({ page, baseURL, cspViolations }) => {
  const server = createServer((_, answer) => {
    answer.setHeader("Content-Type", "text/html");
    answer.end(`<h1>Framing</h1><iframe title="dashboard" src="${baseURL}/login"></iframe>`);
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const framing = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;

  await page.goto(framing);
  await expect(page.getByRole("heading", { name: "Framing" })).toBeVisible();
  await expect(
    page.frameLocator("iframe").getByRole("heading", { name: "Sign in to Oxtrail" }),
  ).toHaveCount(0);
  await expect.poll(() => cspViolations.join("\n")).toContain("frame-ancestors");
  cspViolations.length = 0;
  server.close();
});
