# Surveys

Taken from PostHog's surveys (`products/surveys/backend/`: the model, the serializers and viewset in `api/survey.py`, the
results in `responses/{stats,fetch_rows,per_question_stats}.py`), its `/api/surveys` server
(`rust/hypercache-server/src/api/surveys.rs`), remote config (`posthog/models/remote_config.py`), the ingestion step that
sets `$survey_last_seen_date`, the responses-limit task (`posthog/tasks/stop_surveys_reached_target.py`), the MCP
server's survey tools, and the SDKs that show surveys: posthog-js 1.456.2 (`@posthog/browser-common` 0.14.2),
posthog-react-native 4.88.2, posthog-ios 4.2.1, posthog-android 4.2.2, posthog_flutter 6.1.1. PostHog read at
`5519d055e38f` (2026-12-01); nothing under `ee/`. Oxtrail's code: `src/surveys/`. Checked with PostHog's MCP server in
`tests/mcp`.

## 1. What is served

Popover, widget and API surveys with open, link, rating (number or emoji), single and multiple choice questions,
branching, display conditions (URL, selector, device types, wait period, events), partial responses, a responses limit,
and translations as given. The SDKs fetch them (§2), intake keeps a row of every survey event (§4), and the API
answers PostHog's survey routes with PostHog's results (§3, §5). Not yet: §8.

## 2. What the SDKs fetch

### 2.1 One survey, as every SDK decodes it

PostHog's `SurveyAPISerializer`, the same for `/api/surveys/` and remote config:

```json
{"id": "0193a9c2-…", "name": "Checkout feedback", "type": "popover",
 "linked_flag_key": null, "targeting_flag_key": null, "internal_targeting_flag_key": null,
 "questions": [{"id": "4a7c…", "type": "rating", "question": "How was checkout?", "display": "number", "scale": 5}],
 "conditions": null, "appearance": {"displayThankYouMessage": true, "thankYouMessageHeader": "Thank you for your feedback!"},
 "start_date": "2026-12-02T10:00:00.000Z", "end_date": null,
 "current_iteration": null, "current_iteration_start_date": null, "schedule": "once", "enable_partial_responses": false}
```

- Only **running** surveys: not archived, `start_date` set, `end_date` null; ordered by `start_date`, `created_at`, `id`
  (the SDKs show the first of two that collide).
- Dates are UTC with exactly three fraction digits and `Z`: posthog-ios 4.2.1 decodes no other form.
- No `description`; questions lose `isNpsQuestion`; `translations` only when set. PostHog sanitizes question and
  appearance HTML here; Oxtrail refused unsafe HTML when the survey was saved (§3.3), so it serves what it stored.
- The flag keys are always null: Oxtrail doesn't link surveys to feature flags yet, so a survey shows to everyone its
  conditions match.

### 2.2 `GET|POST|HEAD|OPTIONS /api/surveys/`

- Token: `?token=`, else `?api_key=`; for `POST` also from a form body. None → 401 `Token not provided` (text); over
  200 characters → 400 `Token too long`; not `[A-Za-z0-9_-]` → 400 `Invalid token format`. A body over 64 KiB → 413
  before it is read.
- An unknown token → 200 `{"surveys": []}`, reading no survey. A known one → 200 `{"surveys": [<§2.1>…]}` **whatever
  the project's `surveys_opt_in`**, as PostHog serves it (only remote config is gated).
- `HEAD` → 200 with no body. `OPTIONS` is answered by intake's CORS layer, as on every intake route (200 with the
  CORS headers; PostHog: 204 with `Allow: GET, POST, OPTIONS, HEAD`).
- The answer comes from memory: each project's running surveys are read by one statement on first use and kept until
  a survey of the project starts or stops being served (created, changed, launched, stopped, archived, deleted, or
  ended by its responses limit). At most 64 MiB is kept over all projects; past it the memory starts over.

posthog-js (browser-common 0.14.2) fetches it only when remote config's `surveys` is a non-empty list, or when the
page calls `getSurveys`/`getActiveMatchingSurveys`; with `surveys: false` it builds its survey manager without
automatic display and fetches nothing.

### 2.3 Remote config: `surveys` in `/array/<token>/config`, `/config.js` and `/flags?config=true`

