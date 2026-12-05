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
- The answer comes from memory: each project's running surveys are read by one statement on first use, written out on
  intake's blocking slots, and kept as one text until a survey of the project starts or stops being served (created,
  changed, launched, stopped, archived, deleted, or ended by its responses limit). `/api/surveys/` answers send that
  text without copying it; remote config copies it into its body. One build runs at a time per group of projects (16
  groups), and a build that raced a change isn't kept. At most 64 MiB is kept over all projects, counting 256 bytes a
  project besides its surveys; past it the least recently used projects are dropped.
- An `/api/surveys/` answer holds its bytes of a 64 MiB budget until it is sent; past it the request answers 503 with
  `Retry-After: 1`, which the SDKs meet by fetching on the next page or launch. The budget is the surveys' own, so
  clients that don't read their answers can't take intake's.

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
| `GET /` | `{results, count, next, previous}`, newest first; a page stops before the survey that would take its results past 8 MiB of JSON, and `next` continues from there. `limit` (100, 1 to 1,000), `offset`; filters `archived`, `status` (`draft`: no start date; `running`: started, not ended; `complete`: ended), `type`, `search` (in the name or description, ignoring case), `ids` and `created_by` (comma-separated), `linked_flag_id` (set: none match) |
| `POST /` | 201, the survey (§3.2) |
| `GET /:id/` | The survey |
| `PATCH /:id/` (and `PUT`, read as `PATCH`) | The survey, changed (§3.4) |
| `DELETE /:id/` | 204; its rows in `survey_events`, `survey_submissions` and `survey_archived_responses` go first, 5,000 a transaction so intake keeps its turns, then the survey; it runs to its end if the client leaves |
| `POST /:id/launch/`, `POST /:id/stop/` | The survey (§3.4) |
| `GET /:id/stats/`, `GET /stats/` | §5.2 |
| `GET /:id/responses/` | §5.4 |
| `GET /responses_count/` | §5.5 |
| `POST /:id/responses/:uuid/archive/`, `POST /:id/responses/:uuid/unarchive/` | §5.6 |
| `GET /:id/archived-response-uuids/` | The survey's archived response uuids, a list of strings (§5.6) |
| `GET /question_labels/` | §5.7 |
| `GET /activity/`, `GET /:id/activity/` | `{"results": [], "next": null, "previous": null}`: Oxtrail keeps no activity log |
| `POST /:id/summarize_responses/`, `/:id/summary_headline/` | 404 "Oxtrail doesn't serve survey summaries yet." (PostHog's are LLM-backed, under `ee/`) |
| Other survey paths (`generate_translations`, `duplicate_to_projects`, `external_surveys`, …) | 404 naming what isn't served |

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

A refusal of one question names it: `attr` is `questions.<index>` and the detail starts with "Question <index + 1>: ".
A refusal of a condition has `attr` `conditions.<field>` (`conditions.url`, `conditions.events`, …). A widget without
`appearance.widgetType` gets `tab`, as PostHog's form starts one, and `widgetLabel` "Feedback" when it has none.

Oxtrail checks more, since a survey an SDK can't decode never shows and nothing says why:

- Survey `type` `popover`, `widget` or `api`; question `type` `open`, `link`, `rating`, `single_choice` or
  `multiple_choice`; a rating's `display` `number` (scale 2, 3, 5, 7 or 10) or `emoji` (scale 3 or 5); choice
  questions need choices; `optional`, `hasOpenChoice` and `shuffleOptions` booleans; `seenSurveyWaitPeriodInDays` a
  whole number (posthog-ios decodes an `Int`).
- Branching: `next_question`, `end`, `specific_question` with an `index` of one of the survey's questions, or
  `response_based` with `responseValues` mapping to a question index or `"end"`.
- `conditions`: `urlMatchType` and `deviceTypesMatchType` one of `regex`, `not_regex`, `exact`, `is_not`, `icontains`,
  `not_icontains`; with `regex` or `not_regex`, `url` must compile as a regular expression, its lone braces read as
  JavaScript reads them (400 "url is not a regular expression the SDKs can match pages with: …"); `deviceTypes` a list
  of strings; `events.values` a list of events with names; `events.repeatedActivation` a boolean.
- Nothing stored may run or load anything on any posthog-js Oxtrail redirects to (1.81 onwards put texts in
  `innerHTML` and attributes): a choice and `appearance.placeholder` can't contain `"`; `submitButtonText` and
  `widgetLabel` are checked as HTML; `widgetType` is `button`, `tab` or `selector`; appearance colors (`…Color`,
  `…Background`) are CSS colors (`#rgb` to `#rrggbbaa`, a name, `rgb()`, `hsl()`, `hwb()`, `lab()`, `lch()`,
  `oklab()`, `oklch()`, `color()`, `var(--…)`); `fontFamily`, `maxWidth`, `zIndex`, `boxPadding`, `borderRadius`,
  `boxShadow` and `disabledButtonOpacity` are numbers or texts of at most 200 characters without `;{}<>`; no `style`
  or appearance text loads a resource (`url(`, `image(`, `image-set(`, `cross-fade(`, `element(`, `src(`, `@import`,
  `expression`, `\`), entities decoded first. URLs keep to ammonia's schemes (`tel:` and `sms:` among them) or are
  relative.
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
  launch past either → 400 naming the bound. The running surveys' names, questions, conditions, appearance and
  translations are at most 1 MiB together, as stored: a launch, or a change that grows a running survey, past it →
  400 "A project's running surveys are served in at most 1048576 bytes of …; with this one they would take <n>. Stop a
  survey or shorten this one." Every SDK downloads them all. Every write runs in one transaction, so the bounds and the unique name
  hold against concurrent requests.

## 4. Intake

- `survey shown` sets `$survey_last_seen_date` to the event's timestamp (UTC, three fraction digits) in the event's own
  `$set`, which is stored with it, and on the person, unless that `$set` names it, as PostHog's ingestion does
  (PostHog writes the timestamp the client sent; Oxtrail the one it corrected for clock skew). Events without a person
  profile keep no `$set`, as before. `$survey_responded/<id>` and
  `$survey_dismissed/<id>` arrive in the SDKs' `$set` and reach the person as any `$set` does.
- `survey shown`, `survey sent`, `survey dismissed` and `survey abandoned` whose `$survey_id` is the UUID of a survey of
  **the event's project**, written as PostHog writes one (lower case, with hyphens), each get one row in `survey_events` (§6), written in the writer's transaction for the batch,
  in a savepoint, so a failed row never costs the event (the row is then lost; nothing fills it later). A repeated
  event uuid writes nothing twice: the writer drops the event, and the row's key is (project, event uuid). An event
  naming another project's survey, an unknown survey or no UUID gets no row. Events without a person profile get a
  row too.
- The row keeps the kind, timestamp, distinct id, `$survey_submission_id` (the event uuid when absent; one longer than
  200 bytes keeps a cut prefix, `…` and its SHA-256, so two long ids stay apart), `$survey_iteration`,
  `$survey_completed` (sent), `$survey_partially_completed` (dismissed, abandoned) and the answers a question of the
  survey can read: `$survey_response`, `$survey_response_<index>` and `$survey_response_<question id>` of its
  questions, each a non-empty text, a number, or a list of at most 100 texts or numbers (booleans, objects and other
  items are left out, as no question reads them); at most 16 KiB of them, an answer past it left out. Answers are
  matched to questions when read (§5.3), with the survey's questions of that time, as PostHog matches them.
- Each submission with a response also keeps one row in `survey_submissions`: its latest response's time and uuid, and
  whether a `survey sent` came. The results and `responses_count` read it instead of the events.
- **Responses limit**: the survey counts its sent submissions as they arrive (`surveys.submissions`, each submission
  once); when a batch takes it to or past its limit, `end_date` = now and `responses_limit` = null, as PostHog's hourly
  task does. The survey stops within one batch of its limit, not within an hour, and nothing is counted again.

## 5. Results

Every result reads `survey_events` through its index (§6), never `events`. Shown and dismissed events are counted in
SQL, without a bound; response events are read and folded in Rust as PostHog's queries fold them. One request reads
at most 100,000 response events (→ 400 "This range holds more than 100000 survey responses; ask for a shorter one
with date_from and date_to.") holding at most 64 MiB, counting their distinct ids, submission ids and answers and 256
bytes a row (→ 400 "This range's survey responses hold more than 64 MiB, the most one request reads; ask for a
shorter one with date_from and date_to."). Both are counted before a row is read; `since` and `until` for
responses. A result request waits for one of the heavy-read turns queries take, and answers 429 as a query does when
none comes free.

### 5.1 Date ranges

`date_from`/`date_to` (`since`/`until` for responses): an ISO 8601 time, a calendar day, or relative (`-7d`, `-24h`,
`-1m`, `mStart`, …). A calendar day or a relative end other than hours ends with its day. Bad → 400 "Invalid date
format. Use an ISO 8601 timestamp with timezone (e.g. 2024-01-01T00:00:00Z) or a relative date such as -7d, -24h or
-1m."; `date_from` after `date_to` → 400. Days are UTC: Oxtrail's projects have no time zone (PostHog uses the
project's).

### 5.2 Stats: `GET /:id/stats/` and `GET /stats/`

- Response events are `survey sent`, and `survey dismissed`/`survey abandoned` with `$survey_partially_completed`.
  Of each submission only the latest response event counts (latest time, then uuid).
- `exclude_archived=true` leaves out the archived uuids (§5.6) from every count of one survey, and a submission whose
  latest response is archived, as PostHog's.
- `{"stats": {"survey shown", "survey dismissed", "survey sent"}, "rates", "survey_id", "start_date", "end_date"}`, each
  stat `{total_count, total_count_only_seen, unique_persons, unique_persons_only_seen, first_seen, last_seen}`.
  Dismissed unique persons leave out those who dismissed without answering and also responded; `…_only_seen` (shown)
  = shown − dismissed − sent, at least 0. Rates (`response_rate`, `dismissal_rate`, `unique_users_response_rate`,
  `unique_users_dismissal_rate`) are percentages rounded to two decimals half to even, as Python's `round`, all 0
  when nothing was shown.
- One survey: the range starts at the later of `date_from` and its `start_date` (or creation), and ends at the earlier
  of `date_to` and its `end_date`, unbounded when it has neither, as PostHog's; the answer's `start_date`/`end_date`
  are that range, now for an unbounded end. `include_per_question_stats=true` adds §5.3.
- `GET /stats/`: the same over the project's surveys not archived, unbounded unless `date_from` or `date_to` is given,
  without `survey_id` and dates; `{"stats": {}, "rates": <zeros>}` when there are none.
- A person is counted once over their distinct ids: a row's distinct id is resolved to its person **when read**, so
  merges since apply (PostHog counts the person written on the event).

### 5.3 Per question

`per_question_stats`: for each question, link questions included, `{question_id, question_index, question_text,
question_type, response_count, distribution, average}`, over `date_from` (else the survey's start or creation) to
`date_to` (else its end, else now), not clamped and with archived responses, as PostHog's. A submission's answer to a
question is its latest one that isn't null among its response events, read from `$survey_response_<question id>`,
else from the index key (`$survey_response` for the first question, `$survey_response_<index>` after); a blank one is
then left out. Open questions: the count only. Choices: a count per choice (a multiple choice counts each choice once
a submission), translated choices counted as their base choice, answers that are no choice under `"<other>"`.
Ratings: a count per value and the average. The 200 most frequent answers are kept before they are matched to
choices, and `response_count` is the sum of their counts, as PostHog's.

Where it differs from PostHog: a multiple choice gets its counts and `response_count` is the submissions that
answered it, where PostHog's API reads its list answers as `''` and leaves its distribution empty (its Results tab
counts them in the browser).

### 5.4 Responses: `GET /:id/responses/`

One row per submission, newest first: `{uuid, distinct_id, person, session_id, submitted_at, outcome, answers:
[{question_id, question_index, question_text, question_type, answer}], extra: {device_type, browser, os,
geoip_country_code, geoip_country_name, geoip_city_name, current_url, iteration}}`, then `has_more`, `limit`, `offset`,
`next`, `previous`. `person` is `{id, name}` of the person the distinct id belongs to now, named as the persons API
names one (`email`, `name` or `username`, else the row's distinct id), or null; PostHog's row has no person. The
range is `since` (else the survey's start or creation) to `until` (else its end, else now), as PostHog's; an answer
is kept unless null or `""`. A page stops before the row that would take its results past 8 MiB of JSON (`has_more`
and `next` then continue from it), and each `extra` property is cut at 1,024 characters. `outcome` (Oxtrail's, the Results tab's term): `completed` when a `survey sent` of the submission didn't say
it was incomplete, else `dismissed` or `abandoned` by its latest event. `limit` 100 (1 to 500), `offset` at most
100,000; `question_id` keeps submissions that answered it and only that answer; `score_gte`/`score_lte` compare it
as a number and need `question_id` (else 400 "score_lte and score_gte require question_id to be specified").
`session_id` and `extra` come from each row's event, looked up by its key. `exclude_archived=true` leaves out a
submission whose latest response is archived.

### 5.5 `GET /responses_count/`

`{"<survey id>": <submissions>}`, as PostHog's: the submissions whose latest response came since the project's first
launch (the earliest `start_date` of its surveys, archived ones included), of every survey or of the `survey_ids`
named (comma-separated, at most 1,000); `{}` when no survey ever started, and surveys without one are left out.
`exclude_archived=true` leaves out a submission whose latest response is archived. Read from `survey_submissions`.

### 5.6 Archived responses

`POST /:id/responses/:uuid/archive/` archives a response for the survey's results, `…/unarchive/` brings it back;
both answer 200 with the body `200`, as PostHog's. A uuid that isn't one → 400 `{"detail": "Invalid UUID format"}`;
any other uuid is taken, as PostHog takes it, and archiving twice or unarchiving what isn't archived changes nothing.
A survey keeps at most 100,000 archived responses (→ 400 "A survey keeps at most 100000 archived responses: unarchive
one first."). `GET /:id/archived-response-uuids/` lists them. Results leave them out only when asked
(`exclude_archived`, §5.2, §5.4, §5.5). Deleting the survey deletes them.

### 5.7 Question labels: `GET /question_labels/`

`{"labels": [{question_id, question_text, question_index, survey_id, survey_name}]}`, one for each question with an id
of the project's surveys, oldest survey first, so a picker can name the `$survey_response_<question id>` properties.
PostHog's answers every question's text whole; Oxtrail cuts one past 200 bytes there and marks the cut with `…`, so
the answer stays under about 20 MB at 1,000 surveys of 50 questions.

## 6. Storage

| Table | Key | Index | Holds |
|---|---|---|---|
| `surveys` | `(project_id, id)` | unique `(project_id, name)`; `(project_id, created_at_ms)` | One survey; JSON fields as text |
| `survey_events` | `(project_id, uuid)` (the event's uuid) | `(project_id, survey_id, kind, timestamp_ms)` | One row per survey event (§4) |
| `survey_submissions` | `(project_id, survey_id, submission)` | | A submission's latest response (`latest_ms`, `latest_uuid`) and whether it was sent (§4) |
| `survey_archived_responses` | `(project_id, survey_id, response_uuid)` | | An archived response (§5.6) |

`surveys.submissions` counts the survey's sent submissions for its responses limit. The migration that adds them
fills `survey_submissions` from one scan of the stored `survey_events`, then the counts by the submissions' key: about
2 s for 117,000 survey events that hold 640 MB of answers.

`projects.surveys_opt_in` is the remote config switch (§2.3). Every statement names the project first. The plans, as
Turso 0.8.4's CLI gives them on a copy of a database with 4,500 survey events:

| Statement | Plan |
|---|---|
| One survey; a list page's surveys (10 keys a statement); the writer's read of a survey; its count; save; end at the limit; delete | `surveys` by its key |
| The list's filter columns, names, counts, running surveys, the running surveys' bytes, question labels | `surveys` by an index that leads with `project_id`, sorted where ordered |
| Stats, per question, responses (one survey) | `survey_events` index range per kind (`project_id, survey_id, kind, timestamp_ms`); persons by `person_distinct_ids`' key; archived uuids by their key |
| Global stats | `surveys` by project, then `survey_events` index range per survey and kind |
| Responses count | `survey_submissions` by project; archived uuids by their key |
| A submission's latest response; marking it sent | `survey_submissions` by its key |
| Archive, unarchive, the archived list and count | `survey_archived_responses` by its key |
| Has responses; delete a survey's rows (5,000 a statement, each of the three tables) | the table's index on `(project_id, survey_id[, kind])`, then rows by rowid |
| A response's `extra`; its person's name | `events` by its key; `people` by its key; 100 rows a statement |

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
| Response events one result reads; their bytes, 256 a row besides their texts | 100,000; 64 MiB |
| A list or responses page's results as JSON (`next` continues) | 8 MiB |
| A response's `extra` property (cut, not refused) | 1,024 characters |
| Values of a per-question distribution (cut, not refused) | 200 |
| Archived responses a survey keeps | 100,000 |
| A question's text in `question_labels/` (cut, marked `…`) | 200 bytes |
| Appearance CSS fields (`fontFamily`, `maxWidth`, …) | 200 characters |
| A project's running surveys' names, questions, conditions, appearance and translations, as stored | 1 MiB |
| `/api/surveys/` body | 64 KiB (413) |
| `/api/surveys/` answers not yet sent, over all projects | 64 MiB (503) |
| Answers kept per row; items of a list answer; `$survey_submission_id` (cut and hashed, not refused) | 16 KiB; 100; 200 bytes |
| Running surveys kept in memory, over all projects, 256 bytes a project besides its surveys | 64 MiB, the least recently used dropped |

Past a bound the request answers 400 naming the number and the bound, unless its row says it cuts, drops or answers
otherwise; each is tested at its value and one past it, in `tests/surveys.rs` or the unit tests of `src/surveys/`.

## 8. Not yet

Hosted surveys (`external_survey`, iframe embedding, the public page); targeting by person properties, linked flags and
variants (the flags a survey makes, `creation_context` `surveys` in [flags.md](flags.md), are not made yet); repeating
surveys (`recurring`, iterations); response sampling; actions as triggers; AI summaries and
translations; templates; notifications on responses; the dashboard's survey screens.
