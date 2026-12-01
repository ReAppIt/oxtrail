import { writeFileSync } from "node:fs";
import { gunzipSync } from "node:zlib";
import type { Request } from "playwright";
import { defineConfig } from "vite-plus";
import { playwright } from "vite-plus/test/browser-playwright";
import type { BrowserCommand } from "vite-plus/test/node";

// Set by tests/sdk_browser.rs and tests/sdk_node.rs, which run Oxtrail and read back what it stored.
const {
  OXTRAIL_HOST: host = "",
  OXTRAIL_TOKEN: token = "",
  OXTRAIL_SENT: sentFile = "",
} = process.env;

export type SentEvent = { uuid: string; event: string; distinct_id: string };
const sent: SentEvent[] = [];
const problems: string[] = [];

/** The events in one capture request, whatever encoding posthog-js chose. */
function eventsIn(request: Request): SentEvent[] {
  const body = request.postDataBuffer() ?? Buffer.alloc(0);
  const text = body[0] === 0x1f && body[1] === 0x8b ? gunzipSync(body).toString() : body.toString();
  const data = JSON.parse(text);
  const events = Array.isArray(data) ? data : (data.batch ?? [data]);
  return events.map(({ uuid, event, properties }: Record<string, any>) => ({
    uuid,
    event,
    distinct_id: properties.distinct_id,
  }));
}

// Known gap: posthog-js lazy-loads its surveys bundle from /static/, which Oxtrail does not serve yet.
const knownGap = (url: string) => url.startsWith(`${host}/static/`);

/** Records every exchange between the test page and Oxtrail; returns where Oxtrail is. */
const watchOxtrail: BrowserCommand<[]> = async ({ page }) => {
  // Passing the requests through a route, unchanged, is what lets Playwright read beacon bodies.
  await page.route(
    (url) => url.href.startsWith(host),
    (route) => route.continue(),
  );
  page.on("console", (message) => {
    if (message.type() === "error" && !knownGap(message.location().url))
      problems.push(message.text());
  });
  page.on("requestfailed", (request) => {
    if (request.url().startsWith(host) && !knownGap(request.url())) {
      problems.push(`${request.url()}: ${request.failure()?.errorText}`);
    }
  });
  page.on("response", (response) => {
    if (!response.url().startsWith(host) || knownGap(response.url())) return;
    if (!response.ok()) problems.push(`${response.status()} ${response.url()}`);
    else if (["/e/", "/i/v0/e/"].includes(new URL(response.url()).pathname)) {
      sent.push(...eventsIn(response.request()));
    }
  });
  return { host, token };
};

export default defineConfig({
  lint: { options: { typeAware: true, typeCheck: true } },
  test: {
    projects: [
      { test: { name: "node", include: ["node.test.ts"] } },
      {
        test: {
          name: "browser",
          include: ["browser.test.ts"],
          browser: {
            enabled: true,
            headless: true,
            provider: playwright(),
            instances: [{ browser: "chromium" }],
            screenshotFailures: false,
            commands: {
              watchOxtrail,
              oxtrailTraffic: () => ({ sent, problems }),
              saveSentEvents: () => writeFileSync(sentFile, JSON.stringify(sent)),
            },
          },
        },
      },
    ],
  },
});