`surveys` is the list of §2.1 when the project's `surveys_opt_in` is true and it has a running survey, else `false`.
When the running surveys can't be read, the request answers 503. The rest of the body is as before ([intake.md](intake.md)
§4, `hasFeatureFlags` as [flags.md](flags.md) says), and so is `Cache-Control: public, max-age=300`, as PostHog's: a
launch or a stop reaches browsers within five minutes. `surveys_opt_in` is null (off) for a new project and set by
`PATCH /api/projects/:id/`.

## 3. The surveys API: `/api/projects/:id/surveys/…` (also under `/api/environments/`)

Every route needs a session or a personal API key. Errors are PostHog's: 400 `{"type": "validation_error", "code",
"detail", "attr"}`, 404 `{"type": "invalid_request", "code": "not_found", "detail": "Not found.", "attr": null}`
for an id that is not a survey of this project (another project's included).

### 3.1 Routes

| Route | Answer |
|---|---|
| `GET /` | `{count, next, previous, results}`, newest first. `limit` (100, 1 to 1,000), `offset`; filters `archived`, `status` (`draft`: no start date; `running`: started, not ended; `complete`: ended), `type`, `search` (in the name or description, ignoring case), `ids` and `created_by` (comma-separated), `linked_flag_id` (set: none match) |
| `POST /` | 201, the survey (§3.2) |
| `GET /:id/` | The survey |
| `PATCH /:id/` (and `PUT`, read as `PATCH`) | The survey, changed (§3.4) |
| `DELETE /:id/` | 204; its rows in `survey_events` go first, 5,000 a transaction so intake keeps its turns, then the survey; it runs to its end if the client leaves |
| `POST /:id/launch/`, `POST /:id/stop/` | The survey (§3.4) |
| `GET /:id/stats/`, `GET /stats/` | §5.2 |
| `GET /:id/responses/` | §5.4 |
| `GET /responses_count/` | §5.5 |
| `GET /:id/archived-response-uuids/` | `[]`: single responses can't be archived yet |
| `GET /activity/`, `GET /:id/activity/` | `{"results": [], "next": null, "previous": null}`: Oxtrail keeps no activity log |
| `POST /:id/summarize_responses/`, `/:id/summary_headline/` | 404 "Oxtrail doesn't serve survey summaries yet." (PostHog's are LLM-backed, under `ee/`) |
| Other survey paths (`generate_translations`, `duplicate_to_projects`, `archive-response`, `question_labels`, `external_surveys`, …) | 404 naming what isn't served |

The MCP server's `survey-delete` sends `PATCH {"archived": true}`, as it does against PostHog.

### 3.2 The survey

PostHog's `SurveySerializer`, every key: `id, name, description, type, schedule, linked_flag, linked_flag_id,
linked_insight_id, targeting_flag, internal_targeting_flag, questions, conditions, appearance, created_at, created_by
(UserBasic), start_date, end_date, archived, responses_limit, feature_flag_keys, iteration_count,
iteration_frequency_days, repeat_until_stopped, iteration_start_dates, current_iteration, current_iteration_start_date,
response_sampling_start_date, response_sampling_interval_type ("week"), response_sampling_interval,
response_sampling_limit, response_sampling_daily_limits, enable_partial_responses, enable_iframe_embedding (false),
base_language ("en" unless set), translations, user_access_level ("editor"), form_content`. What Oxtrail doesn't store
is null (`feature_flag_keys` lists the four flag keys, each with a null value, as PostHog builds it). `schedule` is
`once` unless set. On create, `appearance` gets PostHog's defaults (`displayThankYouMessage: true`,
`thankYouMessageHeader: "Thank you for your feedback!"`) under what the request sets. Every question gets a UUID `id`
on save; a question sent back without one keeps the id of the one stored question with the same type and text
(PostHog's carry-over), so its answers stay with it.

### 3.3 What a request may set

PostHog's checks, with their messages:

- `name`: required on create, not blank, at most 400 characters, unique in the project. A clash → 400 `code: "unique"`,
  `attr: null`, "There is already a survey with this name. Use a different name, such as "<name> (2)"." (on rename:
  "…already another survey…"), as PostHog words it.
- `type`: required on create.
- `questions`: a list of objects, each with a non-empty string `question`; `choices` a list of non-empty strings;
  `descriptionContentType` `text` or `html`; `link` `https://…` or a valid `mailto:`; open-text `validation` rules
  `min_length`/`max_length` (positive whole numbers, min ≤ max) and `email`; two questions can't share an id.
