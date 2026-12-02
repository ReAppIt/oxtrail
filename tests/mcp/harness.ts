import { type ChildProcess, spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { mkdtempSync } from "node:fs";
import { createServer, type Server } from "node:http";
import type { AddressInfo } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { gzipSync } from "node:zlib";
import { Client, StreamableHTTPClientTransport } from "@modelcontextprotocol/client";

/** One request PostHog's MCP server made to Oxtrail, with Oxtrail's answer. */
export type Exchange = {
  method: string;
  path: string;
  body: string;
  status: number;
  answer: string;
};

/** What the seed created, for the tool calls to find. */
export type Seed = {
  key: string;
  organization: string;
  /** The seeded projects' numbers: "Shop" holds the data, "Blog" is empty. */
  project: number;
  blog: number;
  insight: { id: number; short_id: string };
  dashboard: number;
  issue: string;
  person: string;
  session: string;
  /** A source map uploaded as PostHog's CLI uploads one. */
  symbolSet: { id: string; ref: string };
};

export type Harness = {
  oxtrail: string;
  mcp: string;
  seed: Seed;
  exchanges: Exchange[];
  stop: () => Promise<void>;
};

const {
  OXTRAIL_URL,
  OXTRAIL_BIN,
  POSTHOG_MCP_SERVER,
  REDIS_URL = "redis://127.0.0.1:6379",
} = process.env;

const DAY = 86_400_000;

async function freePort(): Promise<number> {
  const server = createServer();
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address() as AddressInfo;
  await new Promise((resolve) => server.close(resolve));
  return port;
}

/** Polls `probe` until it returns a value; throws with `what` (and `log`) after `seconds`. */
async function waitFor<T>(
  what: string,
  probe: () => Promise<T | undefined>,
  log = () => "",
  seconds = 60,
): Promise<T> {
  const deadline = Date.now() + seconds * 1000;
  for (;;) {
    const value = await probe().catch(() => undefined);
    if (value !== undefined) return value;
    if (Date.now() > deadline) throw new Error(`Timed out waiting for ${what}\n${log()}`);
    await new Promise((resolve) => setTimeout(resolve, 250));
  }
}

/** Starts `command`, keeping the tail of its output for error messages. */
function start(command: string, args: string[], env: NodeJS.ProcessEnv) {
  const child = spawn(command, args, { env, stdio: ["ignore", "pipe", "pipe"] });
  let output = "";
  const keep = (chunk: Buffer) => (output = (output + chunk.toString()).slice(-4000));
  child.stdout.on("data", keep);
  child.stderr.on("data", keep);
  return { child, output: () => output };
}

/** Forwards every request to `target` and records it in `log`. */
async function startRecorder(target: string, log: Exchange[]): Promise<[Server, number]> {
  const server = createServer(async (request, response) => {
    const chunks: Buffer[] = [];
    for await (const chunk of request) chunks.push(chunk as Buffer);
    const body = Buffer.concat(chunks);
    const headers = new Headers();
    for (const [name, value] of Object.entries(request.headers)) {
      if (typeof value === "string" && !["host", "connection", "content-length"].includes(name)) {
        headers.set(name, value);
      }
    }
    const method = request.method ?? "GET";
    const path = request.url ?? "/";
    const answer = await fetch(`${target}${path}`, {
      method,
      headers,
      body: ["GET", "HEAD"].includes(method) ? undefined : body,
    });
    const text = await answer.text();
    log.push({ method, path, body: body.toString(), status: answer.status, answer: text });
    response.writeHead(answer.status, {
      "content-type": answer.headers.get("content-type") ?? "application/json",
    });
    response.end(text);
  });
  const port = await freePort();
  await new Promise<void>((resolve) => server.listen(port, "127.0.0.1", resolve));
  return [server, port];
}

/** A JSON request to Oxtrail; throws unless it answers 2xx. */
async function api(url: string, auth: Record<string, string>, method: string, body?: unknown) {
  const response = await fetch(url, {
    method,
    headers: { ...auth, "content-type": "application/json" },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const text = await response.text();
  if (!response.ok) throw new Error(`${method} ${url}: ${response.status} ${text}`);
  return { response, json: text ? JSON.parse(text) : null };
}

/** PostHog's symbol data, uncompressed: a minified script and its source map, as its CLI uploads them. */
function symbolData(source: string, map: string): Buffer {
  const header = Buffer.alloc(31);
  header.write("posthog_error_tracking", 0, "ascii");
  header.writeUInt32LE(2, 22);
  header.writeUInt32LE(2, 26);
  const part = (text: string) => {
    const bytes = Buffer.from(text);
    const length = Buffer.alloc(8);
    length.writeBigUInt64LE(BigInt(bytes.length));
    return [length, bytes];
  };
  return Buffer.concat([header, ...part(source), ...part(map)]);
}

/** Signs up the first user, then sends everything the tools look for. */
async function seed(oxtrail: string): Promise<Seed> {
  const signUp = await api(`${oxtrail}/api/signup`, {}, "POST", {
    name: "Ann",
    email: "ann@example.com",
    password: "correct horse battery",
  });
  const cookie = signUp.response.headers.get("set-cookie")?.split(";")[0] ?? "";
  const { json: personalKey } = await api(`${oxtrail}/api/personal_api_keys/`, { cookie }, "POST", {
    label: "MCP",
  });
  const auth = { authorization: `Bearer ${personalKey.value}` };
  const { json: project } = await api(`${oxtrail}/api/projects/`, auth, "POST", { name: "Shop" });
  const { json: blog } = await api(`${oxtrail}/api/projects/`, auth, "POST", { name: "Blog" });
  const at = (path: string) => `${oxtrail}/api/projects/${project.id}/${path}`;
  const token: string = project.api_token;
  const now = Date.now();

  const batch: object[] = [];
  const event = (event: string, user: string, ago: number, properties: object = {}) =>
    batch.push({
      event,
      distinct_id: user,
      timestamp: new Date(now - ago).toISOString(),
      properties: { $session_id: `${user}-${Math.floor(ago / DAY)}`, ...properties },
    });
  for (const [index, user] of ["alice", "bob", "carol"].entries()) {
    event("$identify", user, 6 * DAY, { $set: { email: `${user}@example.com` } });
    for (const days of [6, 3, 1]) {
      event("$pageview", user, days * DAY - index * 1000, {
        $current_url: "https://shop.example/",
        $browser: "Chrome",
      });
    }
    if (index < 2) event("add_to_cart", user, DAY - 60_000, { product: "mug", price: 12 });
    if (index < 1) {
      event("purchase", user, DAY - 120_000, {
        product: "mug",
        price: 12,
        $groups: { company: "acme" },
      });
    }
  }
  event("$groupidentify", "alice", 6 * DAY - 1000, {
    $group_type: "company",
    $group_key: "acme",
    $group_set: { name: "Acme", plan: "pro" },
  });
  event("checkout_started", "alice", 8_500, { $session_id: "alice-replay", step: "payment" });
  event("$web_vitals", "alice", DAY - 30_000, { $pathname: "/", $web_vitals_LCP_value: 1200 });
  event("$web_vitals", "bob", DAY - 30_000, { $pathname: "/cart", $web_vitals_LCP_value: 3200 });
  event("$exception", "bob", 2 * 3_600_000, {
    $exception_list: [
      {
        type: "TypeError",
        value: "Cannot read properties of undefined (reading 'price')",
        mechanism: { handled: false },
        stacktrace: {
          type: "raw",
          frames: [
            {
              platform: "web:javascript",
              filename: "https://shop.example/assets/cart.js",
              function: "addToCart",
              lineno: 10,
              colno: 5,
              in_app: true,
            },
          ],
        },
      },
    ],
  });
  await api(`${oxtrail}/batch/`, {}, "POST", { api_key: token, batch });

  const record = (severityText: string, body: string, status: number, ago: number) => ({
    timeUnixNano: String((now - ago) * 1_000_000),
    severityText,
    body: { stringValue: body },
    attributes: [{ key: "http.status_code", value: { intValue: String(status) } }],
  });
  await api(`${oxtrail}/i/v1/logs`, { authorization: `Bearer ${token}` }, "POST", {
    resourceLogs: [
      {
        resource: { attributes: [{ key: "service.name", value: { stringValue: "checkout" } }] },
        scopeLogs: [
          {
            scope: { name: "web", version: "1.0" },
            logRecords: [
              record("ERROR", "payment failed", 502, 120_000),
              record("INFO", "payment retried", 200, 60_000),
            ],
          },
        ],
      },
    ],
  });

  await api(at(""), auth, "PATCH", { session_recording_opt_in: true });
  const session = "alice-replay";
  const snapshot = [
    {
      event: "$snapshot",
      properties: {
        token,
        distinct_id: "alice",
        $session_id: session,
        $window_id: "w-1",
        $lib: "web",
        $snapshot_data: [
          {
            type: 4,
            timestamp: now - 9000,
            data: { href: "https://shop.example/", width: 1280, height: 720 },
          },
          { type: 2, timestamp: now - 8990, data: { node: { type: 0, id: 1, childNodes: [] } } },
          { type: 3, timestamp: now - 8000, data: { source: 2, type: 2, id: 5 } },
          {
            type: 6,
            timestamp: now - 6000,
            data: {
              plugin: "rrweb/console@1",
              payload: { level: "error", payload: ['"Payment failed"'] },
            },
          },
        ],
      },
    },
  ];
  const recording = await fetch(`${oxtrail}/s/`, {
    method: "POST",
    headers: { "content-type": "text/plain" },
    body: gzipSync(JSON.stringify(snapshot)),
  });
  if (!recording.ok) throw new Error(`POST /s/: ${recording.status}`);

  const { json: insight } = await api(at("insights/"), auth, "POST", {
    name: "Pageviews",
    query: {
      kind: "InsightVizNode",
      source: {
        kind: "TrendsQuery",
        series: [{ kind: "EventsNode", event: "$pageview", math: "total" }],
        dateRange: { date_from: "-7d" },
      },
    },
  });
  const ref = "0e9b3c7a-5d1f-42a8-b6c4-e2d0f8a17593";
  const bytes = symbolData(
    "function a(){throw Error(`x`)}",
    JSON.stringify({ version: 3, sources: ["cart.ts"], names: [], mappings: "AAAA" }),
  );
  const { json: started } = await api(
    at("error_tracking/symbol_sets/bulk_start_upload"),
    auth,
    "POST",
    {
      symbol_sets: [{ chunk_id: ref, content_hash: "seed", content_length: bytes.length }],
    },
  );
  const target = started.id_map[ref];
  const put = await fetch(target.presigned_put_url, { method: "PUT", body: new Uint8Array(bytes) });
  if (!put.ok) throw new Error(`PUT the symbol set: ${put.status}`);
  await api(at("error_tracking/symbol_sets/bulk_finish_upload"), auth, "POST", {
    content_hashes: { [target.symbol_set_id]: "seed" },
  });

  const { json: dashboard } = await api(at("dashboards/"), auth, "POST", { name: "Shop overview" });
  await api(at(`dashboards/${dashboard.id}/add_insight/`), auth, "POST", {
    insight_id: insight.id,
  });

  // The writer stores events, issues and recordings in batches.
  const found = async (path: string) => {
    const { json } = await api(at(path), auth, "GET");
    return json.results?.[0];
  };
  const issue = await waitFor("the $exception's issue", async () => {
    const { json } = await api(at("error_tracking/query/issues/"), auth, "POST", { status: "all" });
    return json.results?.[0]?.id as string | undefined;
  });
  await waitFor("the purchase event", () => found("events/?event=purchase"));
  await waitFor("the recording", () => found("session_recordings/"));
  const person = await waitFor("alice", async () => (await found("persons/?search=alice"))?.id);
  const { json: organizations } = await api(`${oxtrail}/api/organizations/`, auth, "GET");

  return {
    key: personalKey.value,
    organization: organizations.results[0].id,
    project: project.id,
    blog: blog.id,
    insight: { id: insight.id, short_id: insight.short_id },
    dashboard: dashboard.id,
    issue,
    person,
    session,
    symbolSet: { id: target.symbol_set_id, ref },
  };
}

/** Starts or finds Oxtrail, seeds it, and starts PostHog's MCP server against it through a recorder. */
export async function startHarness(): Promise<Harness> {
  if (!POSTHOG_MCP_SERVER) {
    throw new Error("Set POSTHOG_MCP_SERVER to PostHog's built services/mcp/dist/hono-server.mjs");
  }
  const children: ChildProcess[] = [];
  let oxtrail = OXTRAIL_URL?.replace(/\/$/, "");
  if (!oxtrail) {
    if (!OXTRAIL_BIN) throw new Error("Set OXTRAIL_URL (a fresh instance) or OXTRAIL_BIN");
    const listen = `127.0.0.1:${await freePort()}`;
    const server = start(OXTRAIL_BIN, [], {
      ...process.env,
      OXTRAIL_LISTEN: listen,
      OXTRAIL_DATA_DIR: mkdtempSync(join(tmpdir(), "oxtrail-mcp-")),
    });
    children.push(server.child);
    oxtrail = `http://${listen}`;
    const health = `${oxtrail}/_health`;
    await waitFor(
      "Oxtrail",
      async () => ((await fetch(health)).ok ? true : undefined),
      server.output,
    );
  }
  const seeded = await seed(oxtrail);

  const exchanges: Exchange[] = [];
  const [recorder, recorderPort] = await startRecorder(oxtrail, exchanges);
  const mcpPort = await freePort();
  // A localhost API base makes the server enable its feature-flag-gated tools, as for local development.
  const mcpServer = start(process.execPath, [POSTHOG_MCP_SERVER], {
    PATH: process.env.PATH,
    HOME: process.env.HOME,
    PORT: String(mcpPort),
    HOST: "127.0.0.1",
    REDIS_URL,
    POSTHOG_API_BASE_URL: `http://localhost:${recorderPort}`,
    MCP_SIGNED_STATE_KEY: randomBytes(32).toString("hex"),
  });
  children.push(mcpServer.child);
  const mcp = `http://127.0.0.1:${mcpPort}`;
  const ready = `${mcp}/readyz`;
  await waitFor(
    "PostHog's MCP server",
    async () => ((await fetch(ready)).ok ? true : undefined),
    mcpServer.output,
    120,
  );

  return {
    oxtrail,
    mcp,
    seed: seeded,
    exchanges,
    stop: async () => {
      for (const child of children) child.kill();
      await new Promise((resolve) => recorder.close(resolve));
    },
  };
}

/** An MCP client signed in with the seeded personal API key, in the server's `tools` or `cli` mode. */
export async function connect(harness: Harness, mode: "tools" | "cli"): Promise<Client> {
  const client = new Client({ name: "oxtrail-mcp-check", version: "1.0.0" });
  const url = new URL(`${harness.mcp}/mcp?mode=${mode}`);
  const headers = { Authorization: `Bearer ${harness.seed.key}` };
  await client.connect(new StreamableHTTPClientTransport(url, { requestInit: { headers } }));
  return client;
}
