import type { eventWithTime } from "posthog-js/dist/rrweb";

/** An rrweb event as stored: maybe with posthog-js's `cv: "2024-10"` gzipped fields, maybe a mobile frame. */
export type StoredEvent = {
  type: number;
  timestamp: number;
  data: unknown;
  cv?: string;
  [key: string]: unknown;
};

type Data = Record<string, unknown>;

/** The events of JSON lines of `[windowId, event]`; lines that don't parse are skipped. */
export function parseLines(text: string): StoredEvent[] {
  const events: StoredEvent[] = [];
  for (const line of text.split("\n")) {
    if (!line) continue;
    try {
      const parsed: unknown = JSON.parse(line);
      const event = Array.isArray(parsed) ? parsed[1] : parsed;
      if (isEvent(event)) events.push(event);
    } catch {
      // A broken line loses one event, not the recording.
    }
  }
  return events;
}

function isEvent(value: unknown): value is StoredEvent {
  return (
    typeof value === "object" &&
    value !== null &&
    typeof (value as Data).type === "number" &&
    typeof (value as Data).timestamp === "number"
  );
}

/** posthog-js's packed field: one char per gzip byte. */
async function unzip(packed: unknown): Promise<unknown> {
  if (typeof packed !== "string" || packed === "") return packed;
  const bytes = new Uint8Array(packed.length);
  for (let index = 0; index < packed.length; index++)
    bytes[index] = packed.charCodeAt(index) & 0xff;
  const stream = new Blob([bytes]).stream().pipeThrough(new DecompressionStream("gzip"));
  return JSON.parse(await new Response(stream).text());
}

/** Undoes posthog-js's `cv: "2024-10"` compression, as PostHog's player does. */
export async function decompress(event: StoredEvent): Promise<StoredEvent> {
  if (event.cv !== "2024-10") return event;
  const { cv: _cv, ...plain } = event;
  try {
    if (event.type === 2 && typeof event.data === "string") {
      return { ...plain, data: await unzip(event.data) };
    }
    if (event.type === 3 && typeof event.data === "object" && event.data !== null) {
      const data = { ...(event.data as Data) };
      const fields =
        data.source === 8
          ? ["adds", "removes"]
          : data.source === 0
            ? ["adds", "removes", "texts", "attributes"]
            : [];
      for (const field of fields) {
        if (field in data) data[field] = await unzip(data[field]);
      }
      return { ...plain, data };
    }
  } catch {
    // Left packed: the replayer skips what it can't apply.
  }
  return plain as StoredEvent;
}

type Wireframe = {
  id: number;
  x?: number;
  y?: number;
  width: number;
  height: number;
  base64?: string;
};

const BODY_ID = 5;

function dataUri(base64: string) {
  const clean = base64.replace(/\r?\n/g, "");
  return clean.startsWith("data:") ? clean : `data:image/png;base64,${clean}`;
}

/** A page holding the mobile SDK's screenshots where it drew them. */
function screenshotPage(timestamp: number, wireframes: Iterable<Wireframe>): StoredEvent {
  let id = 100;
  const images = [...wireframes]
    .filter((wireframe) => wireframe.base64)
    .map((wireframe) => ({
      type: 2,
      id: id++,
      tagName: "img",
      childNodes: [],
      attributes: {
        src: dataUri(wireframe.base64 ?? ""),
        alt: "",
        style: `position:absolute;left:${wireframe.x ?? 0}px;top:${wireframe.y ?? 0}px;width:${wireframe.width}px;height:${wireframe.height}px`,
      },
    }));
  return {
    type: 2,
    timestamp,
    data: {
      initialOffset: { top: 0, left: 0 },
      node: {
        type: 0,
        id: 1,
        childNodes: [
          { type: 1, id: 2, name: "html", publicId: "", systemId: "" },
          {
            type: 2,
            id: 3,
            tagName: "html",
            attributes: {},
            childNodes: [
              { type: 2, id: 4, tagName: "head", attributes: {}, childNodes: [] },
              {
                type: 2,
                id: BODY_ID,
                tagName: "body",
                attributes: { style: "margin:0;position:relative;overflow:hidden;background:#000" },
                childNodes: images,
              },
            ],
          },
        ],
      },
    },
  };
}

/**
 * Turns the mobile SDKs' screenshot frames into pages rrweb can replay: each frame, or each
 * change to one, becomes a full snapshot; touches point at the page.
 */
export function mobileToWeb(events: StoredEvent[]): StoredEvent[] {
  const frames = new Map<number, Wireframe>();
  return events.map((event) => {
    const data = (typeof event.data === "object" && event.data !== null ? event.data : {}) as Data;
    if (event.type === 2 && Array.isArray(data.wireframes)) {
      frames.clear();
      for (const wireframe of data.wireframes as Wireframe[]) frames.set(wireframe.id, wireframe);
      return screenshotPage(event.timestamp, frames.values());
    }
    if (event.type === 3 && data.source === 0 && ("updates" in data || "adds" in data)) {
      for (const change of [
        ...((data.adds as Data[]) ?? []),
        ...((data.updates as Data[]) ?? []),
      ]) {
        const wireframe = change.wireframe as Wireframe | undefined;
        if (wireframe) frames.set(wireframe.id, wireframe);
      }
      for (const removed of (data.removes as Data[]) ?? []) frames.delete(removed.id as number);
      return screenshotPage(event.timestamp, frames.values());
    }
    if (event.type === 3 && data.source === 2) {
      return { ...event, data: { ...data, id: BODY_ID } };
    }
    return event;
  });
}

/** Stored events ready for rrweb's replayer, in time order. */
export async function prepare(events: StoredEvent[]): Promise<eventWithTime[]> {
  const plain = (await Promise.all(events.map(decompress))).sort(
    (a, b) => a.timestamp - b.timestamp,
  );
  const mobile = plain.some(
    (event) =>
      event.type === 2 &&
      typeof event.data === "object" &&
      event.data !== null &&
      "wireframes" in event.data,
  );
  return (mobile ? mobileToWeb(plain) : plain) as unknown as eventWithTime[];
}