- `schedule`: `once`, `recurring` or `always`; `seenSurveyWaitPeriodInDays` at least 1; dates in ISO 8601;
  `responses_limit` a whole number of at least 1; `archived` and `enable_partial_responses` booleans.
- `translations` and question `translations`: keys are BCP-47 codes (normalized to lower case with `-`), not
  `default`, `original` or `base`, not the base language, no two keys alike once normalized; a question's translated
  `choices` as many as its own. A new `base_language` can't be a language the survey is already translated into (400
  `attr: "base_language"`, `code: "translation_language_matches_base"`).
- `appearance.position` one of PostHog's ten; `surveyPopupDelaySeconds` not negative; question shuffling
  (`appearance.shuffleQuestions`) and branching can't be used together.

Oxtrail checks more, since a survey an SDK can't decode never shows and nothing says why:

- Survey `type` `popover`, `widget` or `api`; question `type` `open`, `link`, `rating`, `single_choice` or
  `multiple_choice`; a rating's `display` `number` (scale 2, 3, 5, 7 or 10) or `emoji` (scale 3 or 5); choice
  questions need choices; `optional`, `hasOpenChoice` and `shuffleOptions` booleans; `seenSurveyWaitPeriodInDays` a
  whole number (posthog-ios decodes an `Int`).
- Branching: `next_question`, `end`, `specific_question` with an `index` of one of the survey's questions, or
  `response_based` with `responseValues` mapping to a question index or `"end"`.
- `conditions`: `urlMatchType` and `deviceTypesMatchType` one of `regex`, `not_regex`, `exact`, `is_not`, `icontains`,
  `not_icontains`; `deviceTypes` a list of strings; `events.values` a list of events with names;
  `events.repeatedActivation` a boolean.
- HTML in question texts (`question`, `description`, `buttonText`, `lowerBoundLabel`, `upperBoundLabel`), appearance
  texts and translations is **refused** when PostHog's allow list would remove something from it (a tag, an attribute,
  a `javascript:` URL), where PostHog removes it and saves the rest.
- What needs what Oxtrail doesn't have is refused, naming it: `external_survey` and `enable_iframe_embedding` (hosted
  surveys), `linked_flag_id`, `targeting_flag_id`, `targeting_flag_filters`, `remove_targeting_flag` and
  `conditions.linkedFlagVariant` (feature flags), `conditions.actions` with values (Oxtrail has no actions),
  `linked_insight_id`, `schedule: "recurring"` and the `iteration_*` and `repeat_until_stopped` fields (repeating
  surveys), `response_sampling_*`. Null, `false` and 0 are accepted for each, as the MCP server sends them.
- The bounds of §7.

### 3.4 Launch, stop, archive and changes while running

- `launch/`: archived → 400 "Cannot launch an archived survey. Unarchive it first."; ended in the past → 400 "Cannot
  launch a survey with end_date in the past. Extend the end_date first."; already started → unchanged; else
  `start_date` = now. `stop/`: archived → 400 "Cannot stop an archived survey. Unarchive it first if needed."; already
  ended → unchanged; else `end_date` = now. `PATCH {"archived": true}` archives, which stops serving it. As PostHog's,
  nothing compares `start_date` with the clock: a survey with a future start date is served at once.
- A **running** survey keeps what the SDKs show: its `type`, `questions`, `conditions`, `schedule`,
  `enable_partial_responses`, `translations` and `base_language` can't change (400 naming the field, "A running
  survey's … can't change: stop it first."); its name, description, appearance, dates, archive flag and responses
  limit can. PostHog allows every change.
- A survey with responses keeps its questions (400 "This survey has responses, so its questions can't change…"):
  answers are kept by question id and index, which a change would reassign.
- At most 50 surveys run at once in a project and it keeps at most 1,000 (archived included); a create, change or
  launch past either → 400 naming the bound. Every write runs in one transaction, so the bounds and the unique name
  hold against concurrent requests.

## 4. Intake

- `survey shown` sets the person's `$survey_last_seen_date` to the event's timestamp (UTC, three fraction digits)
  unless the event's own `$set` names it, as PostHog's ingestion does. `$survey_responded/<id>` and
  `$survey_dismissed/<id>` arrive in the SDKs' `$set` and reach the person as any `$set` does.
