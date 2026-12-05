# Feature flags

Taken from PostHog's flags service (`rust/feature-flags`: hashing, bucketing, the condition walk, property
matching, dependencies, the request and its answers), its flags API (`products/feature_flags/backend/`:
`api/feature_flag.py`, `api/filters_schema.py`, `filters_validation.py`, `reserved_variant_keys.py`; the bulk tags
of `posthog/api/tagged_item.py`) and its MCP server's flag tools (`services/mcp`), all MIT, read at `5519d05`
(2026-12-01). Oxtrail's code: `src/flags/` (evaluation, storage, validation, the per-project snapshot, the
local-evaluation body, the call rollup), `src/api/flags.rs` and `src/api/flags/` (the API), `src/intake/flags.rs`
(`/flags`, `/decide` and remote config) and `src/intake/local.rs` (local evaluation). Checked by the unit tests in
`src/flags/`, `tests/flags.rs`, the SDK tests in `tests/sdk` (posthog-js and posthog-node read flags from `/flags`,
and posthog-node evaluates locally from `/flags/definitions`) and PostHog's MCP server in `tests/mcp`.

## 1. A flag

A flag belongs to one project and is stored as PostHog's `posthog_featureflag` keeps it: an integer `id` (unique
across the instance), a `key` unique in the project (deleted flags included), `name` (its description), the v1
targeting `filters`, `active`, `deleted`, `archived`, `version` (1 on create, one more on every change),
`ensure_experience_continuity`, `is_remote_configuration`, `evaluation_runtime` (`all`, `client`, `server`),
`bucketing_identifier` (`distinct_id`, `device_id`), `tags`, `evaluation_contexts`, who created and last changed
it, and when. `creation_context` marks flags another part of Oxtrail made (`surveys`); the API never shows it.

`filters` is normalised on write as PostHog's serializer normalises it: unknown keys are dropped,
`aggregation_group_type_index` is written out on the flag and on each condition, a group filter without
`group_type_index` takes its condition's group type before the rules run, property keys become text, legacy
operators get their names (`min` → `gte`), and a payload sent as JSON is kept as its JSON text.

A deleted flag gives up its key: it becomes `<key>:deleted:<id>`, and restoring it takes the key back, or
`<key>-2`, `<key>-3`… when another flag holds it meanwhile.

## 2. `/flags` and `/decide`

Routes, query parameters, body encodings and the shape each SDK asks for are in [intake.md](intake.md) §3.

**Order of work.** The body is bounded before it is read (2 MiB on the wire, from `Content-Length` and while it
arrives; 4 MiB once decoded) and decoded inside intake's memory budget, which counts the body, its decoded text and
the values it parses to, counted before they are built (504 with `Retry-After: 1` when the budget is spent: the
SDKs retry 502 and 504 for flags, not 503). A body of up to 64 KiB without compression is decoded on the request's
task, any other in an evaluation turn. Then the known-absent lists are checked (400), the token is checked (401),
`distinct_id` is required unless `disable_flags` is true (400), and the project's flags are read from its
snapshot. A project without flags, or a request with `disable_flags: true`, gets the empty answer without any
other read or turn.

**Turns.** Evaluation, and building a project's snapshot, run on the blocking pool in turns: half the cores, at
least one, at once. Up to 1,024 requests a turn wait for one, each at most 2 s; past either, the request answers 504
`Evaluation pool busy, timed out after <ms>ms. Please retry.`, PostHog's answer when its evaluation pool is busy.
Between turns a request reads only what its flags need, off its task: the group types (when a flag aggregates by
group), the stored person and groups (when a flag reads a property the request doesn't carry), and the continuity
hash keys (below). The answer is encoded once, stored payloads as they are stored, and held in intake's budget
until it is sent. Nothing is written on the request's task.

**Evaluation** is PostHog's, step for step:

- The bucketing hash is SHA-1 of `<flag key>.<id>` (`<id>` the distinct id, the device id with
  `bucketing_identifier: device_id`, or the group key for a group flag), its first 15 hex digits over
  `0xfffffffffffffff`. Variants hash with the salt `variant`. Every user is in the same rollout group and variant
  as in PostHog; the SDKs' shared consistency vectors pin it (`src/flags/eval/tests.rs`).
- Conditions are tried in order, super conditions (early access) and holdouts first; the answer's reason is
  PostHog's (`condition_match`, `out_of_rollout_bound`, `no_condition_match`, `no_group_type`,
  `super_condition_value`, `holdout_condition_value`, `missing_dependency`), with its condition index and text.
