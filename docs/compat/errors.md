# Error tracking

Taken from PostHog's exception processor cymbal (`rust/cymbal`, MIT, "Copyright (c) 2023 PostHog"), its error
tracking API (`products/error_tracking/backend/`), its CLI (`cli/`, posthog-cli 0.20.x) and symbol data format
(`rust/common/symbol_data`), its SDKs' `captureException`, its MCP server's error tracking tools, and Sentry's public
SDK documentation (`getsentry/sentry-docs`) and JavaScript SDK (`@sentry/core` 11.21.0), read on 2026-12-01. Nothing
comes from PostHog's `ee/` or from Sentry's Relay. Oxtrail's code: `src/errors/`. Checked with PostHog's MCP server
in `tests/mcp`, with PostHog's CLI 0.20.0 in `tests/e2e/24-source-maps.spec.ts`, and in `tests/symbols.rs`.

## 1. `$exception` events

PostHog's SDKs send `$exception` events with `$exception_list`: items `{type, value, mechanism, stacktrace: {type:
"raw", frames}}`, outermost first, frames oldest first. At intake (`src/errors/mod.rs`):

- An `$exception` without a non-empty `$exception_list`, or with an item without `type`, is stored as is and
  belongs to no issue. Types are cut to 255 bytes, values to 10,000.
- Every frame counts, as in cymbal, which caps neither frames nor exceptions; the event's 1 MiB limit, checked
  before its frames are read, bounds them, and the written-back lists are deduplicated in one pass.
- Browser frames that carry a `chunk_id` are resolved against the project's uploaded source maps first (§6).
  Other frames are resolved as cymbal does without symbol files or source maps (Oxtrail fetches no scripts):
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
  `$exception_fingerprint_version` (`v2`), `$exception_release` (§5) and, once stored, `$exception_issue_id`. What
  clients send under those names is dropped.
- **Resolution changes fingerprints, as in PostHog.** A resolved frame hashes its original file name and function
  (`App.tsx`, `chargeCard`) where an unresolved one hashed the bundle's name and the minified function. So once a
  build's source maps are uploaded, its errors open new issues, and errors from before stay on the old ones; nothing
  carries them over (PostHog's users merge such issues, which Oxtrail can't do yet). In return the new issues stay
  the same across deploys, where minified names change with every build.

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
- Frames as the platform's PostHog SDK sends them, before the fingerprint:
  - Sentry's Dart SDKs (`sdk.name` `sentry.dart…`) mark an asynchronous gap with a frame that has only `abs_path:
    "<asynchronous suspension>"`; it becomes posthog_flutter's gap frame, `{platform: "dart", abs_path:
    "<asynchronous suspension>", in_app: false, synthetic: true}`.
  - Sentry's JavaScript SDKs (`sentry.javascript.…`) send every frame of a recursion. posthog-js, posthog-node and
    posthog-react-native (`@posthog/core` 1.51.1 and later) fold an exact repeated cycle of up to 10 frames (same
    file, function, module, line and column) into one copy, drop a partial copy next to it, and start a stack that is
    one copy at its smallest rotation; Oxtrail folds Sentry's frames the same way. A stack of more than 1,000
    frames, more than PostHog's parser reads, is left as it is.
- Debug ids: Sentry's browser SDK sends `debug_meta.images` of `{type: "sourcemap", code_file, debug_id}` for the
  scripts that carry one (`globalThis._sentryDebugIds` or the native `_debugIds`, from Sentry's bundler plugins).
  A JavaScript frame whose `abs_path` or `filename` is an image's `code_file` gets its `debug_id` as `chunk_id`.
  PostHog's CLI takes a script's debug id as its chunk id, so such frames resolve against the same upload (§6).
  Scripts without a debug id (PostHog's CLI injects only `_posthogChunkIds`, which Sentry's SDK doesn't read) stay
  unresolved in Sentry's errors.
- Dropped: transactions, sessions, replays, profiles, logs, metrics, check-ins, feedback, attachments, breadcrumbs,
  frame variables and addresses.
- The mobile pairs (`examples/`, each reporting one failure with PostHog's SDK and its platform's Sentry SDK):
  - posthog-android and sentry-android send the same Throwable's frames (class as module, method as function): one
    issue.
  - posthog-react-native and @sentry/react-native parse the same `error.stack` with the same parser; without source
    maps only function names count, and Sentry's frames are folded as posthog-react-native folds its own: one
    issue. A recursion deeper than Sentry's 50 frames still splits, as Sentry sends only its innermost frames.
  - posthog_flutter and sentry_flutter build the same Dart frames from the same chain, and Sentry's gap frames become
    posthog_flutter's: one issue. Under `flutter test` they don't: test_api runs each test in `Chain.capture`,
    whose whole chain posthog_flutter reads, while Sentry reads the trace alone, so the headless runner gives two.
  - sentry-cocoa's `capture(error:)` sends a Swift error with its NSError domain as the type and its stack,
    unsymbolicated, under `threads`. Oxtrail reads only exception stack traces and doesn't symbolicate Apple frames,
    so the report has no frames and lands in a different issue from posthog-ios's.
  - Users: each example gives Sentry PostHog's distinct ID as the user id, once the PostHog client has it and again
    after `identify`, so both reports belong to one person (Sentry's user id is a distinct ID like any other) and
    an issue counts one user. Without that, sentry-android and sentry-cocoa send an installation id and the
    JavaScript and Dart SDKs no user, filed under `sentry:<event_id>`.

## 4. The API (`/api/projects/:id/error_tracking/…`, also under `/api/environments/`)

| Call | Body | Answer |
|---|---|---|
| `POST query/issues/` | `dateRange` (`-7d`), `status` (`active`, or `all`), `orderBy` (`occurrences`, `users`, `sessions`, `last_seen`, `first_seen`), `orderDirection`, `limit` (10, at most 100), `offset`, `volumeResolution` (0 to 200), `searchQuery` | `{results, hasMore, limit, offset, nextOffset}`; each issue with `last_seen`, `library`, `function` and `source` of its newest event (its newest matching event with `searchQuery`), and `aggregations` `{occurrences, users, sessions, volumeRange?, volume_buckets?}` |
| `POST query/issue/` | `issueId`, `dateRange` | the issue with `impact`, `top_in_app_frame`, `trend` against the period before |
| `POST query/issue_events/` | `issueId`, `dateRange`, `limit` (1, at most 20), `offset`, `orderDirection` | `{results: [{uuid, timestamp, distinct_id, properties}], hasMore}` |
| `GET issues/:id/` | | `{id, name, description, status, severity, first_seen, assignee, cohort, external_issues}` |
| `PATCH issues/:id/` | `status` (`active`, `resolved`, `suppressed`), `severity`, `name`, `description` | the issue |
| releases, symbol sets, stack frames | §5, §6 | |

Only issues with events in the range are listed. `searchQuery` words must all appear in the types, messages,
sources, functions or `email`. `query/issue/` gives `latest_release` from the newest event's `$exception_release`
(PostHog keeps it on the issue) and `first_release` as `null`.

## 5. Releases and symbol sets (`/api/projects/:id/error_tracking/…`)

What PostHog's CLI (`posthog-cli sourcemap process|upload`, also run by `@posthog/rollup-plugin`,
`@posthog/webpack-plugin` and `@posthog/nextjs-config`) and its API call, signed by a personal API key (`phx_`, as
`Authorization: Bearer`) or a dashboard session, under the project's number (the CLI takes only digits), with or
without the trailing slash. Errors are PostHog's `400 {type: "validation_error", code, detail, attr}`, which the CLI
prints.

The CLI is told where to send by `POSTHOG_CLI_HOST` (Oxtrail's address), `POSTHOG_CLI_API_KEY` (a `phx_` key) and
`POSTHOG_CLI_PROJECT_ID` (the project's number, in its Settings), or `--host`; it sends usage telemetry to PostHog
Cloud on its own, which Oxtrail can't turn off.

| Call | Body / query | Answer |
|---|---|---|
| `GET releases/` | `project`, `version` (exact), `limit` (100, at most 1,000), `offset` | `{count, next, previous, results}`, newest first |
| `POST releases/` | `{version, project, hash_id?, metadata?}` | 201 release; 400 `Version is required`, `Project is required`, `hash_id` over 128 characters, `release_hash_in_use` |
| `GET releases/:id/`, `GET releases/hash/:hash_id/` | | release `{id, hash_id, team_id, created_at, metadata, version, project}`; 404 |
| `PUT`/`PATCH releases/:id/` | any of `version`, `project`, `hash_id`, `metadata` | 204 |
| `DELETE releases/:id/` | | 204; its symbol sets go too, as PostHog's foreign key cascades |
| `POST symbol_sets/bulk_check_upload/` | `{symbol_sets: [{chunk_id, release_id?, content_hash?, content_length?}], force?, skip_on_conflict?}` (at most 1,000) | `{chunk_ids_to_upload}` |
| `POST symbol_sets/bulk_start_upload/` | the same, or the older `{chunk_ids, release_id}` | 201 `{id_map: {chunk_id: {symbol_set_id, presigned_url: {url, fields: {}}, presigned_put_url}}}` for the sets that need an upload |
| `PUT`, `POST …/symbol_sets/:id/file/?token=` | the bytes, or a multipart form with a `file` part | 204; 403 for a wrong or expired token; 413 past 100 MiB; 400 for another length than declared |
| `POST symbol_sets/bulk_finish_upload/` | `{content_hashes: {symbol_set_id: hash}}` | 201 `{success: true}`; 400 `symbol_set_not_found`, `file_not_found`, `file_too_large` (empty or over 100 MiB: the set is deleted), `invalid_file` (not PostHog's symbol data) |
| `GET symbol_sets/` | `ref` (exact), `search` (in the ref, the release's version or name, or its git commit), `status` (`valid`: has a file, `invalid`: hasn't), `order_by` (`created_at`, `ref`, `last_used`, each with `-`; `-created_at`), `limit` (100, at most 100), `offset` | `{count, next, previous, results}` of `{id, ref, team_id, created_at, last_used, failure_reason, has_uploaded_file, release, size}` |
| `GET symbol_sets/:id/` | | the set; `PUT`/`PATCH` answer it unchanged |
| `DELETE symbol_sets/:id/`, `POST symbol_sets/bulk_delete/ {ids}` | | 204; `{deleted}`; 400 `ids is required`, `ids must be a list`, `ids must be valid UUIDs` |
| `GET symbol_sets/:id/download/` | | `{url}`, good for an hour, which `GET` answers with the stored bytes (`posthog-cli symbol-sets download`, the MCP download tool); 404 without a file |

- **Upload rules, as PostHog's.** A chunk id twice in a request: `invalid_chunk_ids`. A `release_id` that isn't one
  of the project's: `invalid_release_id`. `content_length` over 100 MiB: `file_too_large`. `force` with
  `skip_on_conflict`: `invalid_conflict_handling`. A set without a release takes the upload's; one bound to another:
  `release_id_mismatch` (the CLI then retries without release ids). A set needs an upload when it is new, has no
  hash yet, or its hash differs and `force` is set; equal hashes skip it, `skip_on_conflict` skips a different one,
  and otherwise the answer is `content_hash_mismatch` (`content_hash_required` when none is sent for a set that has
  one). Starting an upload clears the set's hash until the upload is finished. `last_used` is written on every check,
  start and resolution that uses a set, at most every 12 hours.
- **Where the bytes go.** PostHog hands its CLI an S3 URL; Oxtrail hands it its own:
  `<scheme>://<host>/api/projects/<number>/error_tracking/symbol_sets/<id>/file/?token=<token>`, as both
  `presigned_put_url` (what the CLI uses from 0.18.9 on) and `presigned_url` (the multipart form of older CLIs, and a
  field every CLI requires). The CLI sends no sign-in there, so the token stands for it: 43 random characters, of
  which only the SHA-256 is stored, good for 300 seconds, as PostHog's URLs are, and until the upload is finished.
  The scheme follows `OXTRAIL_HTTPS` as the session cookie does and the host is the request's `Host`, so the CLI must
  reach Oxtrail by the name it should upload to.