- `survey shown`, `survey sent`, `survey dismissed` and `survey abandoned` whose `$survey_id` is the UUID of a survey of
  **the event's project** each get one row in `survey_events` (§6), written in the writer's transaction for the batch,
  in a savepoint, so a failed row never costs the event (the row is then lost; nothing fills it later). A repeated
  event uuid writes nothing twice: the writer drops the event, and the row's key is (project, event uuid). An event
  naming another project's survey, an unknown survey or no UUID gets no row. Events without a person profile get a
  row too.
- The row keeps the kind, timestamp, distinct id, `$survey_submission_id` (at most 200 bytes; the event uuid when
  absent), `$survey_iteration`, `$survey_completed` (sent), `$survey_partially_completed` (dismissed, abandoned) and
  the event's `$survey_response…` properties as given (strings, numbers, booleans, lists of strings or numbers; at most
  64 KiB, an answer past it left out). Answers are matched to questions when read (§5.3), with the survey's questions
  of that time, as PostHog matches them.
- **Responses limit**: after the rows of a batch that holds a `survey sent` for a running survey with a limit, one
  count of the survey's distinct sent submissions; at or past the limit, `end_date` = now and `responses_limit` =
  null, as PostHog's hourly task does. The survey stops within one batch of its limit, not within an hour.

## 5. Results

Every result reads `survey_events` through its index (§6), never `events`, and folds the rows in Rust as PostHog's
queries fold them. One request reads at most 100,000 survey events; more → 400 "This range holds more than 100000
survey events; ask for a shorter one with date_from and date_to." (`since` and `until` for responses).

### 5.1 Date ranges

`date_from`/`date_to` (`since`/`until` for responses): an ISO 8601 time, a calendar day, or relative (`-7d`, `-24h`,
`-1m`, `mStart`, …). A calendar day or a relative end other than hours ends with its day. Bad → 400 "Invalid date
format. Use an ISO 8601 timestamp with timezone (e.g. 2024-01-01T00:00:00Z) or a relative date such as -7d, -24h or
-1m."; `date_from` after `date_to` → 400. Days are UTC: Oxtrail's projects have no time zone (PostHog uses the
project's).

### 5.2 Stats: `GET /:id/stats/` and `GET /stats/`

- Response events are `survey sent`, and `survey dismissed`/`survey abandoned` with `$survey_partially_completed`.
  Of each submission only the latest response event counts (latest time, then uuid).
- `{"stats": {"survey shown", "survey dismissed", "survey sent"}, "rates", "survey_id", "start_date", "end_date"}`, each
  stat `{total_count, total_count_only_seen, unique_persons, unique_persons_only_seen, first_seen, last_seen}`.
  Dismissed unique persons leave out those who also responded; `…_only_seen` (shown) = shown − dismissed − sent, at
  least 0. Rates (`response_rate`, `dismissal_rate`, `unique_users_response_rate`, `unique_users_dismissal_rate`) are
  percentages rounded to two decimals, all 0 when nothing was shown.
- One survey: the range is clamped to its `start_date` (or creation) and `end_date` (or now), and the answer's
  `start_date`/`end_date` are the clamped range. `include_per_question_stats=true` adds §5.3.
- `GET /stats/`: the same over the project's surveys not archived, from `date_from` (default: the beginning) to
  `date_to` (default: now), without `survey_id` and dates; `{"stats": {}, "rates": <zeros>}` when there are none.
- A person is counted once over their distinct ids: a row's distinct id is resolved to its person **when read**, so
  merges since apply (PostHog counts the person written on the event).

### 5.3 Per question

`per_question_stats`: for each question that takes an answer (not `link`), `{question_id, question_index,
question_text, question_type, response_count, distribution, average}`. A submission's answer to a question is the
latest non-empty one among its response events, read from `$survey_response_<question id>`, else from the index key
(`$survey_response` for the first question, `$survey_response_<index>` after). Open questions: the count only.
Choices: a count per choice (a multiple choice counts each choice once a submission), translated choices counted as
their base choice, answers that are no choice under `"<other>"`. Ratings: a count per value and the average. The 200
most frequent answers are kept before they are matched to choices, as PostHog keeps them.

