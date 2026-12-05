# Intake compatibility: what PostHog's SDKs send and expect

Oxtrail answers the HTTP calls below the way PostHog does, so the SDKs work unchanged. Read on 2026-12-01 from
`PostHog/posthog` `master` (MIT parts only, nothing under `ee/`), `PostHog/posthog-js` `main` (browser 1.456.2,
node 6.2.1), `PostHog/posthog-android` `main` (4.2.2) and tag `core-v6.50.0`, `PostHog/posthog-ios` `main` (4.2.1)
and tag `3.98.2`, `PostHog/posthog-flutter` `main` (6.1.1). "Unconfirmed" marks what the code did not settle.

## 0. Which SDK calls what

| SDK (version) | Events | Flags | Remote config | Replay |
| --- | --- | --- | --- | --- |
| posthog-js browser 1.456 | `POST /e/` (or config `analytics.endpoint`) | `POST /flags/?v=4` | `GET /array/<token>/config` | `POST /s/` |
| posthog-node ≥ 6.0 | `POST /i/v1/analytics/events` (Capture V1) | `POST /flags/?v=4` | none | none |
| posthog-node < 6.0, other posthog-core SDKs | `POST /batch/` | `POST /flags/?v=2` | unconfirmed | n/a |
| posthog-android ≥ 4.0 | `POST /i/v1/analytics/events` | `POST /flags/?v=2` | `GET /array/<token>/config` | `POST /s/` |
| posthog-android 3.x | `POST /batch` | `POST /flags/?v=2` | `GET /array/<token>/config` | `POST /s/` |
| posthog-ios ≥ 4.0 | `POST /i/v1/analytics/events` | `POST /flags?v=2` | `GET /array/<token>/config` | `POST /s/` |
| posthog-ios 3.x | `POST /batch` | unconfirmed | unconfirmed | `POST /s/` |
| posthog-flutter 6.x | Android/iOS: native SDK ≥ 4.1 (V1); web: the page's posthog-js; Windows/Linux: Dart, V1 | desktop: `POST /flags/?v=2&config=true` | desktop: none | desktop: none |

Oxtrail needs both legacy capture (§1) and Capture V1 (§2). No current SDK calls `/decide/`. All SDKs use the
configured host; only on PostHog cloud do they move `/array/...` to an `-assets` host.

## 1. Legacy capture (v0): `/e/`, `/batch/` and friends

**Routes.** One handler, with and without trailing slash: `/e`, `/i/v0/e`, `/batch`, `/capture`, `/track`,
`/engage`. Methods `GET` (body or `?data=`), `POST`, `OPTIONS` (non-preflight answers `200 {"status":"Ok"}`).
Every body shape is accepted on every path.

**Body shapes** (JSON after decoding), tried in this order:
1. Array of events `[{...}, ...]`.
2. Batch `{"api_key"|"token": "...", "batch": [...], "sent_at": "<ISO 8601>", "historical_migration": bool?}`.
   posthog-js always sends this wrapper, even for one event. A `batch` without `api_key`/`token` ends as a 400.
3. One event `{...}`.
4. On `/engage*` only, an object without `event` becomes `$identify` with its `$set`/`$set_once`; elsewhere 400.

Event fields read: `event` (required string), `token`|`$token`|`api_key`, `distinct_id`|`$distinct_id`, `uuid`,
`properties` (default `{}`), `timestamp`, `offset` (ms), `$set`, `$set_once`; other top-level keys are not kept.
One unparseable event fails the whole request (400). `$performance_event` is removed; if nothing remains, still 200.

**Decoding, in order:**
1. Payload = query `data` if non-empty, else body; both empty → 400 `request missing data payload`.
2. Not form-like (`data=`, `_=`, `ip=`, `compression=` at the start or after `&`) but base64-like (first 128 bytes
   in the standard alphabet, length % 4 == 0) → base64-decode, keeping the original if that fails.
3. `Content-Type` exactly `application/x-www-form-urlencoded` → parse the form (`data`, `compression`); a non-form
   body there is a 400. Spaces in a base64-looking `data` become `+`.
4. Compression hint: query `compression`, else form `compression`, else `Content-Encoding`. Case-insensitive:
   `gzip`/`gzip-js` → gzip, `lz64`/`lz-string` → lz-string, `base64`/`b64` → base64, other → none.
5. Hint `base64` and base64-like `data` → decode.
6. Gzip when hinted **or the bytes start with `1f 8b`**; lz-string when hinted (`compressToBase64` format),
   decoded as PostHog's `decompress_lz64_capped` (`rust/common/compression/src/lz64.rs`) decodes it: the output
   is counted in UTF-8 bytes as it grows and refused (413) once past the decoded limit; else UTF-8.
7. Only on `/e`, `/capture`, `/engage`, `/track` (not `/i/v0/e`, not `/batch`): text still base64-like → decode again.