- **What is checked.** The upload's length against the `content_length` declared at start; at finish, that a file
  arrived, is 1 byte to 100 MiB, and starts as PostHog's symbol data does (its magic, version 1 or 2, a known type and
  compression). The `content_hash` is the CLI's and is kept as sent: in its default `event` mode it hashes the
  script and map without the injected code, not the bytes.
- **Storage.** Rows in the database; each set's bytes, exactly as uploaded (zstd inside), in
  `OXTRAIL_DATA_DIR/symbol_sets/<project uuid>/<set id>`. An upload streams to a `.part` file, becomes `.pending`
  when it ends and replaces the stored file at finish; `.part` files a stopped Oxtrail left are removed when it
  starts. Deleting a set keeps its frames' records without it, then deletes the row, then the file.
- **Limits.** 100 MiB a set (PostHog's `MAX_FILE_SIZE`, which its CLI also skips above); 1,000 sets a check or start
  (the CLI's batch); and 10 GiB for all sets of all projects unless `OXTRAIL_SYMBOL_SETS_MAX_GB` says otherwise
  (Oxtrail's, since a disk isn't S3): a start that would pass it, counting the stored files and the declared
  lengths of pending uploads, answers 400 `storage_full`, and the CLI stops. Old sets stay until deleted in the
  project's Settings or through the API; PostHog's cleanup by `last_used` isn't there yet.
- Each project's Settings show its project ID for the CLI, its symbol sets (with their state, size, release and last
  use) and its releases, each with Delete.

## 6. Resolving JavaScript frames

posthog-js reads the chunk ids PostHog's CLI injected (`globalThis._posthogChunkIds`, or the ECMA-426 `_debugIds`) and
sends each frame of a script that has one with `chunk_id`; the CLI also injects the release, which posthog-js sends
as `$release_id`. Oxtrail resolves those frames at intake, before the fingerprint, as cymbal does:

- **Which frames.** `web:javascript` (and the old `javascript`) frames with a `chunk_id` (or `chunkId`) and a line
  and column; an exception with at least one of them gets cymbal's resolved stack trace, `{type: "resolved",
  frames}`, every frame in cymbal's shape (`raw_id`, `mangled_name`, `resolved_name`, `source`, `line`, `column`,
  `in_app`, `lang`, `resolved`, `resolve_failure`, `synthetic`, `suspicious`, `junk_drawer.raw_frame`). Other
  exceptions keep the raw frames the SDK sent.
- **The set.** The project's set whose `ref` is the chunk id. The position, 1-based on the wire, is looked up 0-based
  in the map, on that same line only (as symbolic's map cache matches), at a token with a source.
- **A resolved frame** takes the token's source as written in the map's `sources` (`../../src/App.tsx`), its line
  and column (1-based), the original name of the function it is in (below), and the SDK's `in_app`, false when the
  source is under `node_modules` or Kotlin Compose or in the map's `ignoreList`/`x_google_ignoreList`. Its source
  context, up to 16 lines before, the line and 15 after, each cut at 300 characters, from the map's `sourcesContent`,
  goes to a stack frame record, never onto the event, as cymbal does.
- **The function's name.** cymbal asks symbolic's scope index, built by parsing the minified script with swc.
  swc's parser depends on `smartstring`, which is MPL-2.0, outside the licenses Oxtrail takes; so Oxtrail finds the
  nearest declaration of the frame's minified function name before the frame (`function vT`, else `vT = function`,
  `vT = (…) =>`, `vT = async …`) within 4,096 tokens, and takes the original name the map gives that token: `chargeCard`.
  A method or an anonymous function has no such declaration; its frame then has no `resolved_name`, and the
  fingerprint takes its minified name, as cymbal's does for an unknown scope.
- **When it can't.** No set for the chunk id: `resolve_failure: "No sourcemap uploaded for chunk id: <id>"`, and the
  frame reads as minified past column 300, as without maps. A set whose file can't be read: `"Invalid source map:
  <why>"`, minified; the reason is stored as the set's `failure_reason` and the file isn't read again until it is
  replaced. No token at the position: `"Token not found for frame: <function>:<line>:<column>"`, minified. In every
  case the event is stored. Resolved frames take about three times the bytes of raw ones; an event they would take
  past 7/8 of intake's 1 MiB keeps its raw frames, so resolution never makes intake refuse it.
