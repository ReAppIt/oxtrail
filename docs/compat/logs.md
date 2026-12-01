# Logs

Taken from PostHog's logs intake (`rust/capture-logs`, MIT, "Copyright (c) 2023 PostHog"), its logs API
(`products/logs/backend/`), the MCP server's logs tools, and the senders: posthog-js and the native SDKs'
`captureLog`, and Convex's PostHog log stream. Read on 2026-12-01. Oxtrail's code: `src/logs/`.

## 1. Intake: `POST /i/v1/logs` (also `/i/v1/logs/`, `/v1/logs`)

- Token: the `Authorization` header when there is one (`Bearer <token>`, or the token alone), else `?token=`.
  Missing → 401 `{"error": "No token provided"}`; empty, over 64 characters, not ASCII, NUL, or a personal key
  (`phx_`) → 401 `Invalid project API key (<reason>)…`. **An unknown token answers 200** and its logs are dropped,
  as PostHog does.
- Body: OTLP protobuf (`ExportLogsServiceRequest`), else OTLP/JSON, else JSON lines of requests, whatever the
  `Content-Type`. Gzip by `Content-Encoding`, by posthog-js's `?compression=gzip-js`, or by gzip's magic bytes;
  `deflate` too; other encodings → 415. Over 2 MiB, before or after decompression → 413. Undecodable → 400.
- Answer, once the rows are stored: 200 with an empty `application/x-protobuf` body for protobuf requests, `{}`
  otherwise. When they can't be stored now, 503, which the SDKs retry. The rows go through the writer that
  stores events, between event batches. CORS mirrors the origin, for browsers.
- One row per log record: `timestamp` (from `timeUnixNano`; 0 means now; more than 24 hours off means now, the
  original kept in the attribute `posthog.original_timestamp`), `observed_timestamp` (when received), `body` (a
  string as is, anything else as JSON text), `severity_text`/`severity_number` (a number above 0 decides: 1–4 trace,
  5–8 debug, 9–12 info, 13–16 warn, 17–20 error, 21–24 fatal; else a level in a JSON body, else the text; unknown is
  info), `attributes` and `resource_attributes` (strings as they are, other values as JSON text, missing as `""`),
  `service_name` (the resource's `service.name`, `""` without), `resource_fingerprint` (a hash of the resource's
  attributes, as a decimal string), `instrumentation_scope` (`name@version`), `event_name`, `trace_id`, `span_id`.
- Not yet: retention (PostHog keeps 14 days by default), log-pattern masking, the Datadog, Vercel and Firehose
  routes, traces and metrics.

## 2. Querying: `/api/projects/:id/logs/<action>/` (also under `/api/environments/`)

Bodies are `{"query": {...}}`. Filters: `dateRange` (relative or ISO, exact, `-1h` by default except for `query`,
where it's required), `severityLevels`, `serviceNames`, `searchTerm` (in the body, ignoring case), `filterGroup` (a
list, or AND/OR groups, of `{key, type, operator, value}` with `type` `log` (keys `message`, `severity_level`,
`service_name`, `trace_id`, `span_id`, `event_name`), `log_attribute` or `log_resource_attribute`, and the operators
of event filters), `sessionId` (any of PostHog's session keys, in attributes or resource attributes),
`resourceFingerprint`.

| Action | Answer |
|---|---|
| `POST query/` (+ `orderBy` `latest`/`earliest`, `limit` 1000 up to 2000, `after` cursor, `excludeAttributes`) | `{query, results, hasMore, nextCursor, maxExportableLogs: 10000, columns: null}`; each row `{uuid, trace_id, span_id (uppercase hex, zeros when unset), body, attributes, timestamp, observed_timestamp, severity_text, severity_number, level, resource_attributes, resource_fingerprint, instrumentation_scope, event_name, live_logs_checkpoint}`. The cursor is base64 of `{"timestamp", "uuid"}` |
| `POST count/` | `{count}` over `[from, to)` |
| `POST count-ranges/` (+ `targetBuckets`, 10, at most 100) | `{ranges: [{date_from, date_to, count}], interval: "5m"}`, empty buckets left out |
| `POST sparkline/` (+ `sparklineBreakdownBy` `severity` or `service`) | `[{time, severity\|service, count}]` over about 50 buckets; the top 10 values, the rest as `$$_posthog_breakdown_other_$$`; empty buckets as `(no value)`, 0 |
| `GET attributes/?attribute_type=log\|resource&search=&limit=&offset=&dateRange=` | `{results: [{name, propertyFilterType, matchedOn: "key"}], count}` |
| `GET values/?key=&attribute_type=&value=&limit=&offset=` | `{results: [{id, name, count}], refreshing: false}`, most frequent first |
| `GET has_logs/` | `{hasLogs}` |

Not yet: `facet_values`, `impact`, `group-by`, `services`, `patterns`, `context`, anomalies, alerts, saved views and
`customColumns`, `personId`.
