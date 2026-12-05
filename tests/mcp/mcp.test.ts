import { randomUUID } from "node:crypto";
import { readFileSync, writeFileSync } from "node:fs";
import { crc32, deflateRawSync } from "node:zlib";
import type { Client } from "@modelcontextprotocol/client";
import { afterAll, beforeAll, describe, expect, test } from "vite-plus/test";
import { connect, type Exchange, type Harness, startHarness } from "./harness.ts";

let harness: Harness;
let tools: Client;
const calls: object[] = [];

/** The server's own lookups around a tool call: a 404 there only skips an optional hint. */
const background =
  /\/(integrations|business_knowledge\/sources\/availability|data_catalog\/metric_availability|mcp_server_installations\/available_tools|releases\/flag_suggestions)\//;

type Answer = { text: string; isError: boolean; exchanges: Exchange[] };

beforeAll(async () => {
  harness = await startHarness();
  tools = await connect(harness, "tools");
});

afterAll(async () => {
  await tools?.close();
  await harness?.stop();
  // MCP_CHECK_REPORT: a JSON file of every call, its requests to Oxtrail and the answers.
  if (process.env.MCP_CHECK_REPORT) {
    writeFileSync(process.env.MCP_CHECK_REPORT, JSON.stringify(calls, null, 2));
  }
});

/** Calls `tool` as an agent would; returns its text and the requests it made to Oxtrail. */
async function call(tool: string, args: object = {}, client = tools): Promise<Answer> {
  const first = harness.exchanges.length;
  const result = await client.callTool({
    name: tool,
    arguments: { context: "Oxtrail compatibility check", ...args },
  });
  const parts = result.content as { type: string; text?: string }[];
  const text = parts.map((part) => part.text ?? "").join("\n");
  const exchanges = harness.exchanges.slice(first);
  const isError = result.isError === true;
  calls.push({
    tool,
    args,
    isError,
    text: text.slice(0, 600),
    requests: exchanges.map(({ method, path, status, answer }) => ({
      method,
      path,
      status,
      answer: answer.slice(0, 300),
    })),
  });
  return { text, isError, exchanges };
}

/** Calls `tool`, expecting success, every request answered, and the text to show each of `shows`. */
async function answers(tool: string, args: object, ...shows: (string | RegExp)[]) {
  const answer = await call(tool, args);
  expect(answer.isError, answer.text).toBe(false);
  const failed = answer.exchanges.filter(
    ({ status, path }) => status >= 400 && !background.test(path),
  );
  expect(failed.map(({ status, method, path }) => `${status} ${method} ${path}`)).toEqual([]);
  for (const shown of shows) expect(answer.text).toMatch(shown);
  return answer;
}

/** Oxtrail's JSON answer to the request whose path matches `path`. */
function oxtrailSaid(answer: Answer, path: RegExp) {
  const exchange = answer.exchanges.find((exchange) => path.test(exchange.path));
  expect(exchange, `no request to ${path}`).toBeDefined();
  return JSON.parse(exchange?.answer ?? "null");
}

describe("bootstrap", () => {
  test("the server signs in with the personal API key and lists the tools", async () => {
    const { tools: listed } = await tools.listTools();
    const names = listed.map((tool) => tool.name);
    for (const name of ["switch-project", "query-trends", "query-logs", "session-recording-get"]) {
      expect(names).toContain(name);
    }
    const signIn = harness.exchanges
      .filter(({ path }) => ["/api/users/@me/", "/api/personal_api_keys/@current"].includes(path))
      .map(({ path, status }) => `${status} ${path}`);
    expect(new Set(signIn)).toEqual(
      new Set(["200 /api/users/@me/", "200 /api/personal_api_keys/@current"]),
    );
  });

  test("organizations-get", () => answers("organizations-get", {}, harness.seed.organization));
  test("organizations-list", () => answers("organizations-list", {}, "Oxtrail"));
  test("organization-get", () => answers("organization-get", {}, "membership_level"));
  test("projects-get", () => answers("projects-get", {}, "Shop"));
  test("switch-organization", () =>
    answers(
      "switch-organization",
      { orgId: harness.seed.organization },
      "Switched to organization",
    ));

  test("exec, the default cli mode, runs the same tools", async () => {
    const cli = await connect(harness, "cli");
    try {
      const answer = await call("exec", { command: "call insights-list {}" }, cli);
      expect(answer.isError, answer.text).toBe(false);
      expect(answer.text).toMatch("Pageviews");
    } finally {
      await cli.close();
    }
  });

  test("project-get", async () => {
    const answer = await answers("project-get", {}, "Shop");
    expect(answer.text).toMatch("autocapture_exceptions_opt_in: true");
  });

  test("switch-project", async () => {
    const listed = oxtrailSaid(await call("projects-get"), /\/projects\/$/);
    const shop = listed.results.find((project: { name: string }) => project.name === "Shop");
    const answer = await answers("switch-project", { projectId: shop.id }, "Switched to project");
    expect(answer.text).not.toMatch("Products not enabled: exception autocapture");
  });

  test("switch-project between two projects by number", async () => {
    const { project: shop, blog } = harness.seed;
    expect([shop, blog]).toEqual([1, 2]);
    try {
      await answers("switch-project", { projectId: blog }, `Switched to project ${blog}`);
      const empty = await answers("insights-list", {});
      expect(empty.exchanges.map(({ path }) => path)).toContain(`/api/projects/${blog}/insights/`);
      expect(empty.text).not.toMatch("Pageviews");
    } finally {
      await answers("switch-project", { projectId: shop }, `Switched to project ${shop}`);
    }
    const back = await answers("insights-list", {}, "Pageviews");
    expect(back.exchanges.map(({ path }) => path)).toContain(`/api/projects/${shop}/insights/`);
  });

  test("project-get by id", async () => {
    const listed = oxtrailSaid(await call("projects-get"), /\/projects\/$/);
    await answers("project-get", { id: listed.results[1].id }, "Blog", "api_token");
  });

  test("project-settings-update", async () => {
    const answer = await answers(
      "project-settings-update",
      { id: harness.seed.blog, name: "Blog posts" },
      "Blog posts",
    );
    expect(answer.exchanges.map(({ method, path }) => `${method} ${path}`)).toContain(
      `PATCH /api/organizations/${harness.seed.organization}/projects/${harness.seed.blog}/`,
    );
  });
});

describe("persons", () => {
  test("persons-list", () => answers("persons-list", { search: "alice" }, "alice@example.com"));
  test("persons-retrieve", () =>
    answers("persons-retrieve", { id: harness.seed.person }, "alice@example.com"));
});