posthog-js today sends gzip as raw bytes, `Content-Type: text/plain`, **with no hint at all** (magic-byte sniffing is
mandatory); base64 as a `data=<urlencoded base64>` form plus `?compression=base64` (beacon: bare base64 as
`text/plain`); uncompressed as `application/json`. Older versions also send lz64, `ver`, `_`, `beacon=1`, `ip`.
`/batch` senders (core, mobile 3.x) gzip with `Content-Encoding: gzip`.

**Token.** Batch-level `api_key`/`token` > the event's top-level `token`/`$token`/`api_key` > `properties.token`.
In an unwrapped array, all events carrying a token must agree (else 401). No query or header token on these
routes. Valid: non-empty, ≤ 64 bytes, ASCII, no NUL, not `phx_` (personal key), `phs_`, `pha_`, `phr_`, `phh_`,
`phe_`. The token is not checked against known projects: an unknown token still gets 200.

**distinct_id, event, uuid.**
- `distinct_id`: top-level (`distinct_id`/`$distinct_id`) wins over `properties.distinct_id`. Missing, `null`, empty
  or whitespace → 400 (whole request). Numbers, arrays, objects are stored as their JSON text (`23` → `"23"`).
  NUL → U+FFFD. Over 200 chars → first 200.
- `event` empty → 400. `uuid`: `""` counts as missing; a non-UUID → 400; missing → server UUIDv7 whose time is
  the computed event timestamp.
- Deviation: a uuid names one event in all of Oxtrail. An event whose uuid is already stored, in any project, is
  answered as stored and not stored again (on every route; its person and group changes still apply). PostHog keeps
  events in a `ReplacingMergeTree` sorted by `(team_id, toDate(timestamp), event, cityHash64(distinct_id),
  cityHash64(uuid))` (`posthog/models/event/sql.py`): copies alike in all five become one when ClickHouse merges them
  (queries count both until then), and the same uuid in two projects is two events.

**Timestamps.** `now` = receive time. `sent_at` = body `sent_at` (batch wrapper, ISO 8601), else query `_` or
`sent_at` in integer ms (ignored unless after year 2020). `timestamp` parses leniently (RFC 3339, common formats,
naive as UTC, `+HH` → `+HH:00`). Computed timestamp:
1. `timestamp` and `sent_at` known: `timestamp - (sent_at - now)`; without `sent_at`: `timestamp`.
2. `timestamp` absent or unparseable: `now` (not an error).
3. `offset` present: `now - offset` ms, overriding the above; ignored, as PostHog ignores it, when that falls
   outside the years chrono can hold (±262,000).
4. `properties.$ignore_sent_at: true` skips the `sent_at` correction.
5. More than 23 h ahead of `now` → `now`; year outside 0–9999 → Unix epoch.

Keep raw `timestamp`, `sent_at` and `now` too.

**Responses.** Limits are PostHog defaults; Oxtrail may choose its own.

| Case | Status | Body |
| --- | --- | --- |
| Accepted | 200 | `{"status":"Ok"}` (`application/json`) |
| Accepted with query `beacon=1` | 204 | empty |
| Bad encoding/JSON, missing event, distinct_id; bad uuid | 400 | plain text, e.g. `failed to parse request: ...` |
| Token missing / mixed / invalid | 401 | `event submitted without an api_key` / `batch submitted with inconsistent api_key values` / `API key is not valid: <reason>` |
| Wire body > 20 MiB, decoded > 100 MiB, one event > ~1 MB (Kafka message limit) | 413 | `maximum event size exceeded: ...` |
| Body stalls mid-read | 408 | text |
| Storage unavailable | 503 | `transient error, please retry` |

posthog-js counts only **exactly 200** as success: other 2xx, 3xx and 5xx are retried (≤ 10 times, 3 s × 2ⁿ,
honours `Retry-After`), every 4xx is dropped. It reads a 200 body only for `quota_limited: [...]`. `/batch` senders:
2xx success, 408/429/5xx retried, 413 halves the batch, other 4xx drop it.
CORS: methods `GET, POST, OPTIONS`; echo `Origin` and the requested headers; `Access-Control-Allow-Credentials: true`.
Uncompressed browser events are `application/json` and need the preflight.

Sources: `rust/capture/src/{router,v0_endpoint,v0_request,api,token,utils,setup,extractors,config}.rs`, `rust/capture/src/payload/{analytics,common,decompression,types}.rs`, `rust/capture/src/events/analytics.rs`, `rust/common/types/src/{event,timestamp}.rs`, `rust/capture/tests/integration_new_endpoints.rs`;
posthog-js `packages/browser/src/{request,posthog-core,retry-queue,request-queue}.ts`, `packages/core/src/posthog-core-stateless.ts`; posthog-android `core-v6.50.0` `internal/{PostHogApi,PostHogQueue}.kt`; posthog-ios `3.98.2` `PostHog/PostHogApi.swift`.

## 2. Capture V1: `/i/v1/analytics/events`

`POST /i/v1/analytics/events` (and with `/`). Preflight `OPTIONS` allowed (`POST, OPTIONS`, origin echoed,
credentials true); `GET` → 405. `/i/v1/ai/events` has the same contract for `$ai_*` events (out of scope).