- Properties come from the request (`person_properties`, `group_properties`; `distinct_id` and each group's
  `$group_key` added as PostHog adds them), then from the stored person and groups for the keys the request lacks,
  unless the request names the key in `person_property_keys_known_absent` or `group_property_keys_known_absent`,
  or sends `only_use_override_person_properties`. `$initial_*` and `$os` fall back as PostHog's do.
- Matching follows PostHog's legacy rules: `exact` is truthy-equal (`"true"` matches `true`, numbers match their
  text), a property set to `null` counts as set, and dates (`is_date_before`, `is_date_after`, `is_date_exact`,
  relative `-7d`) are read in UTC. `regex` uses `fancy_regex` with a 10,000-backtrack limit, as PostHog does;
each automaton it compiles to is bounded (§9), and a stored pattern past the bound matches nothing and is logged.
`gt`, `gte`, `lt` and `lte` compare numbers; a filter value that isn't one is stored (PostHog's API stores it) and
matches no one, as in PostHog's flags service.
A request value is parsed once for every filter that reads it (as a date, number, version or lowered text).
- A flag that depends on another (`type: "flag"`) sees that flag's answer for this request; dependencies are
  evaluated in stages computed when the snapshot is built.
- A condition on a group type whose key the request doesn't send (`groups`) is skipped; a flag left with no
  other match answers `false` with `no_group_type`.
- GeoIP: when `OXTRAIL_GEOIP_DB` is set, a flag reads a `$geoip_*` property and the request doesn't send
  `geoip_disable: true`, the client's public address (as [intake.md](intake.md) §7 finds it) fills the eleven
  `$geoip_*` person properties the request lacks, as PostHog's flags service fills them.