describe("event and property definitions", () => {
  test("event-definition-get", async () => {
    const answer = await answers("event-definition-get", { eventName: "$pageview" }, "$pageview");
    expect(answer.text).not.toMatch("found: false");
  });

  test("event-definition-get for an event never seen", async () => {
    const answer = await call("event-definition-get", { eventName: "refund" });
    expect(answer.text).toMatch("found: false");
  });

  test("event-definition-update", async () => {
    await answers(
      "event-definition-update",
      { eventName: "purchase", data: { description: "An order was paid", tags: ["checkout"] } },
      "An order was paid",
    );
    await answers(
      "event-definition-get",
      { eventName: "purchase" },
      "An order was paid",
      "checkout",
    );
  });

  test("event-definition-create", async () => {
    await answers(
      "event-definition-create",
      { eventName: "refund", data: { description: "Money went back", verified: true } },
      "Money went back",
    );
    const again = await call("event-definition-create", { eventName: "refund" });
    expect(again.isError).toBe(true);
    expect(again.text).toMatch("already exists");
  });

  test("property-definition-update", async () => {
    const answer = await answers(
      "property-definition-update",
      { propertyName: "price", data: { description: "Unit price" } },
      "Unit price",
    );
    const found = oxtrailSaid(answer, /\/property_definitions\/\?/);
    expect(found.results.map((property: { name: string }) => property.name)).toEqual(["price"]);
  });

  test("read-data-schema events", () =>
    answers("read-data-schema", { query: { kind: "events" } }, "purchase", "Money went back"));

  test("read-data-schema event_properties", () =>
    answers(
      "read-data-schema",
      { query: { kind: "event_properties", event_name: "purchase" } },
      "price: Numeric",
      "Unit price",
    ));

  test("read-data-schema person properties", () =>
    answers(
      "read-data-schema",
      { query: { kind: "entity_properties", entity: "person" } },
      "email",
    ));

  test("read-data-schema group properties", () =>
    answers(
      "read-data-schema",
      { query: { kind: "entity_properties", entity: "company" } },
      "plan: String",
    ));

  test("read-data-schema event_property_values", () =>
    answers(
      "read-data-schema",
      {
        query: {
          kind: "event_property_values",
          event_name: "$pageview",
          property_name: "$browser",
        },
      },
      "Chrome (9)",
    ));

  test("read-data-schema entity_property_values", () =>
    answers(
      "read-data-schema",
      { query: { kind: "entity_property_values", entity: "person", property_name: "email" } },
      "alice@example.com",
    ));

  test("read-data-schema for actions says Oxtrail has none", async () => {
    const answer = await call("read-data-schema", {
      query: { kind: "action_properties", action_id: 1 },
    });
    expect(answer.isError).toBe(true);
    expect(answer.text).toMatch("Oxtrail has no actions yet");
  });
});