| Header | Rule | If wrong |
| --- | --- | --- |
| `Authorization: Bearer <project token>` | checked first; scheme case-insensitive; token rules as §1 | missing → 401 `missing_authorization`; other scheme → 400 `invalid_header_value`; bad token → 401 `invalid_api_token` |
| `PostHog-Sdk-Info` | `<lib>/<version>`, e.g. `posthog-node/6.2.1` | missing → 400 |
| `PostHog-Attempt` | integer ≥ 1 | 400 |
| `PostHog-Request-Id` | UUID, reused by SDKs across retries | 400 |
| `PostHog-Request-Timestamp` | RFC 3339, new per attempt | 400 |
| `Content-Type` | `application/json`, parameters allowed | missing → 400; other → 415 |
| `User-Agent` | any | missing → 400 |
| `Content-Encoding` | optional `gzip`, `deflate`, `br`, `zstd` | other → 415 |

All missing required headers are listed in one 400 (`missing_required_headers`). A well-formed but unknown token
gets a normal 200 with `ok` results, and nothing is stored.

**Body.**
```json
{"created_at": "2026-12-01T10:00:00.000Z", "historical_migration": false, "capture_internal": false,
 "batch": [{"event": "signed_up", "uuid": "019ad...", "distinct_id": "user-1",
            "timestamp": "2026-12-01T09:59:58.120Z", "session_id": "019ad...", "window_id": "019ad...",
            "options": {"process_person_profile": true}, "properties": {"plan": "pro", "$set": {"email": "..."}}}]}
```
- Required: `created_at` (RFC 3339), non-empty `batch`, and per event the strings `event`, `uuid`, `distinct_id`,
  `timestamp`; a missing key or wrong type → 400 naming the field. `distinct_id` and `uuid` are trimmed.
