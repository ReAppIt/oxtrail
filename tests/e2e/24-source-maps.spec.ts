import { spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, readdirSync } from "node:fs";
import { readFile } from "node:fs/promises";
import { type Server, createServer } from "node:http";
import { tmpdir } from "node:os";
import { extname, join, normalize, resolve } from "node:path";
import { type Page, expect } from "@playwright/test";

import { createProject, signIn, test } from "./admin.ts";

const example = resolve(import.meta.dirname, "../../examples/react");
const dist = join(example, "dist");

/** Runs a command in examples/react; returns what it printed, failing the test unless it exits 0. */
function run(command: string, args: string[], env: NodeJS.ProcessEnv = {}) {
  const result = spawnSync(command, args, {
    cwd: example,
    env: { ...process.env, ...env },
    encoding: "utf8",
  });
  const output = `${result.stdout}${result.stderr}`;
  expect(result.status, `${command} ${args.join(" ")}\n${output}`).toBe(0);
  return output;
}

/** Serves the build as a web host would, without its source maps. */
async function serve(): Promise<[Server, string]> {
  const types: Record<string, string> = { ".js": "text/javascript", ".html": "text/html" };
  const server = createServer(async (request, response) => {
    const path = normalize(new URL(request.url ?? "/", "http://shop").pathname);
    const file = join(dist, path === "/" ? "index.html" : path);
    if (!file.startsWith(dist) || path.endsWith(".map")) return void response.writeHead(404).end();
    try {
      const body = await readFile(file);
      response.writeHead(200, { "Content-Type": types[extname(file)] ?? "text/plain" }).end(body);
    } catch {
      response.writeHead(404).end();
    }
  });
  await new Promise<void>((done) => server.listen(0, "127.0.0.1", done));
  const address = server.address();
  const port = typeof address === "object" && address ? address.port : 0;
  return [server, `http://127.0.0.1:${port}`];
}

function tab(page: Page, name: string) {
  return page.getByRole("navigation", { name: "Project", exact: true }).getByRole("link", { name });
}

test("source maps: PostHog's CLI uploads a production build's maps, and its error shows the original source", async ({
  page,
  context,
  baseURL,
}) => {
  test.setTimeout(180_000);
  await signIn(page);
  const token = await createProject(page, "Source maps");
  const projectId = /\/project\/(\d+)\//.exec(page.url())?.[1] ?? "";
  expect(projectId).toMatch(/^\d+$/);
  const created = await page.request.post("/api/personal_api_keys/", {
    data: { label: "posthog-cli" },
  });
  const { value: key } = (await created.json()) as { value: string };

  // examples/react built for production with hidden maps, which PostHog's CLI (pinned in its
  // devDependencies) injects and uploads to this Oxtrail, as an app's build would.
  run("vp", ["build"]);
  const cli = {
    POSTHOG_CLI_HOST: baseURL ?? "",
    POSTHOG_CLI_API_KEY: key,
    POSTHOG_CLI_PROJECT_ID: projectId,
  };
  const upload = ["exec", "posthog-cli", "sourcemap", "process", "--directory", "dist"];
  expect(run("vp", upload, cli)).toContain("1 chunk(s) uploaded");
  expect(run("vp", upload, cli)).toContain("1 already present");
  const script = readdirSync(join(dist, "assets")).find((file) => file.endsWith(".js")) ?? "";
  const minified = readFileSync(join(dist, "assets", script), "utf8");
  const chunkId = /\/\/# chunkId=([\w-]+)/.exec(minified)?.[1] ?? "";
  expect(chunkId).not.toBe("");
  const downloads = mkdtempSync(join(tmpdir(), "oxtrail-symbols-"));
  run(
    "vp",
    ["exec", "posthog-cli", "symbol-sets", "download", "--ref", chunkId, "-o", downloads],
    cli,
  );
  expect(readFileSync(join(downloads, `${chunkId}.js`), "utf8")).toBe(minified);

  // A visitor of the built shop fails to check out; posthog-js reports it with the chunk's id.
  const [server, shopUrl] = await serve();
  const issue = page.getByRole("row", { name: /Payment provider unreachable/ });
  try {
    const shop = await context.newPage();
    await shop.addInitScript(() => {
      Object.defineProperty(navigator, "webdriver", { get: () => false });
      Object.defineProperty(navigator, "userAgentData", { get: () => undefined });
    });
    await shop.goto(`${shopUrl}/?host=${encodeURIComponent(baseURL ?? "")}&token=${token}`);
    await shop.getByRole("button", { name: "Check out" }).click();
    await expect(shop.getByRole("alert")).toHaveText("The payment failed: it was reported.");

    // posthog-js sends the exception with its next batch, so the shop stays open until the issue is listed.
    await tab(page, "Errors").click();
    await expect(async () => {
      await page.reload();
      await expect(issue).toContainText("chargeCard in ../../src/App.tsx", { timeout: 1_000 });
    }).toPass({ timeout: 30_000 });
    await shop.close();
  } finally {
    server.close();
  }

  await issue.getByRole("link").click();
  const stack = page.getByRole("list", { name: "Error stack trace" });
  await expect(stack.getByRole("listitem").first()).toContainText(
    "chargeCard ../../src/App.tsx:72:",
  );
  const source = page.getByRole("list", {
    name: /^Source of chargeCard at \.\.\/\.\.\/src\/App\.tsx:72/,
  });
  await expect(source).toBeVisible();
  await expect(source.locator('[aria-current="location"]')).toContainText(
    'throw new Error("Payment provider unreachable");',
  );
  await expect(source).toContainText("function chargeCard(): never {");
  await expect(stack).toContainText("failCheckout ../../src/App.tsx:18:");
  await expect(page.getByText(/^Release \S+ [0-9a-f]{7}$/)).toBeVisible();

  // The project's settings list the symbol set and its release.
  await tab(page, "Settings").click();
  const sets = page.getByRole("list", { name: "Symbol sets" });
  await expect(sets.getByRole("listitem")).toHaveCount(1);
  await expect(sets).toContainText(chunkId);
  await expect(sets).toContainText(/last used/);
  await expect(page.getByRole("list", { name: "Releases" }).getByRole("listitem")).toHaveCount(1);
});