describe("insights and dashboards", () => {
  let insight = 0;
  let dashboard = 0;
  let tile = 0;

  test("insights-list", () =>
    answers("insights-list", {}, "Pageviews", harness.seed.insight.short_id));
  test("insight-get by id", () =>
    answers("insight-get", { id: harness.seed.insight.id }, "Pageviews"));
  test("insight-get by short_id", () =>
    answers("insight-get", { id: harness.seed.insight.short_id }, "Pageviews"));

  test("insight-query", async () => {
    const answer = await answers(
      "insight-query",
      { insightId: harness.seed.insight.id },
      "$pageview",
    );
    expect(oxtrailSaid(answer, /\/query\/$/).results[0].count).toBe(9);
  });

  test("insight-query as json, by short_id", () =>
    answers(
      "insight-query",
      { insightId: harness.seed.insight.short_id, output_format: "json" },
      /"count":\s*9/,
    ));

  test("insight-create", async () => {
    const answer = await answers(
      "insight-create",
      {
        name: "Purchases",
        query: {
          kind: "InsightVizNode",
          source: {
            kind: "TrendsQuery",
            series: [{ kind: "EventsNode", event: "purchase", math: "total" }],
            dateRange: { date_from: "-7d" },
          },
        },
      },
      "Purchases",
    );
    insight = oxtrailSaid(answer, /\/insights\/$/).id;
  });

  test("insight-update", () =>
    answers(
      "insight-update",
      { id: insight, name: "Purchases this week", dashboards: [harness.seed.dashboard] },
      "Purchases this week",
    ));

  test("insight-delete", async () => {
    const answer = await answers("insight-delete", { id: insight });
    expect(oxtrailSaid(answer, /\/insights\/\d+\/$/).deleted).toBe(true);
  });

  test("dashboards-get-all", () => answers("dashboards-get-all", {}, "Shop overview"));
  test("dashboard-get", () =>
    answers("dashboard-get", { id: harness.seed.dashboard }, "Pageviews"));

  test("dashboard-insights-run", async () => {
    const answer = await answers(
      "dashboard-insights-run",
      { id: harness.seed.dashboard },
      "Pageviews",
    );
    expect(oxtrailSaid(answer, /\/run_insights\//).results).toHaveLength(1);
  });

  test("dashboard-insights-run as json", () =>
    answers(
      "dashboard-insights-run",
      { id: harness.seed.dashboard, output_format: "json" },
      /"count":\s*9/,
    ));

  test("dashboard-create", async () => {
    const answer = await answers("dashboard-create", { name: "Checkout" }, "Checkout");
    dashboard = oxtrailSaid(answer, /\/dashboards\/$/).id;
  });

  test("dashboard-update", () =>
    answers(
      "dashboard-update",
      { id: dashboard, name: "Checkout health", pinned: true },
      "Checkout health",
    ));

  test("dashboard-create-tile", async () => {
    const answer = await answers(
      "dashboard-create-tile",
      { id: dashboard, type: "text", body: "## Notes" },
      "## Notes",
    );
    tile = oxtrailSaid(answer, /\/create_text_tile\/$/).id;
  });

  test("dashboard-delete-tile", () =>
    answers("dashboard-delete-tile", { id: dashboard, tile_id: tile }));

  test("dashboard-delete", async () => {
    const answer = await answers("dashboard-delete", { id: dashboard });
    expect(oxtrailSaid(answer, /\/dashboards\/\d+\/$/).deleted).toBe(true);
  });
});

describe("queries", () => {
  const week = { date_from: "-7d" };

  test("query-trends", async () => {
    const answer = await answers(
      "query-trends",
      { series: [{ kind: "EventsNode", event: "$pageview", math: "total" }], dateRange: week },
      "$pageview",
    );
    expect(oxtrailSaid(answer, /\/query\/$/).results[0].count).toBe(9);
  });

  test("query-trends with daily actives and a breakdown", async () => {
    const answer = await answers(
      "query-trends",
      {
        series: [{ kind: "EventsNode", event: "$pageview", math: "dau" }],
        dateRange: week,
        breakdownFilter: { breakdowns: [{ property: "$browser", type: "event" }] },
      },
      "Chrome",
    );
    expect(oxtrailSaid(answer, /\/query\/$/).results[0].breakdown_value).toEqual(["Chrome"]);
  });

  test("query-funnel", async () => {
    const steps = ["$pageview", "add_to_cart", "purchase"].map((event) => ({
      kind: "EventsNode",
      event,
    }));
    const answer = await answers("query-funnel", { series: steps, dateRange: week }, "add_to_cart");
    const counts = oxtrailSaid(answer, /\/query\/$/).results.map(
      (step: { count: number }) => step.count,
    );
    expect(counts).toEqual([3, 2, 1]);
  });

  test("query-retention", async () => {
    const pageview = { id: "$pageview", type: "events" };
    const answer = await answers(
      "query-retention",
      {
        retentionFilter: {
          targetEntity: pageview,
          returningEntity: pageview,
          period: "Day",
          totalIntervals: 7,
        },
        dateRange: week,
      },
      "Day 0",
    );
    expect(oxtrailSaid(answer, /\/query\/$/).results.length).toBeGreaterThan(0);
  });

  // Alice, Bob and Carol are created 6 days ago and view pages 6, 3 and 1 days ago.
  test("query-lifecycle", async () => {
    const answer = await answers(
      "query-lifecycle",
      { series: [{ kind: "EventsNode", event: "$pageview" }], dateRange: week, interval: "day" },
      "$pageview - resurrecting",
    );
    const rows = oxtrailSaid(answer, /\/query\/$/).results;
    expect(rows.map((row: { status: string; count: number }) => [row.status, row.count])).toEqual([
      ["new", 3],
      ["returning", 0],
      ["resurrecting", 6],
      ["dormant", -9],
    ]);
  });

  test("query-stickiness", async () => {
    const answer = await answers(
      "query-stickiness",
      { series: [{ kind: "EventsNode", event: "$pageview" }], dateRange: week, interval: "day" },
      "3 days",
    );
    const [row] = oxtrailSaid(answer, /\/query\/$/).results;
    expect(row.labels).toHaveLength(8);
    expect(row.data[2]).toBe(3);
    expect(row.count).toBe(3);
  });

  test("query-web-overview", async () => {
    const answer = await answers("query-web-overview", { dateRange: week }, "visitors");
    const visitors = oxtrailSaid(answer, /\/query\/$/).results.find(
      (metric: { key: string }) => metric.key === "visitors",
    );
    expect(visitors.value).toBe(3);
  });

  test("query-web-stats", () =>
    answers("query-web-stats", { breakdownBy: "Page", dateRange: week }, "/"));

  test("query-web-vitals", async () => {
    const answer = await answers(
      "query-web-vitals",
      {
        kind: "WebVitalsPathBreakdownQuery",
        metric: "LCP",
        percentile: "p75",
        thresholds: [2500, 4000],
        properties: [],
        dateRange: week,
      },
      "/cart",
    );
    const [bands] = oxtrailSaid(answer, /\/query\/$/).results;
    expect(bands.good).toEqual([{ path: "/", value: 1200, count: 1 }]);
    expect(bands.needs_improvements).toEqual([{ path: "/cart", value: 3200, count: 1 }]);
  });
});

describe("error tracking", () => {
  const auth = () => ({ authorization: `Bearer ${harness.seed.key}` });
  const at = (path: string) => `${harness.oxtrail}/api/projects/${harness.seed.project}/${path}`;

  test("query-error-tracking-issues-list", () =>
    answers("query-error-tracking-issues-list", {}, "TypeError", harness.seed.issue));
  test("query-error-tracking-issue", () =>
    answers("query-error-tracking-issue", { issueId: harness.seed.issue }, "addToCart"));
  test("query-error-tracking-issue-events", () =>
    answers("query-error-tracking-issue-events", { issueId: harness.seed.issue }, "bob"));

  test("error-tracking-issues-partial-update", async () => {
    await answers(
      "error-tracking-issues-partial-update",
      { id: harness.seed.issue, status: "resolved", severity: "high" },
      "resolved",
    );
    await answers("query-error-tracking-issues-list", { status: "resolved" }, harness.seed.issue);
  });

  test("error-tracking-issues-assign-partial-update", async () => {
    const me = await (await fetch(`${harness.oxtrail}/api/users/@me/`, { headers: auth() })).json();
    const assignee = { type: "user", id: me.id };
    const assigned = await answers("error-tracking-issues-assign-partial-update", {
      id: harness.seed.issue,
      assignee,
    });
    expect(oxtrailSaid(assigned, /\/assign\/$/)).toEqual({ success: true });
    await answers(
      "query-error-tracking-issues-list",
      { status: "all", assignee },
      harness.seed.issue,
    );
    const unassigned = await answers("error-tracking-issues-assign-partial-update", {
      id: harness.seed.issue,
      assignee: null,
    });
    expect(oxtrailSaid(unassigned, /\/assign\/$/)).toEqual({ success: true });
  });

  test("error-tracking-issues-merge-create, then error-tracking-issues-split-create", async () => {
    const project = await (await fetch(at(""), { headers: auth() })).json();
    const exception = {
      event: "$exception",
      distinct_id: "bob",
      properties: {
        $exception_fingerprint: "mcp-split",
        $exception_list: [{ type: "RangeError", value: "Invalid array length" }],
      },
    };
    await fetch(`${harness.oxtrail}/batch/`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ api_key: project.api_token, batch: [exception] }),
    });
    let other: string | undefined;
    for (let tries = 0; tries < 100 && !other; tries++) {
      const found = await fetch(at("error_tracking/fingerprints/resolve/?fingerprint=mcp-split"), {
        headers: auth(),
      });
      if (found.ok) other = (await found.json()).issue_id;
      else await new Promise((resolve) => setTimeout(resolve, 100));
    }
    expect(other, "the second issue").toBeDefined();
    const merged = await answers("error-tracking-issues-merge-create", {
      id: harness.seed.issue,
      ids: [other],
    });
    expect(oxtrailSaid(merged, /\/merge\/$/)).toEqual({ success: true });
    const split = await answers("error-tracking-issues-split-create", {
      id: harness.seed.issue,
      fingerprints: [{ fingerprint: "mcp-split", name: "Split by MCP" }],
    });
    const { new_issue_ids } = oxtrailSaid(split, /\/split\/$/);
    expect(new_issue_ids).toHaveLength(1);
    await answers("query-error-tracking-issue", { issueId: new_issue_ids[0] }, "Split by MCP");
  });

  test("error-tracking-releases-list and error-tracking-releases-retrieve", async () => {
    const created = await fetch(at("error_tracking/releases/"), {
      method: "POST",
      headers: { ...auth(), "content-type": "application/json" },
      body: JSON.stringify({ project: "shop", version: "2.0.0" }),
    });
    const release = await created.json();
    await answers("error-tracking-releases-list", {}, "2.0.0");
    await answers("error-tracking-releases-retrieve", { id: release.id }, "shop");
  });

  test("error-tracking-issues-tag-definitions-retrieve", async () => {
    const answer = await answers("error-tracking-issues-tag-definitions-retrieve", {});
    expect(oxtrailSaid(answer, /\/tag_definitions\/$/)).toEqual({ results: [] });
  });

  test("error-tracking-symbol-sets-list", () =>
    answers(
      "error-tracking-symbol-sets-list",
      { ref: harness.seed.symbolSet.ref },
      harness.seed.symbolSet.id,
    ));
  test("error-tracking-symbol-sets-retrieve", () =>
    answers(
      "error-tracking-symbol-sets-retrieve",
      { id: harness.seed.symbolSet.id },
      harness.seed.symbolSet.ref,
    ));
  test("error-tracking-symbol-sets-download-retrieve", async () => {
    const answer = await answers("error-tracking-symbol-sets-download-retrieve", {
      id: harness.seed.symbolSet.id,
    });
    const { url } = oxtrailSaid(answer, /\/download\/$/);
    expect((await fetch(url)).ok).toBe(true);
  });
});