Where it differs from PostHog: a multiple choice gets its counts, where PostHog's API reads its list answers as `''`
and leaves its distribution empty (its Results tab counts them in the browser); `response_count` is every submission
that answered, where PostHog's sums the 200 answers it keeps.

### 5.4 Responses: `GET /:id/responses/`

One row per submission, newest first: `{uuid, distinct_id, session_id, submitted_at, outcome, answers: [{question_id,
question_index, question_text, question_type, answer}], extra: {device_type, browser, os, geoip_country_code,
geoip_country_name, geoip_city_name, current_url, iteration}}`, then `has_more`, `limit`, `offset`, `next`,
`previous`. `outcome` (Oxtrail's, the Results tab's term): `completed` when a `survey sent` of the submission didn't say
it was incomplete, else `dismissed` or `abandoned` by its latest event. `limit` 100 (1 to 500), `offset` at most
100,000; `question_id` keeps submissions that answered it and only that answer; `score_gte`/`score_lte` compare it
as a number and need `question_id` (else 400 "score_lte and score_gte require question_id to be specified").
`session_id` and `extra` come from each row's event, looked up by its key. `exclude_archived` changes nothing yet.

### 5.5 `GET /responses_count/`

`{"<survey id>": <submissions with a response>}` for the project's surveys not archived, or for the `survey_ids`
named (comma-separated, at most 1,000); surveys without one are left out. PostHog counts `survey sent` events.

## 6. Storage

| Table | Key | Index | Holds |
|---|---|---|---|
| `surveys` | `(project_id, id)` | unique `(project_id, name)`; `(project_id, created_at_ms)` | One survey; JSON fields as text |
| `survey_events` | `(project_id, uuid)` (the event's uuid) | `(project_id, survey_id, kind, timestamp_ms)` | One row per survey event (§4) |

`projects.surveys_opt_in` is the remote config switch (§2.3). Every statement names the project first. The plans, as
Turso 0.8.4's CLI gives them on a copy of a database with 4,500 survey events:

| Statement | Plan |
|---|---|
| One survey; a list page's surveys (50 keys a statement); responses limit of a survey; save; end at the limit; delete | `surveys` by its key |
| The list's filter columns, names, counts, running surveys | `surveys` by `(project_id)` of its key, sorted where ordered |
| Stats, per question, responses (one survey) | `survey_events` index range per kind (`project_id, survey_id, kind, timestamp_ms`); persons by `person_distinct_ids`' key |
| Global stats, responses count | `surveys` by project, then `survey_events` index range per survey and kind |
| Has responses; sent count; delete a survey's rows (5,000 a statement) | `survey_events` index on `(project_id, survey_id[, kind])`, then rows by rowid |
| A response's `extra` | `events` by its key, at most 500 rows a page |

## 7. Limits

| What | At most |
|---|---|
| Surveys a project keeps, archived included; running at once | 1,000; 50 |
| Name; description | 400; 10,000 characters |
| Questions; choices of a question | 50; 100 |
| A question's or appearance's text, a choice, a link, a URL or selector condition, a translated text | 5,000 characters |
| A question id | 100 characters |
| Languages of the survey's translations; of a question's | 50; 50 |
| `conditions.events.values`; `deviceTypes` | 50; 50 |
| A survey's name, description, questions, conditions, appearance and translations, as stored | 64 KiB |
| `responses_limit` | 100,000 |
| List `limit` | 1,000 |
| Responses `limit`; `offset` | 500; 100,000 |
| `responses_count` `survey_ids` | 1,000 |
| Survey events one result reads | 100,000 |
| Values of a per-question distribution (cut, not refused) | 200 |
| `/api/surveys/` body | 64 KiB (413) |
| `$survey_response…` kept per row; `$survey_submission_id` (cut, not refused) | 64 KiB; 200 bytes |
| Running surveys kept in memory, over all projects | 64 MiB |

Past a bound the request answers 400 naming the number and the bound; each is tested at its value and one past it in
`tests/surveys.rs`.

## 8. Not yet

Hosted surveys (`external_survey`, iframe embedding, the public page); targeting by person properties, linked flags and
variants (the flags a survey makes, `creation_context` `surveys` in [flags.md](flags.md), are not made yet); repeating
surveys (`recurring`, iterations); response sampling; actions as triggers; archiving single responses; AI summaries and
translations; templates; notifications on responses; the dashboard's survey screens.