- `flag_keys` / `flag_keys_to_evaluate` limit the answer to those flags (and the flags they depend on);
  `evaluation_contexts` (`evaluation_environments`) keeps flags without contexts and flags sharing one;
  `evaluation_runtime` (else the caller's user agent and headers, as PostHog detects them) leaves out `client`
  flags for server SDKs and `server` flags for browsers and apps, and a caller that is neither gets only `all`
  flags; `only_evaluate_survey_feature_flags` keeps only survey flags. Inactive and deleted flags are never
  evaluated or listed.
- Experience continuity (`ensure_experience_continuity`), as PostHog: when a selected continuity flag's value
  depends on the hash (a rollout under 100% or variants), the persons of `distinct_id` and `$anon_distinct_id`
  and their stored hash keys are read. A continuity flag hashes on the stored key (the distinct id's person
  first), else on `$anon_distinct_id`, else on the distinct id. When the request sends `$anon_distinct_id` (other
  than the cookieless sentinel `$posthog_cookieless`), a person was found and an active continuity flag has no key
  for them, the writer stores `$anon_distinct_id` for every active continuity flag each found person lacks (a
  stored sentinel is replaced, any other key kept); the answer already uses it. Nothing is stored for a distinct
  id without a person, as in PostHog. A merge moves the merged person's keys to the survivor, which keeps its own
  on a clash; Oxtrail deletes persons and projects only by merging. When the keys can't be read, every continuity
  flag answers `failed` with `hash_key_override_error`.

**Answers.** Every shape of [intake.md](intake.md) §3, with the project's flags:

```json
{"errorsWhileComputingFlags": false,
 "flags": {"simple-flag": {"key": "simple-flag", "enabled": true, "variant": null,
   "reason": {"code": "condition_match", "condition_index": 0, "description": "Matched condition set 1"},
   "metadata": {"id": 1, "version": 1, "description": null, "payload": "{\"limit\": 5}", "has_experiment": false}}},
 "requestId": "019a…", "evaluatedAt": 1764583200000}
```

- v2 (`/flags?v=2`, `v=4`, `/decide?v=4`): `flags`, one entry per evaluated flag. A payload is the stored JSON text
  of the value served (`"true"` for a boolean flag, the variant's key otherwise), only while the flag is enabled.
- Legacy (`/flags?v=1`, `/decide?v=3`): `featureFlags` (the variant, else `true`/`false`) and
  `featureFlagPayloads` (enabled flags with a payload only).
- `/decide?v=2`: `featureFlags`, enabled flags only; `/decide` without `v`: the list of enabled keys.
- A flag that can't be evaluated is `failed: true`, `enabled: false`, with `errorsWhileComputingFlags: true`:
  `database_error` when the person or groups couldn't be read, `dependency_failed` when a flag it depends on
  failed, `timeout` past the matching work (§9), and `hash_key_override_error` when the continuity keys couldn't
  be read. The other flags still answer.
- `config=true` and `/decide` merge the project's remote config, as [intake.md](intake.md) §3 describes.

**Remote config.** `hasFeatureFlags` is true when the project has at least one active, undeleted flag (survey flags
included), in `/array/<token>/config`, `/array/<token>/config.js` and every `/flags` or `/decide` answer that
carries the config. One function decides it, from the same snapshot `/flags` evaluates.

Server SDKs with a personal API key evaluate locally from `/flags/definitions` (§4).

## 3. The flags API

Under `/api/projects/<id>/feature_flags/` (also `/api/environments/<id>/…`), with a personal API key or the
dashboard's session. `@current` with `?token=<project token>` (or `api_key`) names that token's project.

### 3.1 Flags and their actions

| Request | Answer |
|---|---|
| `GET /` | PostHog's page `{count, next, previous, results}`; `limit` (default 100, at most 1,000) and `offset`; filters `search` (key or name, spaces, `_` and `-` alike), `active` (`true`, `false`, `STALE`: active, no call for 30 days or none since a creation 30 days ago and fully rolled out, as PostHog's SQL reads it), `archived`, `created_by_id`, `key`, `type` (`boolean`, `multivariant`, `experiment`, `remote_config`), `evaluation_runtime`, `tags`, `excluded_tags`, `excluded_properties`, `ids`, `deleted`; `order` by `key`, `name`, `created_at`, `updated_at`, `active` (`-` for descending). Survey flags never show; archived ones only when `archived` is sent. `next` and `previous` keep every filter sent. Each flag carries `last_called_at` and `status` (§5) |
| `POST /` | 201, the flag as PostHog's serializer writes it; 400 as PostHog refuses (below) |
| `GET /<id>/` | the flag, deleted ones included; 404 for another project's id |
| `PATCH /<id>/`, `PUT /<id>/` | the changed flag. `version` older than the stored one: 409 only when a field both sides changed differs, else the stale fields are dropped. `{"deleted": true}` soft-deletes, `{"deleted": false}` restores |
| `DELETE /<id>/` | 405, empty (PostHog deletes by `PATCH`) |
| `POST /<id>/enable/`, `/disable/` | the flag; `version` checked (409); a no-op when already so |
| `POST /<id>/archive/`, `/unarchive/` | the flag; archiving an enabled flag is refused (400) |
| `POST /<id>/set_release_condition_rollout/` | `{"condition_index", "rollout_percentage", "version"}`: one condition's rollout |
| `POST /<id>/roll_out_to_everyone/` | `{"version", "variant_key"}` (`variant_key` required for a multivariate flag, refused for a boolean one): that variant at 100%, and a first condition for everyone at 100% unless the flag starts with one |
| `GET /<id>/dependent_flags/` | the active flags that depend on it, `[{id, key, name}]` |
| `GET /<id>/status/` | PostHog's `{status, reason, reason_states_rollout, rollout}` (§5) |
| `GET /<id>/usage/?days=30` | Oxtrail's: the flag's calls a day by response (§5) |
| `GET /<id>/remote_config/` | the payload of a remote-config flag, for the SDKs (§4.2) |
| `GET /activity/`, `GET /<id>/activity/` | an empty page `{results: [], next: null, previous: null, total_count: 0}` (§8) |
| `POST /bulk_keys/` | `{"keys": {"<id>": "<key>"}}`, with PostHog's `warning` for ids it can't read |
| `POST /bulk_delete/` | by `ids` or by the list's `filters`; `{"deleted": [...], "errors": [...]}`, one transaction; each refusal's `rollout_state` and `active_variant` are PostHog's checker's |
| `POST /bulk_update_tags/` | `{"ids", "action": "add" \| "remove" \| "set", "tags"}`; `{"updated": [...], "skipped": [...]}`, one transaction |

**Refusals** are DRF's `{"type": "validation_error", "code", "detail", "attr"}`: PostHog's codes and messages for
its own rules (the serde guard, every cross-field rule with its `cross_field.*` code, reserved variant keys, the
2,000-flag limit, dependencies: missing, self, cycles, disabling or deleting a flag others depend on), and
`invalid_input` for Oxtrail's bounds (§9). A deleted flag's actions answer `{"success": false, "error": …}` as
PostHog's do; the bulk endpoints answer `{"error": …}`.

Other paths under `feature_flags/` answer 404 `Oxtrail doesn't serve feature flags <what> yet.` (§7).

### 3.2 Evaluating flags

Three actions evaluate flags for someone, through `/flags`'s own pipeline: the project's snapshot, the same
evaluation turns, work bound and properties (§2), and intake's budget for the request and the answer. A signed-in
member gets nothing through them that the token on `/flags` doesn't give, and every request is bounded (§9). No
turn within 2 s answers PostHog's 503 `{"error": "Feature flag evaluation service is temporarily unavailable.
Please try again."}` with `Retry-After: 1`; a spent budget answers intake's 503.

| Request | Answer |
|---|---|
| `GET /evaluation_reasons/?distinct_id=&groups=&flag_keys=` | `{"<key>": {"value", "evaluation": {"reason", "condition_index", "description"}}}` for every flag `/flags` would evaluate for that distinct id (every runtime, survey flags included), and each inactive one as `{"value": false, "evaluation": {"reason": "disabled", "condition_index": null}}`. `distinct_id` is required (400); `groups` is JSON object text; `flag_keys` repeated or one JSON array narrows it |
| `GET /my_flags/?groups=&flag_keys=` | `[{"feature_flag": {id, team_id, name, key, filters, deleted, active, …}, "value"}]`: every live flag but survey flags, newest first, evaluated for the signed-in user by the `distinct_id` `/api/users/@me/` gives them (their id) |
| `POST /<id>/test_evaluation/` | Below |

**`test_evaluation`** sends `{"distinct_id": "alice"}` or `{"person_id": "<person uuid>"}` (one of them, 400 for
both or neither), and optionally `"groups": {"company": "acme"}`. Oxtrail reads that person's stored properties (a
distinct id with no person has none; an unknown `person_id` answers 404 `{"detail": "Person not found for
person_id: <id>"}`; a person is evaluated by its smallest distinct id, as PostHog picks it) and evaluates the one
flag as `/flags` would, then answers:

```json
{"flag_key": "new-checkout", "result": true, "reason": "condition_match",
 "reason_description": "Matched condition set 1", "condition_index": 0, "payload": null,
 "person_properties": {"email": "alice@example.com"}, "evaluation_distinct_id": "alice",
 "conditions": [{"index": 0, "properties": [], "rollout_percentage": 100.0, "variant": null, "matched": true,
   "properties_matched": true, "rollout_excluded": false, "explanation": "…"}]}
```

`result` is the variant or `true`/`false`; `payload` is the served payload, parsed; `person_properties` holds only
the stored properties the flag's filters read; `evaluation_distinct_id` is the `distinct_id` sent (`null` for a
`person_id`); `conditions` says why each release condition matched or not, as PostHog's flags service explains it.
`timestamp` (a past evaluation) answers 400 `{"error": "Could not reconstruct flag at timestamp due to incomplete
history."}`: Oxtrail keeps no flag history.

## 4. Local evaluation and remote config

Answered as PostHog's flags service answers them (`rust/feature-flags` `api/flag_definitions.rs`,
`api/remote_config.rs`), with the body PostHog's `local_evaluation.py` builds.

### 4.1 Flag definitions

`GET /flags/definitions?token=<project token>&send_cohorts` (as posthog-node 6.2.1 asks, tested),
`/flags/definitions/`, and `GET /api/feature_flag/local_evaluation/?token=` (older SDKs), with `Authorization: Bearer
<personal API key>`:

```json
{"flags": [{"id": 1, "team_id": 1, "name": "", "key": "beta", "filters": {"groups": [...]}, "deleted": false,
  "active": true, "ensure_experience_continuity": false, "version": 3, "evaluation_runtime": "all",
  "bucketing_identifier": "distinct_id", "evaluation_contexts": [], "has_experiment": false}],
 "group_type_mapping": {"0": "company"}, "cohorts": {}, "minimal_flag_called_events": false,
 "property_matching_version": 1, "null_counts_as_not_set": false}
```

- Every flag that isn't deleted, inactive ones too (the SDKs read `active`), by key. Survey flags are left out, as
  PostHog leaves them out.
- A flag dependency (`type: "flag"`) names the key of the flag it depends on and carries `dependency_chain`, the
  order to evaluate it in; the chain is empty for a cycle, a flag depending on itself, or a flag the body doesn't
  hold (a dependency on a survey flag keeps its id).
- `group_type_mapping` holds the project's group types by index; `cohorts` is empty, since Oxtrail has no cohorts.
- `ETag: W/"<etag>"` and `Cache-Control: private, must-revalidate`, the etag being PostHog's: the first 16 hex digits
  of the body's SHA-256. `If-None-Match` with it, weak or strong, quoted or not, answers 304 without a body. A flag
  write or a new group type gives a new etag.

**Refusals**, in PostHog's order, each 401 `{"type": "authentication_error", "code", "detail", "attr": null}`
unless noted:

| Request | Answer |
|---|---|
| A query or header past its bound (§9) | 400, text |
| No `token`, no bearer | `not_authenticated`, `Authentication credentials were not provided.` |
| No `token`, a `phs_` bearer | `authentication_failed`, `Secret API token is invalid.`: Oxtrail has no project secret keys |
| No `token`, another bearer | 400, text `The 'token' query parameter is required unless authenticating with a phs_-prefixed token.` |
| A token that names no project | `authentication_failed`, `The provided API key is invalid or has expired. Please check your API key and try again.` |
| No bearer; a `phs_` bearer | as without a token |
| A personal key Oxtrail doesn't know | `authentication_failed`, `Personal API key is invalid.` |
| `HEAD`; `OPTIONS`; another method | 200 JSON, no body; 200 (intake's CORS layer); 405 with `Allow: GET, OPTIONS, HEAD` |

A session cookie is no credential here. Any user's personal key reads any project's definitions by its token:
Oxtrail has one organization and no per-project access (PostHog checks the key's scopes and the team's access).

**Cost.** The body is built in an evaluation turn (§2) once per snapshot generation and set of group types, and
kept: requests in between share it, a flag write moves the generation, and the next request builds again. Each
request reads the project's group types (one indexed read). At most 1,024 projects' bodies and 64 MiB are kept, the
least used dropped; a body larger than 64 MiB is built for each request. Each answer holds its length in intake's
budget until it is sent. No turn within 2 s, or a spent budget, answers 503 with `Retry-After: 1`; posthog-node
keeps the definitions it has on any status but 401, 403 and 429 (back off) and 402 (drop them).

At the write bounds (measured in the image, host load 13 to 27): flags of one condition with an `exact` filter of
34 emails reach the project's 8 MiB of compiled weight at 1,592 flags, before the 2,000-flag bound. Their
definitions are 2.1 MB, sent uncompressed. The first request built them in 43 ms; a cached answer took 12 ms at the
median (21 ms at most), a `304` 1.8 ms, the first request after a write 44 ms. 100 clients at once all got `200`
within 2.2 s, the slowest in 1.1 s, and the server's memory went from 93 MiB after the writes to a peak of 123 MiB.

**In the SDK.** posthog-node evaluates with its own copy of PostHog's rules, so a local answer must equal
`/flags`'s. `tests/sdk/node.test.ts` checks it: posthog-node 6.2.1 gives the same value locally and through
`/flags` for 200 distinct ids on a multivariate person flag, a group flag and a flag dependency. A flag it can't
settle locally (an experience-continuity flag, a property it lacks, a group it isn't given) it asks `/flags` for,
unless `onlyEvaluateLocally` is set; then it is `undefined`.

### 4.2 Remote config

`GET /api/projects/<id or @current>/feature_flags/<key or id>/remote_config/?token=<project token>` with `Authorization:
Bearer <personal API key>` (posthog-node's `getRemoteConfigPayload`; the Android and iOS SDKs call it too):

- The flag must be a remote-config flag (`is_remote_configuration`) of that project and not deleted; else 404 with
  an empty body. A path of digits is an id, any other a key.
- 200 with the stored `payloads["true"]` as JSON, which is the payload's text as a JSON string
  (`"{\"limit\": 5}"`); `null` when the flag is disabled; an empty body without a content type when it has no
  payload or an empty one.
- `ETag: W/"<etag>"` (the etag of §4.1 over this body, so it equals PostHog's for the same payload), `Cache-Control:
  private, no-cache`, `Vary: Authorization`; a matching `If-None-Match` answers 304.
- `token`, or `api_key`; an empty one counts as absent. A token that names no project answers 401 with an empty
  body. With a token, the path's project must be the token's (`@current`, its id or its number; another answers
  404); without one, the personal key reads the path's project. The bearer is checked as in §4.1.
- `HEAD` answers 200 without a body, `OPTIONS` 204 with `Allow: GET, OPTIONS, HEAD`, other methods 405 with it.
  Each answer holds its length in intake's budget.

## 5. Usage: `$feature_flag_called`

The SDKs send `$feature_flag_called` when code reads a flag (posthog-js once per flag and value, or per session with
`deduplicateCallsPerSession`), with `$feature_flag` (the key) and `$feature_flag_response` (the variant, `true`,
`false`, or none for a missing flag). Oxtrail stores it like any event, and the writer counts each one it stores, in
the transaction that stores it (a savepoint), into two tables (migration `0022_flag_calls`):

```sql
CREATE TABLE "flag_last_calls" ("project_id" BLOB NOT NULL, "flag_key" TEXT NOT NULL,
    "last_at_ms" INTEGER NOT NULL, PRIMARY KEY ("project_id", "flag_key"));
CREATE TABLE "flag_calls" ("project_id" BLOB NOT NULL, "flag_key" TEXT NOT NULL, "day" INTEGER NOT NULL,
    "response" TEXT NOT NULL, "count" INTEGER NOT NULL,
    PRIMARY KEY ("project_id", "flag_key", "day", "response"));
```

- `day` is the event's UTC day (days since 1970-01-01); `response` is a string response as it is, any other JSON
  as its text (`true`, `false`), and `null` when missing or `null` (iOS sends `null` for a missing flag).
- A key keeps 64 responses a day; later ones that day are counted under `$other`, as is a response over 400
  characters. A `$feature_flag` that is empty or over 400 characters is not counted.
- Counted by key, so a deleted flag's calls stay under its old key, and a new flag with that key continues them.

**The counts are exact.** Each stored event is counted once, in its own transaction; an event whose uuid was
already stored is not counted again. The one way a count falls short is a failed counting statement: the events
are kept, and the error is logged with the number of calls lost.

**Cost.** Without flag calls, none measurable. With a full queue and one event in ten a `$feature_flag_called`,
intake accepted about 5 to 10% fewer events a second: per batch, the writer reads each (key, day)'s kept responses,
then upserts the counts. In those runs every key's total equalled its stored calls.

**What reads them.** Nothing reads `events`:

- `last_called_at` on every flag of the list and `GET /<id>/`: the key's latest call, from `flag_last_calls`;
- `GET /<id>/status/`: PostHog's status checker (`flag_status.py`) over that time. `status` is `active`, `stale`,
  `archived` or `deleted` (PostHog's `unknown` is for a flag it can't load, which here answers 404); `reason` is
  PostHog's text: `Flag has been deleted`, `Flag has been archived`, `Flag is disabled (not evaluated for
  staleness)`, `Flag has not been called in <n> days` (30 days or more), `Flag was called today`, `Flag was last
  called <n> day(s) ago`, a fully-rolled-out text for a flag created over 30 days ago and never called (`This flag
  will always use the variant "<v>"`, …), else `Flag has no usage data yet`;
- `GET /<id>/usage/?days=30` (1 to 365 days to today, UTC):

```json
{"flag_key": "new-checkout", "days": 30, "date_from": "2026-11-05", "date_to": "2026-12-04",
 "dates": ["2026-11-05", "…", "2026-12-04"], "total": 1520, "last_called_at": "2026-12-04T10:12:09.120000Z",
 "series": [{"response": "true", "total": 1200, "counts": [0, "…", 41]},
            {"response": "false", "total": 320, "counts": [0, "…", 12]}]}
```

  One series a response, the largest first, each with a count for every day; past 25, the rest are summed into
  `$other`. One key range of `flag_calls` is read.

## 6. What the MCP server's tools get

`create-feature-flag` (its follow-up `releases/flag_suggestions/` lookup 404s, which it ignores),
`feature-flag-get-all`, `feature-flag-get-definition`, `feature-flag-get-definition-by-key`, `update-feature-flag`
(its read-then-PATCH keeps group targeting; a group filter of another group type gets the
`cross_field.group_property_type_index_mismatch` 400, which it turns into guidance), `feature-flag-enable`,
`-disable`, `-archive`, `-unarchive`, `feature-flag-set-release-condition-rollout`,
`feature-flag-roll-out-to-everyone`, `delete-feature-flag`, `feature-flag-restore`,
`feature-flags-dependent-flags-retrieve`, `feature-flags-activity-retrieve`, the three bulk tools,
`feature-flags-status-retrieve`, `feature-flags-evaluation-reasons-retrieve`, `feature-flags-test-evaluation-create`
and `feature-flags-my-flags-retrieve` work. The server has no tool for local evaluation or remote config.
`feature-flag-rules-update` gets PostHog's `filters.version is reserved` 400. The rest are §7's 404s.

## 7. Not served yet

| What | Answer today |
|---|---|
| `<id>/versions/…`, `user_blast_radius/`, `copy_flags/`, `scheduled_changes/` | 404 `Oxtrail doesn't serve feature flags … yet.` |
| Cohort filters, holdouts, rules v2 (`filters.version`) | 400 at write time |
| A test evaluation at a past `timestamp` | 400 (§3.2) |
| The activity log | always empty |
| The dashboard's per-user test and usage panel | not built yet: the routes are served (§3.2, §5), the flag page leaves a place for each |

## 8. Where Oxtrail differs

- Rules: every PostHog cross-field rule is enforced, as PostHog's tests run them (PostHog production enforces only
  its serde guard today). Group type indexes are 0 to 4, the five types Oxtrail stores; PostHog accepts any.
- `filters.version` (rules v2), `type: "cohort"` filters and `holdout` are refused with 400: Oxtrail has no
  cohorts, experiments or v2 rules yet.
- Bulk delete keeps a flag that an active flag staying after the request depends on, also when that dependent was
  in the request but is kept itself; PostHog ignores every dependent in the request, which can leave a kept flag
  depending on a deleted one.
- `bulk_keys` reads deleted flags too, as PostHog does.
- The activity log is always empty.
- An unknown `evaluation_runtime` in a `/flags` request reads as `all`.
- A request whose matching passes its work (§9) gets `failed` flags; PostHog has no such bound.
- A body whose decoding doesn't fit intake's memory budget, or an answer that doesn't, answers 504, which the SDKs
  retry.
- Continuity keys are stored by the writer after the answer, where PostHog stores them before; the answer is the
  same. A `$anon_distinct_id` over 400 characters (PostHog's column) is used for the answer and not stored. A merge
  keeps the surviving person's key on a clash, as PostHog's `personhog-identity` does; its rules for the cookieless
  sentinel never apply, since Oxtrail never stores it.
- `last_called_at`, `status/` and `active=STALE` read Oxtrail's exact count of stored `$feature_flag_called` events
  (§5); PostHog reads them from its analytics store. `usage/` is Oxtrail's own; PostHog's flag page runs an insight.
- `test_evaluation` refuses `timestamp`, and its reads fail as Oxtrail's do (503), not with PostHog's 502.
- Local evaluation and remote config: there are no project secret keys (`phs_`), so only a personal key reads them;
  any user's key reads any project (PostHog checks scopes and team access); `OPTIONS` on the definitions answers
  intake's CORS 200, not 204; a busy or spent server answers 503 with `Retry-After: 1`; remote config with a token
  answers only the token's own project, where PostHog ignores the path's project.

## 9. Limits

Every size a flag write can set has a bound, so `/flags` never meets an unbounded flag. Past one, the write answers
400 (`invalid_input`, the `detail` naming the number and the bound; PostHog's own messages where PostHog has the
bound). Each is tested at its value and one past it (`src/flags/validate/tests.rs`, `tests/flags.rs`,
`src/flags/eval/tests.rs`).

| What | At most | Past it |
|---|---|---|
| Live flags in one project | 2,000 | 400, PostHog's message |
| `filters` of one flag, as compact JSON | 512 KiB | 400, PostHog's message |
| Memory all of a project's live flags hold once compiled (filters, values, payloads, regex automata and their caches) | 8 MiB | 400 |
| Conditions of one flag | 100 | 400 |
| Property filters of one condition | 50 | 400 |
| Values of one property filter | 1,000 | 400 |
| Variants | 100 | 400 |
| One payload, as JSON text | 256 KiB | 400 |
| A `regex` / `not_regex` pattern; all of one flag's | 1 KiB; 4 KiB | 400 |
| Steps in the longest chain of flag dependencies | 20 | 400 |
| Key; variant key | 400 characters | 400 |
| `name` | 4,000 characters | 400 |
| `tags`; `evaluation_contexts` | 100; 100 | 400 |
| One tag or context | 255 characters | 400 |
| Group type index | 0 to 4 | 400 |
| `search` in the list | 200 characters | 400, PostHog's message |
| `limit` in the list | 1,000 | cut to it |
| `bulk_delete` ids; `bulk_keys` ids | 2,000; 2,000 | 400 |
| `bulk_update_tags` ids; tags; ids × tags | 500; 100; 10,000 | 400 |
| A flag's tags after `bulk_update_tags` | 100 | that flag is skipped with the reason |
| `/flags` body: on the wire; decoded | 2 MiB; 4 MiB | 413; 400 |
| `person_property_keys_known_absent`; each group type's `group_property_keys_known_absent` | 1,000; 1,000 | 400, PostHog's text |
| `distinct_id` | 200 characters | cut to it |
| Matching work of one `/flags` request: 100 units a filter, a unit a byte read or derived (50 a byte parsed as a date; 4 a byte through a regex, or (n+1) × min(n+1, 10,001) per automaton of a pattern with a lookaround or a backreference, over n bytes) | 100,000,000 units, about 0.1 s | the flag that passes it and every later flag with filters answer `failed` (`timeout`) |
| A regex's backtracking while matching | 10,000 backtracks | the filter doesn't match, as in PostHog |
| Each automaton a regex compiles to; its lazy DFA cache on each thread | 1 MiB; 256 KiB | 400 `invalid regex pattern`; a stored one matches nothing and is logged |
| Evaluations at once; requests waiting a turn; the wait | half the cores, at least 1; 1,024 a turn; 2 s | 504, PostHog's text |
| A `/flags` request's body, decoded text, parsed values and answer | intake's budget (256 MiB for all requests) | 504, `Retry-After: 1` |
| `evaluation_reasons` and `my_flags` query string; `test_evaluation` body | 32 KiB; 64 KiB | 400 |
| Their `distinct_id` | 200 characters | 400 |
| Their evaluations at once, waiting, and the wait; their request, `groups`, tested person and answer | as `/flags`; intake's budget | 503, PostHog's text; 503 |
| `usage/` `days` | 1 to 365 | 400, DRF's text |
| Responses a flag key keeps a day in `flag_calls`; characters of a counted key; of a response | 64; 400; 400 | counted as `$other`; not counted; counted as `$other` |
| Series in a `usage/` answer | 25 | the rest summed as `$other` |
| `/flags/definitions`, `local_evaluation/` and `remote_config/` query string; `Authorization`; `If-None-Match` | 2 KiB; 1 KiB; 1 KiB | 400, text |
| `remote_config/` flag key or id | 400 characters | 400, text |
| Their builds at once, waiting, and the wait; each answer | as `/flags`; intake's budget | 503, `Retry-After: 1` |

The snapshot cache keeps at most 1,024 projects' flags and 64 MiB of what they hold once compiled, dropping the
least used; the definitions cache keeps at most 1,024 projects' bodies and 64 MiB.