describe("Apple dSYMs", () => {
  const uuid = "CC0BB073-860F-37F7-8D88-5CA66DD237DA";
  const broken = "0D5E1A7C-3B2F-4E6D-9A8B-7C6D5E4F3A2B";
  const image = 0x1_0400_0000;
  const sets: Record<string, string> = {};
  const api = (path: string, body?: object) =>
    fetch(`${harness.oxtrail}/api/projects/${harness.seed.project}/error_tracking/${path}`, {
      method: body ? "POST" : "GET",
      headers: { authorization: `Bearer ${harness.seed.key}`, "content-type": "application/json" },
      body: body && JSON.stringify(body),
    }).then((response) => response.json());

  /** A dSYM as PostHog's CLI uploads one: its DWARF file deflated in a ZIP, in symbol data of type 5. */
  function dsym(dwarf: Buffer): Buffer {
    const deflated = deflateRawSync(dwarf);
    const head = Buffer.alloc(30);
    head.write("PK\x03\x04", 0, "latin1");
    head.writeUInt16LE(20, 4);
    head.writeUInt16LE(8, 8);
    head.writeUInt32LE(crc32(dwarf), 14);
    head.writeUInt32LE(deflated.length, 18);
    head.writeUInt32LE(dwarf.length, 22);
    head.writeUInt16LE(5, 26);
    const header = Buffer.alloc(31);
    header.write("posthog_error_tracking", 0, "ascii");
    header.writeUInt32LE(2, 22);
    header.writeUInt32LE(5, 26);
    return Buffer.concat([header, head, Buffer.from("dwarf"), deflated]);
  }

  beforeAll(async () => {
    const project = await fetch(`${harness.oxtrail}/api/projects/${harness.seed.project}/`, {
      headers: { authorization: `Bearer ${harness.seed.key}` },
    }).then((response) => response.json());
    const dwarf = readFileSync(new URL("../fixtures/dsym/shop.dwarf", import.meta.url));
    const files = { [uuid]: dsym(dwarf), [broken]: dsym(Buffer.from("not a debug file")) };
    const started = await api("symbol_sets/bulk_start_upload", {
      symbol_sets: Object.entries(files).map(([chunk_id, bytes]) => ({
        chunk_id,
        content_hash: chunk_id,
        content_length: bytes.length,
      })),
    });
    for (const [ref, bytes] of Object.entries(files)) {
      const target = started.id_map[ref];
      await fetch(target.presigned_put_url, { method: "PUT", body: new Uint8Array(bytes) });
      sets[ref] = target.symbol_set_id;
    }
    await api("symbol_sets/bulk_finish_upload", {
      content_hashes: Object.fromEntries(Object.entries(sets).map(([ref, id]) => [id, ref])),
    });
    // posthog-ios's failed checkout, sent until its frames resolve: the index is built after the upload.
    const frame = (module: string, offset: number) => ({
      platform: "apple",
      module,
      image_addr: `0x${image.toString(16)}`,
      instruction_addr: `0x${(image + offset).toString(16)}`,
    });
    const deadline = Date.now() + 60_000;
    for (;;) {
      await fetch(`${harness.oxtrail}/batch/`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({
          api_key: project.api_token,
          batch: [
            {
              event: "$exception",
              distinct_id: "alice",
              uuid: randomUUID(),
              properties: {
                $lib: "posthog-ios",
                $debug_images: [
                  { debug_id: uuid, image_addr: `0x${image.toString(16)}`, type: "macho" },
                ],
                $exception_list: [
                  {
                    type: "DsymCheckError",
                    value: "Payment provider unreachable",
                    stacktrace: {
                      type: "raw",
                      frames: [frame("shop", 0x760), frame("shop", 0x90c)],
                    },
                  },
                ],
              },
            },
          ],
        }),
      });
      const records = await api("stack_frames/batch_get/", { symbol_set: uuid });
      const failed = await api(`symbol_sets/${sets[broken]}/`);
      if (records.results?.length && failed.failure_reason) break;
      if (Date.now() > deadline) throw new Error("the dSYMs weren't read within 60 s");
      await new Promise((resolve) => setTimeout(resolve, 500));
    }
  });

  test("error-tracking-symbol-sets-list finds a dSYM by its debug id", () =>
    answers("error-tracking-symbol-sets-list", { ref: uuid }, sets[uuid]));
  test("error-tracking-symbol-sets-retrieve says why a dSYM can't be read", () =>
    answers(
      "error-tracking-symbol-sets-retrieve",
      { id: sets[broken] },
      broken,
      "Invalid debug file",
    ));
  test("query-error-tracking-issue-events shows the frames the dSYM resolved", async () => {
    const { results } = await api("query/issues/", {
      status: "all",
      searchQuery: "DsymCheckError",
    });
    await answers(
      "query-error-tracking-issue-events",
      { issueId: results[0].id },
      "Shop.checkOut(_:)",
      "Shop.swift",
    );
  });
});