- `options`: `process_person_profile`, `cookieless_mode`, `disable_skew_correction` (lenient booleans: `"false"`,
  `0`, `"off"` are false), `product_tour_id` (string). SDKs move the `$process_person_profile`,
  `$cookieless_mode`, `$ignore_sent_at`, `$product_tour_id` properties into `options`, and `$session_id`/`$window_id`
  to `session_id`/`window_id`; store them (PostHog's ingestion writes them back onto those `$` properties).
- `$set`/`$set_once` arrive inside `properties`. `historical_migration`/`capture_internal` are lenient booleans;
  `capture_internal: true` records IP `127.0.0.1`.

**Whole-request errors** use `{"error":"<tag>","error_description":"...","error_uri":"https://posthog.com/docs/api"}`:
400 for invalid JSON, empty batch, bad `created_at`, or any event `uuid` empty or not a UUID; 413
`payload_too_large` (defaults 10 MiB compressed, 50 MiB decompressed); 408 body stall; 402 quota; 5xx. 408 and 5xx
add `Retry-After: 1`. PostHog never answers 429 here.

**Per-event results** (the rest of the batch is stored): `drop` with `details` `dropped_performance_event`,
`missing_event_name`, `event_name_too_long` (> 200 bytes), `missing_distinct_id`, `distinct_id_too_large`
(> 200 bytes), `invalid_event_timestamp` (strict RFC 3339), `malformed_event_properties` (not an object),
`invalid_options`. A placeholder `distinct_id` (case-insensitive `0`, `null`, `undefined`, `none`, `nan`, `true`,
`false`, `anonymous`, `anonymous-user`, `guest`, `user`, `id`, `email`, `system`, `backend`, `distinct_id`,
`distinctid`, `not_authenticated`, `[object object]`, nil UUID) is stored with person processing off:
`{"result":"ok","details":"person_processing_disabled"}`. A repeated uuid keeps only the first copy, whose entry
gets `"duplicates_dropped": n`.

**Timestamp:** `timestamp - (PostHog-Request-Timestamp - receive time)` unless `options.disable_skew_correction`;
then more than 23 h ahead → receive time. `created_at` plays no part in skew.

**Success:** `200`, `Content-Type: application/json`, `PostHog-Request-Id` echoed, one entry per uuid:
```json
{"results": {"019ad...": {"result": "ok"}, "019ae...": {"result": "drop", "details": "missing_event_name"}}}
```
`result`: `ok`; `warning` (stored, person processing turned off; do not resend); `drop` (not stored; do not resend);
`retry` (not stored; resend same uuid). Any `retry` adds `Retry-After: 1`.

**SDK behaviour.**
- node, Android, iOS need a 2xx JSON object with an object `results`; otherwise node fails the batch ("Capture V1
  returned an unparseable 200 response body") and Android/iOS drop it. A bare `{"status":"Ok"}` loses data.
  `{"results":{}}` is accepted (a missing uuid counts as delivered), but Oxtrail should list every uuid.
- `retry` entries are resent with the same `PostHog-Request-Id` and a higher `PostHog-Attempt`.
- Retried statuses: 404, 408, 429, 500, 502, 503, 504 (jittered backoff, `Retry-After` as minimum, capped at
  30 s); 307/308 followed to the same origin. 413: Android/iOS halve the batch, node treats it as final. Any other
  status drops the batch. Batches: node 100 events / 5 MiB, Android and iOS 50 events / 5 MiB.

Sources: `rust/capture/src/v1/{README.md,router.rs,constants.rs,context.rs,error.rs,middleware.rs}`, `rust/capture/src/v1/analytics/{router,constants,types,response,process,lenient}.rs`, `rust/capture/src/{router,config}.rs`;
posthog-js `packages/node/src/capture-v1/{sender,serialize,transform}.ts`, `packages/core/src/event-options.ts`; posthog-android `internal/{PostHogApi,EndpointSpec,PostHogQueue}.kt`; posthog-ios `PostHog/{PostHogApi,PostHogQueue}.swift`.

## 3. Flags: `/flags/` and `/decide/`

**Routes.** `/flags`, `/flags/`, `/decide`, `/decide/`. `POST` evaluates; `GET` returns a minimal response without
evaluating; `HEAD` → 200 empty; `OPTIONS` → 204 `Allow: GET, POST, OPTIONS, HEAD`; others → 405. CORS as §1 plus
`HEAD`, exposing `X-PostHog-Rate-Limit-Warning`.

**Query.** `v` (alias `version`), `config` (bool), `compression` (`gzip`/`gzip-js`, `base64`; any other value → 400
for JSON bodies), `ver` (ignored), `_`/`sent_at` (ms), `only_evaluate_survey_feature_flags`, `detailed_analysis`,
`only_use_override_person_properties`. Neither `v` nor `config` means `v=2&config=true`.

| Request | Response shape |
| --- | --- |
| `/flags`, `v` ≥ 2 (incl. `v=4`) | v2 (`flags` map). PostHog sends a v4 record on `v=4` only with `FLAGS_V4_RESPONSE_ENABLED`, default off |
| `/flags`, `v` absent (with `config` given), `1` or unparseable | legacy (`featureFlags`, `featureFlagPayloads`) |
| `/decide`, `v` absent or 1 / `v=2` / `v=3` / `v` ≥ 4 | `featureFlags` array of enabled keys / map of enabled flags only / legacy / v2 |

`/decide` always includes config. PostHog's ingress rewrites `/decide` to `/flags` with `X-Original-Endpoint: decide`;
Oxtrail should apply the `/decide` row on that path directly.

**Request body.** `application/json` or `text/plain`: gzip via `?compression=gzip`, `Content-Encoding: gzip` or the
`1f 8b` bytes; if JSON parsing fails, base64 is tried. `application/x-www-form-urlencoded`: `data=<base64>`
(padding optional, spaces removed). Other types → 400. Limits: body 2 MiB, gunzipped 4 MiB (413). Fields: `token`
(aliases `api_key`, `$token`; no query or header token), `distinct_id` (`$distinct_id`; string or number, cut to
200 chars), `groups` (`$groups`), `person_properties` (`$properties`), `group_properties` (`$group_properties`),
`$anon_distinct_id`, `$device_id`, `disable_flags`, `geoip_disable`, `flag_keys_to_evaluate` (`flag_keys`),
`timezone`, `evaluation_contexts` (`evaluation_environments`), `evaluation_runtime`, `sent_at`. Parsed as JSON5;
NaN/Infinity → null.

**Minimal response** (no flags), `POST /flags/?v=2` or `?v=4`:
```json
{"errorsWhileComputingFlags": false, "flags": {}, "requestId": "0f1e...", "evaluatedAt": 1764583200000}
```
- `v=1`: `{"errorsWhileComputingFlags":false,"featureFlags":{},"featureFlagPayloads":{},"requestId":"...","evaluatedAt":...}`.
- `config=true` (Flutter desktop, `/decide`, parameterless): merge §4's config object at the top level, minus
  `siteAppsJS` and `token`. PostHog's fallback without a config: `{"hasFeatureFlags": <bool>, "supportedCompression":
  ["gzip","gzip-js"], "sessionRecording": false, "surveys": false, "heatmaps": false, "capturePerformance": false,
  "autocaptureExceptions": false, "isAuthenticated": false, "toolbarParams": {}, "config": {"enable_collect_everything": true}}`.
- `GET`: the v2 shape plus `supportedCompression`, `config`, `toolbarParams`, `isAuthenticated`, `sessionRecording: false`.
- `disable_flags: true`: empty `flags`, and `distinct_id` is not required.
- A v2 entry (Oxtrail's answers with flags: [flags.md](flags.md) §2):
  `"k": {"key":"k","enabled":true,"variant":null,"reason":{"code":"condition_match",
  "condition_index":0,"description":"..."},"metadata":{"id":1,"version":1,"description":null,"payload":null,
  "has_experiment":false}}`; `failed: true` only on failure; `quotaLimited`/`minimalFlagCalledEvents` only when set.
  The legacy value is the variant string, else `enabled`.

**Errors.** No token → 401 `{"type":"authentication_error","code":"not_authenticated","detail":"No API token provided.
...","attr":null}`; unknown token → 401, same with `"code":"authentication_failed"`; missing `distinct_id` → 400 text
`The distinct_id field is missing from the request. ...`; bad body or content type → 400 text `Failed to decode
request: ...`; too large on the wire → 413, decoded → 400. Oxtrail also answers 400 for a known-absent list of the
wrong shape or over its bound ([flags.md](flags.md) §9), and 504 when the body, its parsed values or the answer don't
fit intake's memory budget (§8) or no evaluation turn comes ([flags.md](flags.md) §2): the SDKs retry 502 and 504
for flags, not 503.

**What the SDKs read.**
- All read `flags`, else `featureFlags`/`featureFlagPayloads`; `errorsWhileComputingFlags` (true: merge into the
  cache instead of replacing it); `quotaLimited` (contains `"feature_flags"`: keep cache or return nothing);
  optional `requestId`, `evaluatedAt`, `minimalFlagCalledEvents` (the first two are echoed on `$feature_flag_called`).
- Browser, Android, iOS ignore config fields in `/flags` and take them from §4. Flutter desktop asks for
  `config=true`; which fields it reads is unconfirmed.
- iOS fails the load unless `flags` is an object, or both `featureFlags` and `featureFlagPayloads` are. node treats
  non-2xx, bad JSON or a non-object `flags` as an error. Browser: neither `flags` nor `featureFlags` → load error.
  Android seems to need `metadata` on each flag and `payload` as a JSON-encoded string (from its Gson models; unconfirmed).
- All four retry once on 502/504 or a timeout; on other failures they keep cached flags.

Sources: `rust/feature-flags/src/{router,config}.rs`, `rust/feature-flags/src/api/{endpoint,types,errors,body_read_metrics}.rs`, `rust/feature-flags/src/handler/{mod,authentication,decoding,flags,config_response_builder}.rs`, `rust/feature-flags/src/flags/flag_request.rs`;
posthog-js `packages/browser-common/src/feature-flags.ts`, `packages/node/src/client.ts`, `packages/core/src/featureFlagUtils.ts`; posthog-android `internal/{PostHogFlagsResponse,PostHogRemoteConfig}.kt`; posthog-ios `PostHog/{PostHogRemoteConfig,PostHogApi}.swift`.

## 4. Remote config: `/array/<token>/config` and `/config.js`

- `GET /array/<token>/config` → 200 JSON with `Cache-Control: public, max-age=300` and `Vary: Origin, Referer`.
- `GET /array/<token>/config.js` → 200 `application/javascript`, same cache headers, body
  `(function() {\n  window._POSTHOG_REMOTE_CONFIG = window._POSTHOG_REMOTE_CONFIG || {};\n  window._POSTHOG_REMOTE_CONFIG['<token>'] = {\n    config: <config JSON>,\n    siteApps: [<site app JS objects>]\n  }\n})();`.
  posthog-js loads it only with `opt_in_site_apps`.
- Any other `/array/<token>/*` → 404. `HEAD` → 200 headers only; `OPTIONS` → 204 `Allow: GET, OPTIONS, HEAD`.
- Path token: empty → 401; over 200 chars or not `[A-Za-z0-9_-]` → 400; unknown project → 404, empty body.
- PostHog strips `siteAppsJS`, `token`, `survey_config` and `sessionRecording.domains` (setting `sessionRecording`
  to `false` when `Origin`/`Referer` is not in that list) before sending.

**Minimal valid body** (no flags, no surveys, recording off; Oxtrail sets `surveys` to the running surveys once the
project opts in, [surveys.md](surveys.md) §2.3):
```json
{"supportedCompression": ["gzip", "gzip-js"], "hasFeatureFlags": false,
 "analytics": {"endpoint": "/i/v0/e/"}, "elementsChainAsString": true,
 "autocapture_opt_out": false, "autocaptureExceptions": false, "captureDeadClicks": false,
 "capturePerformance": false, "heatmaps": false, "sessionRecording": false, "surveys": false,
 "productTours": false, "conversations": false, "logs": {"captureConsoleLogs": false},
 "errorTracking": {"autocaptureExceptions": false, "suppressionRules": []},
 "push": {"appIds": []}, "defaultIdentifiedOnly": true, "siteApps": []}
```
Oxtrail sets `hasFeatureFlags: true` while the project has an active flag ([flags.md](flags.md) §2).

**`capturePerformance`** is PostHog's `{"network_timing", "web_vitals", "web_vitals_allowed_metrics"}` when either
setting is on, else `false`. Oxtrail sends `{"network_timing": false, "web_vitals": true,
"web_vitals_allowed_metrics": <the project's list, or null for all four>}` when the project's
`autocapture_web_vitals_opt_in` is on, else `false`. PostHog's `capture_performance_opt_in` defaults to on, which
asks posthog-js for network timings in recordings; Oxtrail's player shows no network requests yet, so it never asks.
posthog-js then loads the web vitals script from `/static/<version>/web-vitals-with-attribution.js` (§6), or uses the
copy a page bundles with `import "posthog-js/dist/web-vitals-with-attribution"`.

**What each SDK does with it.**
- Browser: `supportedCompression` picks gzip, else base64, else none; a missing field or failed request leaves events
  uncompressed `application/json` (CORS preflight). `analytics.endpoint` replaces `/e/` for later captures (the first
  `$pageview` still goes to `/e/`); absent keeps `/e/`. Calls `/flags` unless `hasFeatureFlags === false`, even after
  a failed config. Replay starts only if `sessionRecording` is an object. Also reads `capturePerformance`,
  `autocapture_opt_out`, `elementsChainAsString` (true: no `$elements` array), `autocaptureExceptions`,
  `errorTracking.suppressionRules`, `heatmaps`, `captureDeadClicks`, `surveys`, `productTours`, `conversations`,
  `logs.captureConsoleLogs`, `siteApps`. Not read: `defaultIdentifiedOnly` (posthog-js ≤ 1.207.1 needs it),
  `isAuthenticated`, `toolbarParams`.
- Android: **`hasFeatureFlags` missing or `false` → never calls `/flags` and clears its flags.** A failed or 404 config
  → no `/flags` until `identify`, `group` or `reloadFeatureFlags`. Also reads `sessionRecording` (false or object),
  `surveys`, `errorTracking.autocaptureExceptions`, `capturePerformance.network_timing`, `push.appIds`, `quotaLimited`.
- iOS: only an explicit `hasFeatureFlags: false` skips `/flags`. A failed config skips `/flags` as on Android.
  Reads the same fields as Android and caches the config on disk.

Sources: `rust/hypercache-server/src/{router,token,sanitize}.rs`, `rust/hypercache-server/src/api/remote_config.rs`, `posthog/models/remote_config.py` (`build_config`), `posthog/settings/ingestion.py`, `products/error_tracking/backend/remote_config.py`, `products/messaging/backend/remote_config.py`, `rust/feature-flags/src/api/types.rs` (`ConfigResponse::fallback`);
posthog-js `packages/browser/src/{remote-config,posthog-core}.ts`; posthog-android `internal/{PostHogRemoteConfig,PostHogRemoteConfigResponse}.kt`; posthog-ios `PostHog/PostHogRemoteConfig.swift`.

## 5. Events to store as-is for person processing

Capture does no person logic. Per event keep: project token, `distinct_id`, uuid, computed and raw timestamps,
`sent_at`, `now`, client IP, raw `properties`, top-level `$set`/`$set_once` (v0), and `options`, `session_id`,
`window_id` (V1).

| Event | Shape the SDKs send |
| --- | --- |
| `$identify` | `distinct_id` = new id; `properties.$anon_distinct_id` = previous id (absent with `reuseAnonymousId`); `$set`/`$set_once` top-level (browser, `/engage`) or in `properties` (node, mobile) |
| `$create_alias` | `properties.alias` = alias, `properties.distinct_id` = original id |
| `$set` | `properties.$set`, `properties.$set_once`, `properties.$unset` (array of keys) |
| `$groupidentify` | `properties.$group_type`, `$group_key`, `$group_set`; node uses `distinct_id` `$<type>_<key>` when none is given |
| any event | `properties.$groups` (`{type: key}`), `$process_person_profile` (v0) or `options.process_person_profile` (V1), `$set`/`$set_once` |
| `$exception` | `properties.$exception_list`, `$exception_level`; PostHog routes it to its error-tracking lane |
| `$$heatmap`, `properties.$heatmap_data` | browser; PostHog splits `$heatmap_data` off into a `$$heatmap` event |
| `$feature_flag_called` | `$feature_flag`, `$feature_flag_response`, `$feature_flag_request_id`, ... |
| `$performance_event` | dropped (v0 filter, V1 `dropped_performance_event`) |

Read `$set` in both places: PostHog's ingestion merges a top-level `$set`/`$set_once` into `properties`, the
top-level value winning (`nodejs/src/common/utils/event.ts`, `sanitizeEvent`). What happens next is in
`persons.md`.

**Replay (`$snapshot`) never comes through capture.** Browser and mobile send it to `POST /s/` (or
`sessionRecording.endpoint`): a gzipped JSON array of `$snapshot` events (`$snapshot_data`, `$session_id`,
`$window_id`; token in `properties.token` from the browser, `api_key` per event from mobile). The SDKs record only
when config `sessionRecording` is an object, so `false` keeps them off. Oxtrail takes them as replay.md says: the
browser drops every 4xx, mobile drops all but 408, 413, 429, 3xx and 5xx.

Sources: `rust/capture/src/v0_request.rs` (`DataType`, `events()`), `rust/capture/src/events/analytics.rs`, `rust/capture/src/router.rs` (`/s`), `rust/capture/src/payload/recordings.rs`;
posthog-js `packages/browser/src/posthog-core.ts`, `packages/browser/src/extensions/replay/external/lazy-loaded-session-recorder.ts`, `packages/node/src/client.ts`; posthog-android `PostHog.kt`; posthog-ios `PostHog/PostHogSDK.swift`.

## 6. Out of scope, but called under default settings
- `POST`/`DELETE /api/push_subscriptions/` (Android, iOS) once the app has a push token. Android skips it when
  config `push.appIds` lacks its app id and sends it when `push` is absent.
- `GET /api/surveys/` (served: [surveys.md](surveys.md) §2.2) and most `/static/*.js` (browser lazy scripts) load
  only when config enables a feature. The exception: posthog-js from npm always loads `<api_host>/static/<version>/surveys.js`, then
  `/static/surveys.js?v=<version>` if that fails, even when remote config says `surveys: false`.
- Not default: `/i/v1/logs` (`captureLog` or console capture), `/i/v1/ai/events` (`captureAi`), and
  `/flags/definitions` and `.../feature_flags/<key>/remote_config` (server SDKs with a personal API key; served:
  [flags.md](flags.md) §4).

## 7. Where Oxtrail differs (2026-12-01)

- Capture V1 accepts `Content-Encoding` `gzip` and `deflate` only; `br` and `zstd` get 415. No SDK sends them.
- Accepted events go to a disk spool (`<data dir>/spool`) and a queue, then are written in batches; a full
  queue, or a spool that can't be written, answers 503 (V1: with `Retry-After: 1`). A failed batch write is
  retried with backoff, never dropped; after 10 tries it's written one event at a time, and only an event that
  still fails is lost (logged). On startup, events a crash left in the spool are stored, skipping stored ones.
  A 200 means the events are written to the spool file but not yet synced to the disk: a process crash loses
  none of them, while a power loss can lose those accepted after the writer's last sync, which it runs before
  every batch it stores.
- Properties over 1 MiB: legacy capture answers 413 for the request; Capture V1 stores the event with `{}`
  (without its person changes when the properties as sent are over 1 MiB).
- The token, and whether it names a project, are checked before any event is read (§8). So a request without
  a token answers 401 even when its events are malformed, and one whose token names no project answers 200
  without its events being read, even when they are malformed (PostHog reads them first and answers 400).
- A `{"api_key", "batch"}` wrapper, a Capture V1 body or batch item with a key repeated is refused (400): it is
  read without building it, and that reader refuses repeated fields. PostHog keeps the last.
- Feature flags are evaluated as PostHog evaluates them; where `/flags` and the flags API differ is in
  [flags.md](flags.md) §8.
- The client address stored on an event (`ip`) is the one the nearest trusted proxy appended to
  `X-Forwarded-For` (`OXTRAIL_TRUSTED_PROXIES`; by default one proxy, when the peer is on this machine or a
  private network), else the peer's. PostHog's capture takes the leftmost entry, which the sender writes.
- No 408 for stalled bodies and no quota or rate limits.

## 8. Limits

Taken from PostHog's capture (`rust/capture/src/{router,setup,config}.rs`, `payload/decompression.rs`) where it
has them; Oxtrail's own otherwise. An SDK sending as PostHog's SDKs do stays far below every one.

| What | Limit | Past it | From |
| --- | --- | --- | --- |
| Legacy capture body | 20 MiB on the wire, 100 MiB decoded (gzip, base64 and lz-string alike) | 413 | PostHog: `BATCH_BODY_SIZE`, `EVENT_PAYLOAD_MAX_BYTES` (5 × it) |
| One legacy event | 1 MiB of JSON as sent, checked before it's read; 1 MiB of properties once prepared, not counting what GeoIP (§9) adds | 413 for the request | PostHog: its Kafka message limit (`1000000`) |
| Capture V1 body | 10 MiB on the wire, 50 MiB decoded | 413 `payload_too_large` | PostHog: `V1_MAX_COMPRESSED_BODY_BYTES`, `V1_MAX_DECOMPRESSED_BODY_BYTES` |
| `/flags` and `/decide` body | 2 MiB on the wire, checked from `Content-Length` and while it arrives; 4 MiB decoded, counted in the budget below with the values it parses to and the answer | 413; 400 decoded | PostHog: its flags service's body limits |
| One Capture V1 event | 1 MiB of properties, not counting what GeoIP (§9) adds | stored with `{}` | Oxtrail |
| Decoding | 2 to 4 requests (the cores) decode and read their events at once, off the threads that answer requests; the others wait | waits | Oxtrail (PostHog: an optional `CONCURRENCY_LIMIT`) |
| In flight | 256 MiB, shared by every intake request: bodies as they arrive (one of more than 25 MiB is left to its route's 413), then what they decode to, the events made from them, and the answers of `/flags`, `/decide`, the remote config, `/flags/definitions`, a flag's `remote_config/` and the flags API's evaluations ([flags.md](flags.md) §3.2) until they are sent | 503, which the SDKs retry (V1: its JSON error; `/flags` and `/decide`: 504) | Oxtrail |
| Waiting to be written | 100,000 events, and 256 MiB of events, logs and recordings (an event counts twice its properties, a recording block its compressed bytes and its console lines) | 503 (V1 with `Retry-After: 1`) | Oxtrail |
| One write transaction | 1,000 events, or 16 MiB of them and of the person and group properties they read and rewrite (each group once, however many events change it) | the rest go in the next | Oxtrail |
| Person and group properties | 655,360 bytes of JSON each ([persons.md](persons.md) §4, [groups.md](groups.md) §2) | the change isn't applied, the event is stored; the groups API answers 400 | PostHog for persons (`DEFAULT_PERSON_PROPERTIES_DB_CONSTRAINT_LIMIT_BYTES`); Oxtrail for groups, at the same size |
| Console lines of one recording block ([replay.md](replay.md) §4.1) | the first 1,000 distinct lines, each cut to 16 KiB | the rest aren't kept for filters; they still count, and stay in the block | Oxtrail (PostHog keeps every line) |
| Resolving an `$exception`'s frames against source maps ([errors.md](errors.md) §6) | done with the event's preparation, above; one map parsed at a time on its own thread, at most 64 MiB decompressed; 128 MiB of parsed maps kept; an event waits 2 s at most for its sets | its frames stay unresolved, and the event is stored | Oxtrail (cymbal: 512 MiB a map) |

The spool on disk holds what waits to be written, so it is bounded by the same 256 MiB (as JSON lines, at most
about twice that) plus a segment. A restart reads it a segment at a time, 1,000 events or 16 MiB at a time.

Order of checks on legacy capture: decode (400, 413), find the events (400), the token (401: missing, mixed or
invalid), each event's size (413), the project (unknown: 200, nothing read), each event (400). Capture V1 checks
its headers and token first, as PostHog does, then decodes. Writes from outside the writer (sign-in, dashboard
edits) wait their turn for the database instead of failing while it writes.
- `/static/` is not hosted: `GET /static/<version>/<file>.js` and `/static/<file>.js?v=<version>` answer 302 to
  `https://cdn.jsdelivr.net/npm/posthog-js@<version>/dist/<file>.js`, the same file from npm (its hashes match the
  SDK's `integrity.json`). Without a version (the snippet's `array.js`) the target is the posthog-js release the tests
  pin. Anything else under `/static/` gets 404. `toolbar.js` isn't on npm, so the toolbar can't load.

## 9. GeoIP (`OXTRAIL_GEOIP_DB`)

PostHog adds location with a Hog transformation, `template-geoip` (`nodejs/src/cdp/templates/_transformations/geoip/
geoip.template.ts`), run in its analytics pipeline after `sanitizeEvent` and before person processing. Oxtrail does
the same at intake, right before an event's person changes are read (`src/geoip.rs`), on `/e/`, `/batch/` and their
aliases and on Capture V1; recordings (`/s/`) and logs get none, as in PostHog.

- **The address**: the event's `$ip` property when it is a non-empty string, else the request's client address as
  §7 finds it. A `$ip` that isn't an address, or one with no record, adds nothing.
- **Skipped**: `$geoip_disable` truthy as Hog reads it (JavaScript truthiness: `true`, any non-zero number, any
  non-empty string, even `"false"`); posthog-node sends `$geoip_disable: true` unless built with `disableGeoip:
  false`. Also skipped: loopback, private (`10/8`, `172.16/12`, `192.168/16`), link-local, unique-local, shared
  (`100.64/10`) and unspecified addresses, and `::ffff:`-mapped ones of those.
- **What is added**, from a MaxMind `City` record (a `Country` database's records read the same way, without a
  city): `city_name` ← `city.names.en`, `country_name` ← `country.names.en`, `country_code` ← `country.iso_code`,
  `continent_name`, `continent_code`, `postal_code`, `latitude`, `longitude`, `accuracy_radius`, `time_zone`, and
  `subdivision_<n>_code` / `_name` for every subdivision (`n` from 1).
  1. The event gets `$geoip_<key>` for each key found.
  2. `$set` gets `$geoip_<key>` and `$set_once` gets `$initial_geoip_<key>` for every key found **and** `null` for
     each of PostHog's 15 keys not found (`city_name`, `city_confidence`, `subdivision_2_name`,
     `subdivision_2_code`, `subdivision_1_name`, `subdivision_1_code`, `country_name`, `country_code`,
     `continent_name`, `continent_code`, `postal_code`, `latitude`, `longitude`, `accuracy_radius`, `time_zone`). So
     a record without a city clears the person's `$geoip_city_name`. `city_confidence` is never found, as in PostHog.
     Keys the SDK put in `$set` stay; the location's overwrite the same names.
- **The database**: Oxtrail reads the file with `maxminddb` 0.33 into memory at startup, checks its modification time
  every hour and reads it again when it changed. A missing or unreadable file logs a warning and leaves lookups off
  (or the loaded copy in use); the server still starts. `GET /api/geoip/` answers `{"database": {"database_type",
  "build_epoch", "description"}}` (the English description), or `{"database": null}`.

Where Oxtrail differs:
- PostHog downloads MaxMind's GeoLite City from its own CDN; Oxtrail bundles and downloads none. Without
  `OXTRAIL_GEOIP_DB`, nothing is looked up.
- PostHog's template looks up `89.160.20.129` (a Swedish test address) for `127.0.0.1` and `192.168.*`; Oxtrail
  looks nothing up for private and loopback addresses.
- PostHog writes the client address into the event's `$ip` property (unless `anonymize_ips`); Oxtrail keeps it in
  the event's `ip` column only, as before.
- Events stored before the database was set, or while it was missing, keep no location.