- **The release.** `$release_id` names a release of the project; else `$app_namespace` + `$app_version` (+
  `$app_build`) its `hash_id` by the CLI's formula; else the newest release of a set the frames resolved against.
  The event gets cymbal's `$exception_release: {id, version, project, timestamp, metadata}` (metadata over 8 KiB
  dropped, credentials taken out of `metadata.git.remote_url`, version and name cut at 255 characters) and the
  `$app_*` it lacks. The issue page shows it.
- **Stack frame records** (`POST stack_frames/batch_get/ {raw_ids}` (at most 1,000) or `{symbol_set: <id or ref>}`
  → `{results: [{id, raw_id, created_at, contents, resolved, context, symbol_set_ref, release}]}`): one per resolved
  frame, written by the writer with its event, replaced when the frame resolves differently. The issue page fetches
  the context of the frames it shows through it. Oxtrail keeps records only of frames a set resolved.
- **Off the request threads, in bounds.** The token and project are checked before any frame is looked at.
  Resolution runs with the rest of the event's preparation, on the blocking threads that decode intake (intake.md
  §8). One thread parses maps, one at a time, from the stored file: at most 64 MiB decompressed (cymbal allows
  512 MiB; a larger one fails as above), and 64 waiting (more wait for a later event). Parsed maps stay in memory
  up to 128 MiB, least recently used first out. An event waits for its sets' rows and parses 2 seconds at most; its
  frames then stay unresolved, and later events of a parse already waited out don't wait. A chunk id without a set is
  looked up again after a minute; uploading it ends that at once. Stored events are never resolved again.