describe("logs", () => {
  const hour = { dateRange: { date_from: "-1h" } };

  test("query-logs", () =>
    answers("query-logs", { query: hour }, "payment failed", "payment retried"));

  test("query-logs by severity and service", async () => {
    const query = { ...hour, severityLevels: ["error"], serviceNames: ["checkout"] };
    const answer = await answers("query-logs", { query }, "payment failed");
    expect(answer.text).not.toMatch("payment retried");
  });

  test("logs-count", async () => {
    const answer = await answers("logs-count", { query: hour });
    expect(oxtrailSaid(answer, /\/count\/$/).count).toBe(2);
  });

  test("logs-count-ranges", () => answers("logs-count-ranges", { query: hour }, "date_from"));
  test("logs-sparkline-query", () => answers("logs-sparkline-query", { query: hour }, "error"));
  test("logs-attributes-list", () => answers("logs-attributes-list", {}, "http.status_code"));
  test("logs-attributes-list for resources", () =>
    answers("logs-attributes-list", { attribute_type: "resource" }, "service.name"));
  test("logs-attribute-values-list", () =>
    answers("logs-attribute-values-list", { key: "http.status_code" }, "502"));
  test("logs-attribute-values-list for resources", () =>
    answers(
      "logs-attribute-values-list",
      { key: "service.name", attribute_type: "resource" },
      "checkout",
    ));
});

describe("session recordings", () => {
  test("query-session-recordings-list", () =>
    answers("query-session-recordings-list", { date_from: "-1d" }, harness.seed.session));
  test("query-session-recordings-list by an event property of the session", async () => {
    const step = (value: string) => [
      { type: "event", key: "step", operator: "exact", value: [value] },
    ];
    await answers(
      "query-session-recordings-list",
      { date_from: "-1d", properties: step("payment") },
      harness.seed.session,
    );
    const none = await answers("query-session-recordings-list", {
      date_from: "-1d",
      properties: step("shipping"),
    });
    expect(oxtrailSaid(none, /\/query\/$/).results).toEqual([]);
  });
  test("session-recording-get", () =>
    answers("session-recording-get", { id: harness.seed.session }, "https://shop.example/"));
  test("session-recording-console-logs-list", () =>
    answers("session-recording-console-logs-list", { id: harness.seed.session }, "Payment failed"));

  test("session-recording-delete", async () => {
    await answers("session-recording-delete", { id: harness.seed.session });
    const answer = await answers("query-session-recordings-list", { date_from: "-1d" });
    expect(oxtrailSaid(answer, /\/query\/$/).results).toEqual([]);
  });
});

