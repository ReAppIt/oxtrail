# Error tracking

Taken from PostHog's exception processor cymbal (`rust/cymbal`, MIT, "Copyright (c) 2023 PostHog"), its error
tracking API (`products/error_tracking/backend/`), its SDKs' `captureException`, its MCP server's error tracking
tools, and Sentry's public SDK documentation (`getsentry/sentry-docs`) and JavaScript SDK, read on 2026-12-01.
Nothing comes from PostHog's `ee/` or from Sentry's Relay. Oxtrail's code: `src/errors/`. Checked with PostHog's MCP server in `tests/mcp`.

## 1. `$exception` events

PostHog's SDKs send `$exception` events with `$exception_list`: items `{type, value, mechanism, stacktrace: {type:
"raw", frames}}`, outermost first, frames oldest first. At intake (`src/errors/mod.rs`):

- An `$exception` without a non-empty `$exception_list`, or with an item without `type`, is stored as is and
  belongs to no issue. Types are cut to 255 bytes, values to 10,000.
- Every frame counts, as in cymbal, which caps neither frames nor exceptions; the event's 1 MiB limit, checked
  before its frames are read, bounds them, and the written-back lists are deduplicated in one pass.
- Frames are resolved as cymbal does without symbol files or source maps (Oxtrail fetches no scripts):
  `web:javascript` keeps the URL's path as the source and the function as its name, except past column 300,
  which reads as minified (name unresolved); `node:javascript` keeps the file name and `node_modules` frames are not
  the app's; `java` keeps the class as module and the mangled name; `dart` keeps `abs_path`; `custom` its `lang` and
  `module`; others their file and function.
- The fingerprint is the client's `$exception_fingerprint` when set (hashed with SHA-512 beyond 64 bytes), else
  PostHog's **V2**: SHA-512 hex over, per exception, its type (and its message when it has no stack trace, with
  quoted text as `'*'`, hex and ids as `*`, numbers as `#`, cut to 200 characters), then per frame its file name
  (no query, no directories, build hashes as `*`), module and resolved name (or mangled name and language). The
  same browser `TypeError` from posthog-js and from Sentry's browser SDK gets the same fingerprint. One
  deviation: frames whose function contains `sentryWrapped` (Sentry's event wrapper, which Sentry's own SDK strips
  and posthog-js keeps) don't count, so an error both SDKs report lands in one issue.
- Written back on the event: `$exception_types`, `$exception_values`, `$exception_sources` and
  `$exception_functions` (of the app's own frames), `$exception_handled`, `$exception_fingerprint`,
  `$exception_fingerprint_version` (`v2`) and, once stored, `$exception_issue_id`. What clients send under those
  names is dropped.

## 2. Issues

- Each fingerprint belongs to one issue; a new one makes an issue named after the first exception's type, described
  by its message (or `$issue_name` / `$issue_description`), with a severity from `$issue_severity` or from
  `$exception_level`: fatal or critical are critical, warnings medium, info and debug low, errors medium when
  handled and high when not.
- A new event on a resolved issue makes it active again; events of a suppressed issue are dropped.
- Events find their issue through their fingerprint when queried.

## 3. Sentry SDKs

- DSN: `http(s)://<project token>@<oxtrail host>/<project id>`, shown in the project's settings. The id is the
  project's number ([definitions.md](definitions.md) §1), an integer as Sentry's SDKs need; the token is the
  project's API token.
- `POST /api/<number>/envelope/` and `/api/<number>/store/`, signed by `?sentry_key=`, `X-Sentry-Auth: Sentry
  sentry_key=…` or the envelope's `dsn`; a wrong key answers 401, none 403. A key outside the body is checked
  before the body is read. Bodies may be gzip or deflate, by `Content-Encoding` or gzip's magic; other encodings
  answer 400. CORS answers browsers and exposes `Retry-After`, `X-Sentry-Rate-Limits` and `X-Sentry-Error`.
- Limits (Oxtrail's): 2 MiB on the wire, 20 MiB decompressed, and 1 MiB an event, before and after it becomes an
  `$exception` (as other intake refuses one event) → 413.
- Envelopes: a header line, then items of a header line and a payload, `length` bytes long or up to the next line.
  Only `event` items are kept; every other type is accepted and dropped, so SDKs don't retry. Answer: `200
  {"id": "<event_id>"}`; 429 with `Retry-After: 10` when Oxtrail is busy.
- An event becomes an `$exception`: `event_id` its uuid (and `$sentry_event_id`), its exceptions reversed to
  outermost first, frames mapped to PostHog's platforms (`javascript` → `web:javascript`, or `node:javascript` for
  Node SDKs, without the module; `python`, `java`, `ruby`, `php`, `dart` as they are; others `custom`), a message
  without exceptions as one `Message` item. `level` → `$exception_level`, `sdk` → `$lib`/`$lib_version`, the user's
  id, email or username → the distinct ID (NUL as U+FFFD, cut to 200 characters, as any distinct ID; else
  `sentry:<event_id>`, without a person), `request.url` →
  `$current_url`/`$host`/`$pathname`, contexts → `$browser`, `$os`, `$device_*`, `$app_*`, `$trace_id`, `$span_id`;
  `release`, `environment`, `tags` → `$sentry_*`. A `fingerprint` other than `{{ default }}` becomes the
  `$exception_fingerprint` (parts joined by U+001F, `{{ default }}` as `type: value`).
- Dropped: transactions, sessions, replays, profiles, logs, metrics, check-ins, feedback, attachments, breadcrumbs,
  frame variables and addresses.

## 4. The API (`/api/projects/:id/error_tracking/…`, also under `/api/environments/`)

| Call | Body | Answer |
|---|---|---|
| `POST query/issues/` | `dateRange` (`-7d`), `status` (`active`, or `all`), `orderBy` (`occurrences`, `users`, `sessions`, `last_seen`, `first_seen`), `orderDirection`, `limit` (10, at most 100), `offset`, `volumeResolution` (0 to 200), `searchQuery` | `{results, hasMore, limit, offset, nextOffset}`; each issue with `last_seen`, `library`, `function` and `source` of its newest event, and `aggregations` `{occurrences, users, sessions, volumeRange?, volume_buckets?}` |
| `POST query/issue/` | `issueId`, `dateRange` | the issue with `impact`, `top_in_app_frame`, `trend` against the period before |
| `POST query/issue_events/` | `issueId`, `dateRange`, `limit` (1, at most 20), `offset`, `orderDirection` | `{results: [{uuid, timestamp, distinct_id, properties}], hasMore}` |
| `GET issues/:id/` | | `{id, name, description, status, severity, first_seen, assignee, cohort, external_issues}` |
| `PATCH issues/:id/` | `status` (`active`, `resolved`, `suppressed`), `severity`, `name`, `description` | the issue |

Only issues with events in the range are listed. `searchQuery` words must all appear in the types, messages,
sources, functions or `email`. Not yet: `ErrorTrackingQuery` on `/query/`, assigning, merging, splitting, releases
and source maps.