- **Not fetched.** cymbal also fetches a script and its map from the frame's URL when no set was uploaded, behind
  guards against private addresses. Oxtrail doesn't: it would make the server fetch addresses that anyone who can
  send an event chooses.

Not yet: Node (`node:javascript` frames with a `chunk_id`, the same resolution), Hermes (`hermes upload`; frames
resolve by `chunk_id` at line 1, the column the bytecode offset, through the map's `x_hermes_function_offsets`),
ProGuard and R8 (`proguard upload --map-id`; `java` frames with `map_id`, where one frame can become several
inlined ones), Apple dSYM and ELF (`dsym upload`, `symbol-sets upload`; frames find their image in
`$debug_images` by address, then the set by its `debug_id`), obfuscated Flutter (`native` frames with
`$debug_images`), Flutter web (dart2js names); those sets are stored and listed already, but not used. Also not yet:
assigning, merging and splitting issues (`issues/:id/assign/`, `merge/`, `split/`, `issues/bulk/`,
`fingerprints/`, the `?fingerprint=` redirect), release-aware resolving (`resolved_until: new_release`,
`latest_release` kept on the issue), `ErrorTrackingQuery` and `ErrorTrackingReleasesQuery` on `/query/`, the
deprecated single-chunk upload endpoints, `GET stack_frames/` and `stack_frames/:id/`, and cleaning up sets by
`last_used`.