describe("groups", () => {
  // PostHog's MCP server has its group tools from its build of 2026-12-01; an older one skips these.
  const groupTool = (name: string, run: () => Promise<unknown>) =>
    test(name, async (context) => {
      const { tools: listed } = await tools.listTools();
      if (!listed.some((tool) => tool.name === name)) context.skip();
      await run();
    });
  const acme = { group_type_index: 0, group_key: "acme" };

  groupTool("groups-types-list", () => answers("groups-types-list", {}, "company"));
  groupTool("groups-list", async () => {
    await answers("groups-list", { group_type_index: 0 }, "acme");
    const answer = await answers("groups-list", { group_type_index: 0, search: "nobody" });
    expect(oxtrailSaid(answer, /\/groups\/\?/).results).toEqual([]);
  });
  groupTool("groups-find", () => answers("groups-find", acme, "Acme", "pro"));
  groupTool("groups-create", () =>
    answers(
      "groups-create",
      { group_type_index: 0, group_key: "globex", group_properties: { name: "Globex" } },
      "globex",
    ),
  );
  groupTool("groups-update-property", () =>
    answers("groups-update-property", { ...acme, key: "seats", value: 12 }, "seats"),
  );
  groupTool("groups-delete-property", async () => {
    const answer = await answers("groups-delete-property", { ...acme, property_name: "plan" });
    expect(oxtrailSaid(answer, /\/delete_property\//).group_properties).not.toHaveProperty("plan");
  });
});

describe("feature flags", () => {
  const checkout = {
    key: "new-checkout",
    name: "New checkout",
    filters: {
      groups: [
        {
          properties: [
            { key: "email", type: "person", operator: "icontains", value: "@example.com" },
          ],
          rollout_percentage: 50,
        },
      ],
    },
    active: true,
  };
  const beta = {
    key: "company-beta",
    name: "Company beta",
    filters: {
      aggregation_group_type_index: 0,
      groups: [
        {
          properties: [
            { key: "plan", type: "group", group_type_index: 0, operator: "exact", value: ["pro"] },
          ],
          rollout_percentage: 100,
        },
      ],
    },
  };
  const flags: Record<string, number> = {};
  const flagPath = (key: string, action = "") =>
    new RegExp(`/feature_flags/${flags[key]}/${action ? `${action}/` : ""}$`);
  /** The group type a condition aggregates on, on the condition or the whole flag. */
  const aggregation = (filters: {
    aggregation_group_type_index?: number | null;
    groups: object[];
  }) =>
    (filters.groups[0] as { aggregation_group_type_index?: number | null })
      .aggregation_group_type_index ?? filters.aggregation_group_type_index;
  /** Oxtrail's API for the seeded "Shop" project, with the seeded personal key. */
  const shop = (path = "") => `${harness.oxtrail}/api/projects/${harness.seed.project}/${path}`;
  const auth = () => ({ authorization: `Bearer ${harness.seed.key}` });
  const read = async (path: string) => (await fetch(shop(path), { headers: auth() })).json();
  /** Sends `batch` through Oxtrail's `/batch/` with the Shop project's token. */
  async function capture(batch: object[]) {
    const { api_token } = await read("");
    const sent = await fetch(`${harness.oxtrail}/batch/`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ api_key: api_token, batch }),
    });
    expect(sent.status).toBe(200);
  }
  /** Waits up to 10 s for the writer: until `done` holds. */
  async function until(done: () => Promise<boolean>) {
    for (let attempt = 0; attempt < 200 && !(await done()); attempt++) {
      await new Promise((resolve) => setTimeout(resolve, 50));
    }
  }

  test("create-feature-flag, whose follow-up lookup of releases 404s harmlessly", async () => {
    for (const flag of [checkout, beta]) {
      const answer = await answers("create-feature-flag", flag, flag.key);
      const created = oxtrailSaid(answer, /\/feature_flags\/$/);
      expect(created).toMatchObject({ key: flag.key, active: true, deleted: false, version: 1 });
      flags[flag.key] = created.id;
    }
  });

  test("feature-flag-get-all", async () => {
    await answers("feature-flag-get-all", {}, "new-checkout", "company-beta");
    const answer = await answers("feature-flag-get-all", { search: "checkout" });
    expect(oxtrailSaid(answer, /\/feature_flags\/\?/).results).toHaveLength(1);
  });

  test("feature-flag-get-definition", async () => {
    const answer = await answers(
      "feature-flag-get-definition",
      { id: flags["new-checkout"] },
      "New checkout",
    );
    expect(oxtrailSaid(answer, flagPath("new-checkout")).filters.groups[0].rollout_percentage).toBe(
      50,
    );
  });

  test("feature-flag-get-definition-by-key", async () => {
    await answers("feature-flag-get-definition-by-key", { key: "company-beta" }, "Company beta");
    const miss = await answers("feature-flag-get-definition-by-key", { key: "no-such-flag" });
    expect(miss.text).toMatch(/found: false\nkey: no-such-flag/);
    expect(miss.exchanges.map(({ path }) => path)).toEqual([
      expect.stringMatching(/\/feature_flags\/\?.*key=no-such-flag/),
      expect.stringMatching(/\/feature_flags\/\?.*archived=true/),
    ]);
  });

  test("update-feature-flag keeps the group targeting the caller left out", async () => {
    const answer = await answers("update-feature-flag", {
      id: flags["company-beta"],
      filters: {
        groups: [
          {
            properties: [
              {
                key: "plan",
                type: "group",
                group_type_index: 0,
                operator: "exact",
                value: ["pro", "enterprise"],
              },
            ],
            rollout_percentage: 50,
          },
        ],
      },
    });
    expect(answer.exchanges.map(({ method }) => method)).toEqual(["GET", "PATCH"]);
    const updated = JSON.parse(answer.exchanges[1].answer);
    expect(aggregation(updated.filters)).toBe(0);
    expect(updated.filters.groups[0]).toMatchObject({
      rollout_percentage: 50,
      properties: [{ value: ["pro", "enterprise"] }],
    });
    expect(updated.version).toBe(2);
  });

  test("update-feature-flag turns a group filter of another group type into guidance", async () => {
    const answer = await call("update-feature-flag", {
      id: flags["company-beta"],
      filters: {
        groups: [
          {
            aggregation_group_type_index: 0,
            properties: [
              {
                key: "plan",
                type: "group",
                group_type_index: 1,
                operator: "exact",
                value: ["pro"],
              },
            ],
            rollout_percentage: 100,
          },
        ],
      },
    });
    expect(answer.isError).toBe(true);
    expect(answer.text).toMatch("is on a different group type than its condition aggregates on");
    expect(answer.exchanges.map(({ method }) => method)).toEqual(["GET", "PATCH"]);
    expect(JSON.parse(answer.exchanges[1].answer)).toMatchObject({
      type: "validation_error",
      code: "cross_field.group_property_type_index_mismatch",
      attr: "filters",
    });
  });

  test("feature-flag-disable and feature-flag-enable", async () => {
    const disabled = await answers("feature-flag-disable", { id: flags["new-checkout"] });
    expect(oxtrailSaid(disabled, flagPath("new-checkout", "disable")).active).toBe(false);
    const enabled = await answers("feature-flag-enable", { id: flags["new-checkout"] });
    expect(oxtrailSaid(enabled, flagPath("new-checkout", "enable")).active).toBe(true);
  });

  test("feature-flag-roll-out-to-everyone", async () => {
    const read = await answers("feature-flag-get-definition", { id: flags["new-checkout"] });
    const { version } = oxtrailSaid(read, flagPath("new-checkout"));
    const answer = await answers("feature-flag-roll-out-to-everyone", {
      id: flags["new-checkout"],
      version,
    });
    const rolled = oxtrailSaid(answer, flagPath("new-checkout", "roll_out_to_everyone"));
    expect(rolled.filters.groups[0]).toMatchObject({ properties: [], rollout_percentage: 100 });
    expect(rolled.version).toBe(version + 1);
  });

  test("feature-flag-set-release-condition-rollout", async () => {
    const read = await answers("feature-flag-get-definition", { id: flags["company-beta"] });
    const { version } = oxtrailSaid(read, flagPath("company-beta"));
    const answer = await answers("feature-flag-set-release-condition-rollout", {
      id: flags["company-beta"],
      condition_index: 0,
      rollout_percentage: 30,
      version,
    });
    const changed = oxtrailSaid(answer, flagPath("company-beta", "set_release_condition_rollout"));
    expect(changed.filters.groups[0].rollout_percentage).toBe(30);
  });

  test("feature-flags-evaluation-reasons-retrieve", async () => {
    const keys = ["new-checkout", "company-beta"];
    const alone = await answers("feature-flags-evaluation-reasons-retrieve", {
      distinct_id: "alice",
      flag_keys: keys,
    });
    expect(oxtrailSaid(alone, /\/evaluation_reasons\/\?/)).toMatchObject({
      "new-checkout": {
        value: true,
        evaluation: { reason: "condition_match", condition_index: 0 },
      },
      "company-beta": { value: false, evaluation: { reason: "no_group_type" } },
    });
    // The groups tests deleted acme's `plan`; it comes back so the stored group decides.
    await capture([
      {
        event: "$groupidentify",
        distinct_id: "alice",
        timestamp: new Date().toISOString(),
        properties: { $group_type: "company", $group_key: "acme", $group_set: { plan: "pro" } },
      },
    ]);
    await until(
      async () =>
        (await read("groups/find/?group_type_index=0&group_key=acme")).group_properties?.plan ===
        "pro",
    );
    const grouped = await answers("feature-flags-evaluation-reasons-retrieve", {
      distinct_id: "alice",
      flag_keys: ["company-beta"],
      groups: JSON.stringify({ company: "acme" }),
    });
    // sha1("company-beta.acme") puts acme at 41%, past the 30% rollout.
    expect(oxtrailSaid(grouped, /\/evaluation_reasons\/\?/)).toEqual({
      "company-beta": {
        value: false,
        evaluation: expect.objectContaining({ reason: "out_of_rollout_bound", condition_index: 0 }),
      },
    });
  });

  test("feature-flags-test-evaluation-create", async () => {
    const person = await answers("feature-flags-test-evaluation-create", {
      id: flags["new-checkout"],
      distinct_id: "alice",
    });
    expect(oxtrailSaid(person, flagPath("new-checkout", "test_evaluation"))).toMatchObject({
      flag_key: "new-checkout",
      result: true,
      reason: "condition_match",
      condition_index: 0,
      person_properties: { email: "alice@example.com" },
      evaluation_distinct_id: "alice",
    });
    const group = await answers("feature-flags-test-evaluation-create", {
      id: flags["company-beta"],
      person_id: harness.seed.person,
      groups: { company: "acme" },
    });
    expect(oxtrailSaid(group, flagPath("company-beta", "test_evaluation"))).toMatchObject({
      flag_key: "company-beta",
      result: false,
      reason: "out_of_rollout_bound",
      condition_index: 0,
    });
  });

  test("feature-flags-my-flags-retrieve", async () => {
    const answer = await answers(
      "feature-flags-my-flags-retrieve",
      { flag_keys: ["new-checkout"] },
      "new-checkout",
    );
    expect(oxtrailSaid(answer, /\/my_flags\/\?/)).toEqual([
      { feature_flag: expect.objectContaining({ key: "new-checkout" }), value: true },
    ]);
  });

  test("feature-flags-status-retrieve, before and after a $feature_flag_called", async () => {
    const unused = await answers("feature-flags-status-retrieve", { id: flags["new-checkout"] });
    expect(oxtrailSaid(unused, flagPath("new-checkout", "status"))).toMatchObject({
      status: "active",
      reason: "Flag has no usage data yet",
    });
    await capture([
      {
        event: "$feature_flag_called",
        distinct_id: "alice",
        timestamp: new Date().toISOString(),
        properties: { $feature_flag: "new-checkout", $feature_flag_response: true },
      },
    ]);
    const status = `feature_flags/${flags["new-checkout"]}/status/`;
    await until(async () => (await read(status)).reason === "Flag was called today");
    const called = await answers(
      "feature-flags-status-retrieve",
      { id: flags["new-checkout"] },
      "Flag was called today",
    );
    expect(oxtrailSaid(called, flagPath("new-checkout", "status")).status).toBe("active");
    const listed = await answers("feature-flag-get-all", { search: "new-checkout" });
    const [row] = oxtrailSaid(listed, /\/feature_flags\/\?/).results;
    expect(Date.now() - Date.parse(row.last_called_at)).toBeLessThan(60_000);
  });

  test("feature-flag-archive and feature-flag-unarchive", async () => {
    await answers("feature-flag-disable", { id: flags["company-beta"] });
    const archived = await answers("feature-flag-archive", { id: flags["company-beta"] });
    expect(oxtrailSaid(archived, flagPath("company-beta", "archive")).archived).toBe(true);
    const unarchived = await answers("feature-flag-unarchive", { id: flags["company-beta"] });
    expect(oxtrailSaid(unarchived, flagPath("company-beta", "unarchive")).archived).toBe(false);
  });

  test("feature-flags-dependent-flags-retrieve, -activity-retrieve and -bulk-keys-retrieve", async () => {
    const dependents = await answers("feature-flags-dependent-flags-retrieve", {
      id: flags["company-beta"],
    });
    expect(oxtrailSaid(dependents, /\/dependent_flags\/$/)).toEqual([]);
    const activity = await answers("feature-flags-activity-retrieve", {
      id: flags["company-beta"],
    });
    expect(oxtrailSaid(activity, /\/activity\//).results).toEqual([]);
    const keys = await answers("feature-flags-bulk-keys-retrieve", {
      ids: [flags["new-checkout"]],
    });
    expect(oxtrailSaid(keys, /\/bulk_keys\/$/).keys).toEqual({
      [flags["new-checkout"]]: "new-checkout",
    });
  });

  test("delete-feature-flag and feature-flag-restore", async () => {
    const deleted = await answers("delete-feature-flag", { id: flags["company-beta"] });
    expect(oxtrailSaid(deleted, flagPath("company-beta")).deleted).toBe(true);
    const restored = await answers("feature-flag-restore", { id: flags["company-beta"] });
    expect(oxtrailSaid(restored, flagPath("company-beta"))).toMatchObject({
      key: "company-beta",
      deleted: false,
    });
  });

  test("feature-flag-rules-update gets PostHog's refusal of rules v2", async () => {
    const answer = await call("feature-flag-rules-update", {
      id: flags["new-checkout"],
      version: 1,
      filters: { version: 2, return_type: "boolean", default_value: false, rules: [] },
    });
    expect(answer.isError).toBe(true);
    expect(answer.text).toMatch("filters.version is reserved. Remove it from the request.");
  });

  test("feature-flags-bulk-update-tags-create and feature-flags-bulk-delete-create", async () => {
    const ids = [flags["new-checkout"], flags["company-beta"]];
    const tagged = await answers("feature-flags-bulk-update-tags-create", {
      ids,
      action: "add",
      tags: ["Beta"],
    });
    expect(oxtrailSaid(tagged, /\/bulk_update_tags\/$/).updated).toHaveLength(2);
    const deleted = await answers("feature-flags-bulk-delete-create", { ids });
    expect(oxtrailSaid(deleted, /\/bulk_delete\/$/).deleted).toHaveLength(2);
  });
});

describe("surveys", () => {
  let survey = "";
  let questions: string[] = [];
  const surveyPath = () => new RegExp(`/surveys/${survey}/$`);

  /** Sends survey events to Oxtrail as posthog-js does, then waits until the stats count `sent` responses. */
  async function respond(sent: number, events: [string, string, object][]) {
    const auth = {
      authorization: `Bearer ${harness.seed.key}`,
      "content-type": "application/json",
    };
    const at = `${harness.oxtrail}/api/projects/${harness.seed.project}`;
    const project = await (await fetch(`${at}/`, { headers: auth })).json();
    const batch = events.map(([event, user, properties]) => ({
      event,
      distinct_id: user,
      timestamp: new Date().toISOString(),
      properties: { $survey_id: survey, ...properties },
    }));
    const sentTo = await fetch(`${harness.oxtrail}/batch/`, {
      method: "POST",
      headers: auth,
      body: JSON.stringify({ api_key: project.api_token, batch }),
    });
    expect(sentTo.status).toBe(200);
    for (let attempt = 0; attempt < 200; attempt++) {
      const stats = await (await fetch(`${at}/surveys/${survey}/stats/`, { headers: auth })).json();
      if (stats.stats?.["survey sent"]?.total_count === sent) return;
      await new Promise((resolve) => setTimeout(resolve, 50));
    }
    throw new Error(`the stats never counted ${sent} responses`);
  }

  test("survey-create", async () => {
    const answer = await answers(
      "survey-create",
      {
        name: "Checkout feedback",
        type: "popover",
        questions: [
          { type: "rating", question: "How easy was checkout?", scale: 5, display: "number" },
          { type: "open", question: "What would make it easier?", optional: true },
        ],
      },
      "Checkout feedback",
    );
    const created = oxtrailSaid(answer, /\/surveys\/$/);
    survey = created.id;
    questions = created.questions.map((question: { id: string }) => question.id);
    expect(created.start_date).toBeNull();
  });

  test("surveys-get-all", () => answers("surveys-get-all", { search: "checkout" }, survey));
  test("survey-get", () => answers("survey-get", { id: survey }, "What would make it easier?"));

  test("survey-update", async () => {
    const answer = await answers(
      "survey-update",
      { id: survey, name: "Checkout feedback, December" },
      "Checkout feedback, December",
    );
    expect(oxtrailSaid(answer, surveyPath()).questions[0].id).toBe(questions[0]);
  });

  test("survey-launch", async () => {
    const answer = await answers("survey-launch", { id: survey });
    expect(oxtrailSaid(answer, /\/launch\/$/).start_date).not.toBeNull();
  });

  test("survey-stats", async () => {
    await respond(2, [
      ["survey shown", "alice", {}],
      ["survey sent", "alice", { [`$survey_response_${questions[0]}`]: "5" }],
      ["survey shown", "bob", {}],
      [
        "survey sent",
        "bob",
        {
          [`$survey_response_${questions[0]}`]: "2",
          [`$survey_response_${questions[1]}`]: "A guest checkout",
        },
      ],
      ["survey shown", "carol", {}],
      ["survey dismissed", "carol", {}],
    ]);
    const answer = await answers(
      "survey-stats",
      { id: survey, include_per_question_stats: true },
      "survey sent",
    );
    const { stats, rates } = oxtrailSaid(answer, /\/stats\//);
    expect(stats["survey shown"].unique_persons).toBe(3);
    expect(stats["survey sent"].unique_persons).toBe(2);
    expect(stats["survey dismissed"].unique_persons).toBe(1);
    expect(rates.response_rate).toBe(66.67);
  });

  test("surveys-global-stats", async () => {
    const answer = await answers("surveys-global-stats", {}, "response_rate");
    expect(oxtrailSaid(answer, /\/surveys\/stats\//).stats["survey sent"].total_count).toBe(2);
  });

  test("surveys-responses-list", async () => {
    const answer = await answers("surveys-responses-list", { id: survey }, "A guest checkout");
    const { results } = oxtrailSaid(answer, /\/responses\//);
    expect(results.map((row: { distinct_id: string }) => row.distinct_id).sort()).toEqual([
      "alice",
      "bob",
    ]);
  });

  test("surveys-responses-list by score", async () => {
    const answer = await answers("surveys-responses-list", {
      id: survey,
      question_id: questions[0],
      score_lte: 3,
    });
    const { results } = oxtrailSaid(answer, /\/responses\//);
    expect(results.map((row: { distinct_id: string }) => row.distinct_id)).toEqual(["bob"]);
  });

  test("surveys-responses-list with exclude_archived leaves out an archived response", async () => {
    const listed = oxtrailSaid(
      await answers("surveys-responses-list", { id: survey }),
      /\/responses\//,
    );
    const bob = listed.results.find((row: { distinct_id: string }) => row.distinct_id === "bob");
    const at = `${harness.oxtrail}/api/projects/${harness.seed.project}/surveys/${survey}`;
    const archived = await fetch(`${at}/responses/${bob.uuid}/archive/`, {
      method: "POST",
      headers: { authorization: `Bearer ${harness.seed.key}` },
    });
    expect([archived.status, await archived.json()]).toEqual([200, 200]);
    const answer = await answers("surveys-responses-list", { id: survey, exclude_archived: true });
    const { results } = oxtrailSaid(answer, /\/responses\//);
    expect(results.map((row: { distinct_id: string }) => row.distinct_id)).toEqual(["alice"]);
  });

  test("survey-stop", async () => {
    const answer = await answers("survey-stop", { id: survey });
    expect(oxtrailSaid(answer, /\/stop\/$/).end_date).not.toBeNull();
  });

  test("survey-delete archives the survey, as PostHog's tool does", async () => {
    const answer = await answers("survey-delete", { id: survey });
    expect(oxtrailSaid(answer, surveyPath()).archived).toBe(true);
    const listed = await answers("surveys-get-all", { archived: false });
    expect(oxtrailSaid(listed, /\/surveys\/\?/).results).toEqual([]);
  });
});

describe("annotations", () => {
  let id = 0;

  test("annotation-create", async () => {
    const answer = await answers(
      "annotation-create",
      { content: "Shipped the MCP release", date_marker: "2026-12-01T09:30:00Z", scope: "project" },
      "Shipped the MCP release",
    );
    const created = oxtrailSaid(answer, /\/annotations\/$/);
    expect(created).toMatchObject({ date_marker: "2026-12-01T09:30:00Z", creation_type: "USR" });
    id = created.id;
  });
  test("annotations-list finds it by its words, 100 a page", async () => {
    const answer = await answers("annotations-list", { search: "MCP release" }, "Shipped");
    expect(answer.exchanges.some(({ path }) => /limit=100/.test(path))).toBe(true);
    expect(
      oxtrailSaid(answer, /\/annotations\/\?/).results.map((row: { id: number }) => row.id),
    ).toEqual([id]);
  });
  test("annotation-retrieve", () =>
    answers("annotation-retrieve", { id }, "Shipped the MCP release"));
  test("annotations-partial-update", async () => {
    const answer = await answers(
      "annotations-partial-update",
      { id, content: "Shipped the MCP release to everyone", scope: "organization" },
      "to everyone",
    );
    expect(oxtrailSaid(answer, /\/annotations\/\d+\/$/).scope).toBe("organization");
  });
  test("annotation-create with the recording scope is refused as PostHog refuses it", async () => {
    const answer = await call("annotation-create", { content: "x", scope: "recording" });
    expect(answer.isError).toBe(true);
    expect(answer.text).toMatch("Recording scope is deprecated");
  });
  test("annotation-delete soft-deletes it", async () => {
    await answers("annotation-delete", { id });
    const listed = await answers("annotations-list", { search: "MCP release" });
    expect(oxtrailSaid(listed, /\/annotations\/\?/).results).toEqual([]);
    const gone = await call("annotation-retrieve", { id });
    expect(gone.isError).toBe(true);
    expect(gone.text).toMatch("No Annotation matches the given query.");
  });
});

describe("tools Oxtrail has no endpoint for", () => {
  const id = 1;
  for (const [tool, args, feature] of [
    ["feature-flag-get-version", { id, version_number: 1 }, "feature flags versions"],
    [
      "feature-flag-restore-version",
      { id, version_number: 1, version: 1 },
      "feature flags versions restore",
    ],
    [
      "feature-flags-user-blast-radius-create",
      { condition: { properties: [], rollout_percentage: 100 } },
      "feature flags user blast radius",
    ],
    ["scheduled-changes-list", {}, "scheduled changes"],
    ["change-feed-list", {}, "the change feed"],
  ] as const) {
    test(`${tool} says Oxtrail doesn't serve ${feature}`, async () => {
      const answer = await call(tool, args);
      expect(answer.isError).toBe(true);
      expect(answer.text).toMatch("posthog-error-detail");
      expect(answer.text).toMatch(`Oxtrail doesn't serve ${feature} yet.`);
    });
  }

  test("surveys-summarize-responses-create says Oxtrail doesn't serve survey summaries", async () => {
    const answer = await call("surveys-summarize-responses-create", {
      id: "0b1f6f3a-0c51-4c7e-9b5e-2b8f8f8f8f8f",
    });
    expect(answer.isError).toBe(true);
    expect(answer.text).toMatch("Oxtrail doesn't serve survey summaries yet.");
  });
  test("error-tracking-suppression-rules-list says Oxtrail doesn't serve them", async () => {
    const answer = await call("error-tracking-suppression-rules-list");
    expect(answer.isError).toBe(true);
    expect(answer.text).toMatch("Oxtrail doesn't serve error tracking suppression rules yet.");
  });
});
