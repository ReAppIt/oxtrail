# Oxtrail

A self-hosted backend for PostHog's official SDKs: product and web analytics,
error tracking and logs in one Rust binary, on an embedded
[Turso](https://github.com/tursodatabase/turso) database.

Point `posthog-js`, `posthog-flutter`, `posthog-ios`, `posthog-android`,
PostHog's MCP server or Convex's PostHog log streams at Oxtrail's address,
and they work unchanged.

> **Status:** early development. Events, persons, groups, trends, funnels, retention, lifecycle,
> stickiness, dashboards, annotations, web analytics, error issues (with source maps and dSYMs uploaded by PostHog's
> CLI), logs and web session replay work, in the dashboard and through PostHog's API. Feature flags and surveys are
> served to every SDK and managed in the dashboard and through PostHog's API and MCP tools.
> Mobile replays are checked on devices in CI: Android, Flutter and React Native on an emulator, iOS on a simulator.

Oxtrail is not affiliated with PostHog. It implements the API that PostHog's
open-source SDKs speak; "PostHog" is a trademark of PostHog Inc.

## Deploy

[`compose.yaml`](compose.yaml) is the whole deployment: one service, its
database in the `oxtrail-data` volume, and a healthcheck.

- **Coolify:** create a Docker Compose resource from it. The domain Coolify
  assigns to `SERVICE_URL_OXTRAIL_8000` reaches Oxtrail.
- **Dokploy:** create a Compose service from it and add a domain for the
  `oxtrail` service on port 8000.
- **A plain server:** `docker compose up -d`, with your HTTPS proxy in front of
  port 8000.

Sign up right after the first deploy: until someone does, whoever reaches the address first
creates the admin account and owns every project the instance will hold. Leave
`OXTRAIL_ALLOW_REGISTRATION` off on a public address: `true` lets anyone who reaches it sign up,
and every account sees every project, its events, persons, recordings, logs and errors, and its
token. Invite people instead (Account → Team).

Behind Coolify's or Dokploy's proxy nothing else needs setting:

- **HTTPS.** The session cookie is `Secure` (and named `__Host-oxtrail_session`) and the
  dashboard sends HSTS whenever the browser reached Oxtrail by a name other than `localhost`,
  `127.0.0.1` or `[::1]`, whatever headers the proxy sends. Serving browsers over plain HTTP at
  another name, such as `http://192.168.1.10:8000` on a LAN, needs `OXTRAIL_HTTPS=false`.
- **Client addresses.** Sign-in limits and the `ip` stored on events use the address the proxy
  appended to `X-Forwarded-For`, trusted only when the request comes from this machine or a private
  network; whatever a client writes there itself is ignored. With another proxy in front of
  Coolify's or Dokploy's (Cloudflare, say), set `OXTRAIL_TRUSTED_PROXIES=2`; with Oxtrail reachable
  from a private network without a proxy, set `0`.

Project commands need the server stopped, since the database file takes one
process at a time:

```bash
docker compose stop oxtrail
docker compose run --rm oxtrail project create "My app"
docker compose start oxtrail
```

## Operations

- **Upgrades.** A new image applies its migrations at start, before it listens. The first start
  with `0015_read_indexes` builds new indexes on events and logs, about 90 s and a 2.5 GiB memory
  peak for 4 million events and 1.7 million log lines, during which the health check fails and
  intake is refused. The first start with `0016_web_tables` serves at once, then fills the web
  analytics tables from the stored events, about 47,000 events a second (4 million in 84 s, under
  170 MB of memory), a few thousand events at a time between the writer's other work. Until that is
  done, web analytics says it is being rebuilt; everything else, intake included, works as usual. A
  fill that fails is tried again every minute, and events stored without their web rows start one.
- **Retention.** Each project's Settings say how long logs (14 days unless
  changed) and session recordings (30 days unless changed) are kept, with
  PostHog's settings. Every hour, starting a minute after Oxtrail starts, the
  writer deletes what is past that, in small batches between event batches.
  Events, persons and error issues are kept until deleted, as self-hosted
  PostHog keeps events.
- **Disk space.** Deleting doesn't shrink the database file. Turso 0.8.4 keeps
  the freed pages inside the file and fills them before the file grows again,
  so once retention deletes about as much as comes in, the file stops growing.
  In a test, deleting 150,000 of 200,000 log rows left a 95 MiB file at 95 MiB,
  and the next 100,000 rows fit in it without growing it. Giving the space
  back to the disk takes a compacted copy (`VACUUM INTO`), which Oxtrail
  doesn't make yet; Turso's in-place `VACUUM` and `auto_vacuum` are still
  experimental and off.
- **Limits.** Intake takes what PostHog's capture takes: 20 MiB per request on
  the wire and 100 MiB decoded for `/e/` and `/batch/`, 10 and 50 MiB for
  Capture V1, 25 and 100 MiB for recordings, 2 MiB for logs (and at most 32 MiB
  of rows built from them, where PostHog allows 256), 1 MiB per event,
  measured as sent, before GeoIP adds to it; past them it answers 413, as PostHog
  does. A person's or a group's properties stop at 640 KiB (the change isn't
  applied and the event is kept), and each recording block keeps its first
  1,000 distinct console lines, each cut to 16 KiB, for console filters. The token
  and its project are checked before any event is read. 2 to 4 requests (the
  cores) decode at once; up to 256 MiB of events, logs and recordings wait to
  be written, and past that intake answers 503, which the SDKs retry. The
  spool on disk holds the same, so it stays about that size. Every limit, and
  where it comes from, is in [docs/compat](docs/compat/intake.md#8-limits).
  Outside intake, a `regex` or `not_regex` filter's pattern can be at most 1 KiB, and one
  request's patterns 4 KiB together, since the database compiles each again for every row it
  tests; PostHog has no such cap
  ([docs/compat](docs/compat/query.md#4-property-filters)).
- **Source maps and dSYMs.** PostHog's CLI uploads them (below); each set is a file under
  `OXTRAIL_DATA_DIR/symbol_sets/`, at most 100 MiB as PostHog takes, and all of them together,
  with the dSYMs' indexes, at most 10 GiB unless `OXTRAIL_SYMBOL_SETS_MAX_GB` says otherwise
  (past it, uploads are refused). They stay until deleted in the project's Settings. Resolving
  errors against them parses one map at a time (at most 64 MiB decompressed) and keeps 128 MiB of
  parsed maps in memory ([docs/compat/errors.md](docs/compat/errors.md#6-resolving-javascript-frames));
  a dSYM is indexed once, at upload, on one thread (at most 512 MiB decompressed, 1.5 GiB
  extracted to disk while it runs, a 256 MiB index), and errors read the index from disk
  ([docs/compat/errors.md](docs/compat/errors.md#dsym-limits)).
- **Request memory.** Intake requests share 256 MiB for their bodies and what they decode to; past
  that, intake answers 503, which the SDKs retry. Sign-in runs Argon2 (19 MiB each) for 2 to 4
  requests at once, lets 32 more wait and answers 503 to the rest. The allocator keeps the memory
  it frees for reuse, so the process's memory stays near its recent peak.
- **Headers.** The dashboard and its API send a Content-Security-Policy (scripts and frames only
  from Oxtrail; images, fonts and styles from Oxtrail, `data:` or HTTPS, so a recording's
  plain-HTTP files and frames don't load in the player), `X-Frame-Options: DENY`,
  `X-Content-Type-Options: nosniff` and `Referrer-Policy: same-origin`. What the SDKs call gets
  none of them.
- **Database writes.** One task writes events, logs and recordings, in
  transactions of at most 1,000 rows; sign-in, dashboard edits and the other
  writes wait their turn between those transactions instead of failing.
- **Event and property definitions.** The same task notes each event's name, its properties and
  their types as it stores the event, and writes only what it hasn't written lately. A database
  from before Oxtrail kept them gets them from its stored events once, a few thousand events at a
  time between new ones, carrying on after a restart where it stopped.
- **Geolocation.** With `OXTRAIL_GEOIP_DB` set to a MaxMind-format `.mmdb` file, events get
  PostHog's `$geoip_*` properties (country, region, city, time zone, coordinates) and persons
  their `$geoip_*` and `$initial_geoip_*` ones, looked up from the event's `$ip` or else the
  address the request came from (behind `OXTRAIL_TRUSTED_PROXIES`); events with
  `$geoip_disable` and private or loopback addresses are left alone. Oxtrail bundles and
  downloads no database: it reads MaxMind GeoLite City or Country (a free MaxMind account and
  licence key, `geoipupdate`; attribution: "This product includes GeoLite Data created by
  MaxMind"), MaxMind's paid GeoIP City or Country, or DB-IP's IP to City Lite or Country Lite
  (CC BY 4.0, a monthly download, no account; attribution: "IP Geolocation by DB-IP", linked to
  db-ip.com). The dashboard shows GeoLite's and DB-IP's attribution under the countries and on
  located persons, as their licences ask; the terms are the operator's to accept. Oxtrail reads
  the file again within an hour of it changing; a missing or unreadable file turns lookups off
  with a warning in the log. With Docker, put the file in the data volume or mount it, and set
  `OXTRAIL_GEOIP_DB` to its path in the container. Events stored before keep no location.

## Run from source

```bash
vp install && vp run build             # the UI, which the binary embeds (optional)
cargo run -- project create "My app"   # prints the project's phc_ token
cargo run                              # serves on port 8000
```

The TypeScript side was set up with [Better-T-Stack](https://better-t-stack.dev)
and runs on [Vite+](https://viteplus.dev), which brings the Node.js and pnpm
versions `package.json` pins:

| Path | What | Built to |
| --- | --- | --- |
| `apps/app` | The dashboard: React, TanStack Router, Tailwind, shadcn/ui | `apps/app/dist`, embedded in the binary |
| `apps/web` | The landing page: TanStack Start, every page rendered to static HTML at build time | `apps/web/dist/client`, static files for any web host |
| `packages/ui` | Components and theme both share | |

Without `vp run build`, the binary serves a page saying the dashboard wasn't
built. `vp run dev` serves the dashboard alone on port 3001 and `vp run dev:web`
the landing on port 3002.

Project commands need the server stopped: the database file takes one process
at a time.

| Variable | Default | Meaning |
| --- | --- | --- |
| `OXTRAIL_LISTEN` | `0.0.0.0:8000` | Address to listen on |
| `OXTRAIL_DATA_DIR` | `data` | Directory of the database file, the spool of accepted events not yet stored, and uploaded source maps and dSYMs |
| `OXTRAIL_ALLOW_REGISTRATION` | `false` | `true`: anyone may sign up, not only the first user, and sees every project |
| `OXTRAIL_HTTPS` | `auto` | `auto`: browsers use HTTPS unless they reach Oxtrail at `localhost`, `127.0.0.1` or `[::1]`; `true` or `false` to say so |
| `OXTRAIL_TRUSTED_PROXIES` | `auto` | How many proxies append to `X-Forwarded-For`; `auto`: one when the peer is on this machine or a private network, none otherwise |
| `OXTRAIL_SYMBOL_SETS_MAX_GB` | `10` | GiB that uploaded source maps and dSYMs, with the dSYMs' indexes, may take on disk, all projects together |
| `OXTRAIL_GEOIP_DB` | unset | A MaxMind-format `.mmdb` file (GeoLite, GeoIP or DB-IP Lite, City or Country) events get their location from; none when unset |
| `OXTRAIL_CONCURRENT_QUERIES` | half the cores, at most one per GiB of memory | Insight queries (trends, funnels, retention, lifecycle, stickiness, web analytics, web vitals) that run at once; the rest wait in order up to 30 s, then answer 429. Keep it at most half the cores, or lists wait behind them |
| `RUST_LOG` | `info` | Log filter |

Set the SDK's host to Oxtrail's address and its API key to the project token.

To see errors from a minified production build at their original file, line and function,
upload the build's source maps with PostHog's CLI, unchanged, after each build (or let
`@posthog/rollup-plugin` or `@posthog/webpack-plugin` run it):

```bash
POSTHOG_CLI_HOST=https://oxtrail.example.com POSTHOG_CLI_PROJECT_ID=<the project's number> \
  POSTHOG_CLI_API_KEY=phx_... npx @posthog/cli sourcemap process --directory dist
```

The project's number is in its Settings, a personal API key under Account → API keys. Build with
source maps (Vite: `build.sourcemap`, `"hidden"` keeps them off the site), and serve the files the
CLI rewrote: it injects each chunk's id, which posthog-js sends with the error.

For an Apple app's errors (posthog-ios, sentry-cocoa) at their Swift function, file and line,
upload each build's dSYMs the same way, before the build's errors arrive:

```bash
POSTHOG_CLI_HOST=https://oxtrail.example.com POSTHOG_CLI_PROJECT_ID=<the project's number> \
  POSTHOG_CLI_API_KEY=phx_... npx @posthog/cli dsym upload --directory <folder of .dSYM bundles>
```

Xcode writes them with the archive (`DEBUG_INFORMATION_FORMAT = dwarf-with-dsym`); for a SwiftPM
binary, `xcrun dsymutil <binary> -o <binary>.dSYM` makes one
([docs/compat/errors.md](docs/compat/errors.md#7-resolving-apple-frames)).

## Sign-in

The first person to sign up in the dashboard becomes its admin, so sign up as
soon as a new Oxtrail is reachable. After that, sign-up is closed unless
`OXTRAIL_ALLOW_REGISTRATION=true`: an admin invites people under Account →
Team, which gives a link that works once, for 7 days, for that email only.
Personal API keys (`phx_…`, under Account → API keys) sign API requests in as
their user with `Authorization: Bearer`, as PostHog's do. Passwords need 12 to 128 characters and are
stored as Argon2id hashes. A session lasts 30 days without use, and 90 days at
most.

Guessing is limited as PostHog limits it: 30 failed sign-ins within 10 minutes lock the client
address out for 10 minutes (403, "Too many failed login attempts"). Accounts aren't locked, as
PostHog doesn't lock them: anyone who knows an email could keep its owner out. An address gets 10
sign-up attempts an hour, invitations included, and a user 5 password changes a minute (429, with
`Retry-After`).

When someone leaves or a password leaks: an admin removes the person under Account → Team, which
ends their sessions and deletes their personal API keys at once (the last admin can't be removed);
anyone changes their own password under Account → Password, which signs their other browsers
out (their API keys keep working); an admin resets a project's token in its Settings, and the
old token stops working at once, in the SDKs and the Sentry DSN alike.

## What the SDKs can call

| Route | For |
| --- | --- |
| `/e/`, `/i/v0/e/`, `/batch/`, `/capture/`, `/track/`, `/engage/` | Events from posthog-js and older SDKs |
| `/i/v1/analytics/events` | Events from posthog-node 6, posthog-android 4 and posthog-ios 4 |
| `/api/<number>/envelope/`, `/api/<number>/store/` | Errors from Sentry's SDKs, by DSN (other Sentry data is accepted and dropped) |
| `/i/v1/logs`, `/v1/logs` | Logs over OTLP (protobuf or JSON): posthog-js and the native SDKs' `captureLog`, Convex's log stream, OpenTelemetry exporters |
| `/s/` | Session recordings from posthog-js and the mobile SDKs |
| `/flags/`, `/decide/` | Feature flags, evaluated as PostHog evaluates them ([docs/compat/flags.md](docs/compat/flags.md)) |
| `/flags/definitions`, `/api/feature_flag/local_evaluation/` | Flag definitions for server SDKs that evaluate locally, with a personal API key ([docs/compat/flags.md](docs/compat/flags.md#4-local-evaluation-and-remote-config)) |
| `/array/<token>/config`, `/config.js` | Remote config: session recording, web vitals and running surveys as the project sets them, and whether the project has flags |
| `/api/surveys/` | The project's running surveys, by token ([docs/compat/surveys.md](docs/compat/surveys.md)) |
| `/static/…` | posthog-js's lazy-loaded scripts: redirected to the same files on npm (jsDelivr), not hosted |
| `/_health` | `ok` while the database is reachable; 503 when it isn't, or when no database connection comes free within 1 s |
| Any other `GET` page | The UI |

[`docs/compat/intake.md`](docs/compat/intake.md) is the exact contract, taken
from PostHog's own capture and flags services. Persons (`$identify`, aliases,
`$set`, merges) follow PostHog's ingestion rules, written down in
[`docs/compat/persons.md`](docs/compat/persons.md), and so do groups (`$groups`,
`$groupidentify`; [`docs/compat/groups.md`](docs/compat/groups.md)). `$exception` events and
Sentry errors are grouped into issues as PostHog groups them
([`docs/compat/errors.md`](docs/compat/errors.md)), and logs are kept as PostHog's
logs intake keeps them ([`docs/compat/logs.md`](docs/compat/logs.md)); the Logs tab
tails them live, polling with PostHog's `liveLogsCheckpoint`.
Recordings are summed per session as PostHog's replay ingestion sums them
([`docs/compat/replay.md`](docs/compat/replay.md)).

## Dashboard API

The dashboard reads Oxtrail through these, in PostHog's shapes (lists are
`{ "results": [...], "next": <url or null> }`). All but sign-up and sign-in
need a session.

| Route | For |
| --- | --- |
| `GET /api/auth/state` | Who is signed in, whether anyone has signed up yet |
| `POST /api/signup`, `POST /api/login`, `POST /api/logout` | Sign-up, sign-in, sign-out |
| `GET /api/users/@me/`, `GET /api/users/` | The signed-in user; everyone who can sign in |
| `PATCH /api/users/@me/` | Your password, with `current_password` and `password`; your other sessions end |
| `DELETE /api/organizations/:id/members/:user_uuid/` | Remove someone, with their sessions and keys (admins) |
| `GET`, `POST /api/invites/`, `DELETE /api/invites/:id/` | Invitations (admins) |
| `GET`, `POST /api/personal_api_keys/`, `DELETE .../:id/`, `GET .../@current` | Your personal API keys; the one signing this request |
| `GET /api/organizations/`, `.../:id/`, `.../:id/projects/`, `GET`, `PATCH .../:id/projects/:id/` | The instance's one organization and its projects |
| `GET`, `POST /api/projects/`, `GET`, `PATCH .../:id/` | List, create and change projects (name, session replay, retention, web vitals) |
| `PATCH /api/projects/:id/reset_token/` | A new project token; the old one stops at once (admins) |
| `GET /api/geoip/` | The `OXTRAIL_GEOIP_DB` database in use: its type, build time and description, or `null` |
| `GET /api/projects/:id/events/` | Events, newest first; `event`, `distinct_id`, `person_id`, `after`, `before` and `properties` filters |
| `GET /api/projects/:id/persons/`, `.../persons/:id/` | Persons, newest first, with `search` |
| `GET .../groups_types/`, `PATCH .../groups_types/update_metadata/`, `DELETE .../groups_types/:index/` | Group types and their names ([docs/compat/groups.md](docs/compat/groups.md)) |
| `GET`, `POST .../groups/`, `GET .../groups/find/`, `POST .../update_property/`, `.../delete_property/`, `GET .../property_values/` | Groups and their properties, likewise |
| `GET`, `POST .../event_definitions/`, `GET .../by_name/?name=`, `GET`, `PATCH .../event_definitions/:id/` | Event names seen or defined ahead, with descriptions, tags, verified and hidden ([docs/compat/definitions.md](docs/compat/definitions.md)) |
| `GET .../property_definitions/`, `GET`, `PATCH .../property_definitions/:id/` | Event, person and group properties and their types, likewise |
| `POST .../mcp_tools/read_taxonomy/` | What PostHog's MCP tool `read-data-schema` reads: events, properties and their values |
| `.../insights/`, `.../dashboards/` and their items | Saved insights and dashboards ([docs/compat/insights.md](docs/compat/insights.md)) |
| `.../error_tracking/query/issues/`, `.../issue/`, `.../issue_events/` | Error issues, filtered and ordered as PostHog's MCP tools ask ([docs/compat/errors.md](docs/compat/errors.md#4-the-api-apiprojectsiderror_tracking-also-under-apienvironments)) |
| `.../error_tracking/issues/`, `exists/`, `values/`, `bulk/`, `.../issues/:id/` and its `assign/`, `merge/`, `split/` | Managing issues: status, resolving until the next release, assignees, merging and splitting ([docs/compat/errors.md](docs/compat/errors.md#2-issues)) |
| `.../error_tracking/fingerprints/`, `fingerprints/:id/`, `fingerprints/resolve/` | The fingerprints that group exceptions into issues |
| `.../error_tracking/releases/`, `.../symbol_sets/` and their uploads, `.../stack_frames/batch_get/` | Releases and source maps as PostHog's CLI uploads them, and resolved frames' source ([docs/compat/errors.md](docs/compat/errors.md#5-releases-and-symbol-sets-apiprojectsiderror_tracking)) |
| `.../logs/query/`, `count/`, `count-ranges/`, `sparkline/`, `attributes/`, `values/`, `has_logs/` | Logs ([docs/compat/logs.md](docs/compat/logs.md)) |
| `.../session_recordings/`, `.../:id/`, `snapshots/`, `console_logs/`, `bulk_delete/` | Session recordings, filtered by their session's events, persons and console logs ([docs/compat/replay.md](docs/compat/replay.md)) |
| `.../feature_flags/` and its actions, `bulk_keys/`, `bulk_delete/`, `bulk_update_tags/` | Feature flags ([docs/compat/flags.md](docs/compat/flags.md)) |
| `.../feature_flags/evaluation_reasons/`, `my_flags/`, `.../:id/test_evaluation/` | Why a flag answers what it does for someone ([docs/compat/flags.md](docs/compat/flags.md#32-evaluating-flags)) |
| `.../feature_flags/:id/status/`, `usage/`, and `last_called_at` in the list | Whether a flag is still called, from an exact count of `$feature_flag_called` ([docs/compat/flags.md](docs/compat/flags.md#5-usage-feature_flag_called)) |
| `.../feature_flags/:key/remote_config/` | A remote-config flag's payload, for server SDKs with a personal API key ([docs/compat/flags.md](docs/compat/flags.md#42-remote-config)) |
| `.../surveys/`, `.../:id/`, `launch/`, `stop/`, `stats/`, `responses/`, `responses/:uuid/archive/`, `GET .../surveys/stats/`, `.../responses_count/`, `.../question_labels/` | Surveys, their launch and stop, their results, archived responses and question labels ([docs/compat/surveys.md](docs/compat/surveys.md)) |
| `.../annotations/`, `.../annotations/:id/` | Notes pinned to a date that show on charts ([docs/compat/annotations.md](docs/compat/annotations.md)) |
| `POST /api/projects/:id/query/` | PostHog's typed queries: trends, funnels, retention, lifecycle, stickiness, web analytics and web vitals, and recordings ([docs/compat/query.md](docs/compat/query.md)) |

A project's `id` is its number (1, 2, …), as PostHog's are, and the one in its Sentry DSN; its
`uuid` stays too. Every `/api/projects/:id/` path takes either, or `@current` for the first
project (with `?token=<project token>`, that token's project); every project path also answers
under `/api/environments/:id/`, and every `/api/` path with or without its trailing slash, which
PostHog's CLI leaves out. A path Oxtrail doesn't serve
answers 404 with a `detail` saying what it doesn't serve yet, such as survey summaries.

PostHog's MCP server, built from its source (`services/mcp`) with
`POSTHOG_API_BASE_URL` set to Oxtrail's address and a personal API key, answers
its organization, project (switching projects too), persons, groups, event and property
definitions, `read-data-schema`, insights, dashboards, trends, funnels,
retention, lifecycle, stickiness, web analytics, error tracking, logs, session recordings, feature flags and surveys tools;
`tests/mcp` checks each against PostHog's own server (its group tools need a build
from 2026-12-01 or later; an older one skips those checks). Its tools for what Oxtrail
doesn't have yet, such as survey summaries, tell the agent so.

## Examples

`examples/` holds small apps that use PostHog's official SDKs unchanged, as our
apps would:

```bash
# posthog-node
OXTRAIL_HOST=http://localhost:8000 OXTRAIL_TOKEN=phc_... vp -C examples/node run start
# posthog-js in a React page, on port 5174
VITE_OXTRAIL_HOST=http://localhost:8000 VITE_OXTRAIL_TOKEN=phc_... vp -C examples/react dev
# ...or built for production, its source maps uploaded by PostHog's CLI (pinned in its devDependencies)
vp -C examples/react build && POSTHOG_CLI_HOST=http://localhost:8000 POSTHOG_CLI_PROJECT_ID=1 \
  POSTHOG_CLI_API_KEY=phx_... vp -C examples/react exec posthog-cli sourcemap process --directory dist
# posthog-ios, built for macOS (no simulator): the shop's features run once; its dSYM made and
# uploaded first, so its errors resolve
swift build --package-path examples/ios --product shop-runner && mkdir -p dsyms && xcrun dsymutil \
  "$(swift build --package-path examples/ios --show-bin-path)/shop-runner" -o dsyms/shop-runner.dSYM && \
  POSTHOG_CLI_HOST=http://localhost:8000 POSTHOG_CLI_PROJECT_ID=1 POSTHOG_CLI_API_KEY=phx_... \
  vp -C examples/react exec posthog-cli dsym upload --directory "$PWD/dsyms"
OXTRAIL_HOST=http://localhost:8000 OXTRAIL_TOKEN=phc_... swift run --package-path examples/ios shop-runner
# posthog-android: the app's screen tapped through on the JVM by Robolectric (no emulator)
cd examples/android && OXTRAIL_HOST=http://localhost:8000 OXTRAIL_TOKEN=phc_... ./gradlew :app:testDebugUnitTest
# posthog-react-native: the Expo app's screen tapped through in Node by Jest (no emulator)
OXTRAIL_HOST=http://localhost:8000 OXTRAIL_TOKEN=phc_... vp -C examples/react-native run runner
# posthog_flutter: the app's screen tapped through by flutter test (no device), with the
# Dart client posthog_flutter uses on Linux and Windows
cd examples/flutter && OXTRAIL_HOST=http://localhost:8000 OXTRAIL_TOKEN=phc_... flutter test
```

The mobile examples keep what the app does in shared code (`ShopFeatures` for
iOS, `Shop` for Android, `src/shop.ts` for React Native), so a headless runner
drives it today and the app itself on a simulator or emulator later, for
session replay. On macOS, iOS and Android posthog_flutter wraps posthog-ios and
posthog-android, which their own examples cover; the Flutter runner checks the
Dart client, which has no logs or replay. The Flutter app itself (`flutter run
--dart-define=OXTRAIL_HOST=… --dart-define=OXTRAIL_TOKEN=phc_…`, Android in
`examples/flutter/android`) sends its `captureLog` and records its screen, and
the device check covers both. The React Native app starts with `vp -C examples/react-native
run start`, reading `EXPO_PUBLIC_OXTRAIL_HOST` and `EXPO_PUBLIC_OXTRAIL_TOKEN`. It also
builds as an Android app with session replay, through `@posthog/react-native-plugin`
(which records with posthog-android 3.74.2): `vp -C examples/react-native exec expo
prebuild --platform android --no-install`, then in `examples/react-native/android`
`./gradlew :app:createBundleReleaseJsAndAssets --rerun :app:assembleRelease` with the
two variables set. The release APK carries its JS bundle, so no Metro server is
needed; Expo Go can't load the native plugin. The iOS app is the Shop scheme of
`examples/ios/App/Shop.xcodeproj` (Xcode 26+); it reads the launch arguments
`-oxtrailHost` (default `http://127.0.0.1:8000`, since a simulator shares the Mac's
network) and `-oxtrailToken`. The Android
example needs JDK 21 and the Android SDK (`ANDROID_HOME`, or `sdk.dir` in
`examples/android/local.properties`); on an emulator it reaches Oxtrail at
`http://10.0.2.2:8000`, or wherever `-PoxtrailHost=` says.

Each mobile example also reports a failed checkout twice: with PostHog's SDK and with its
platform's Sentry SDK (sentry-cocoa, sentry-android, sentry_flutter, `@sentry/react-native`),
which takes the DSN from the project's Settings (`SENTRY_DSN` for the runners, `-PsentryDsn=`,
`--dart-define=SENTRY_DSN=`, `EXPO_PUBLIC_SENTRY_DSN`, `-sentryDsn`); without a DSN Sentry stays
off. Each example, the React one too, gives Sentry PostHog's distinct ID as the user, so the two
reports count one user; they land in one issue (on iOS once shop-runner's dSYM is uploaded, as
the iOS check does), except in the Flutter runner, whose test harness hands posthog_flutter a longer chain
([`docs/compat/errors.md`](docs/compat/errors.md#3-sentry-sdks)). On the Android emulator the
DSN's host is `10.0.2.2:<port>`. The React Native example leaves out Sentry's Expo config plugin,
and the workspace drops `@sentry/cli` (FSL-1.1-MIT) with a pnpm override, so no build tries to
upload source maps.

The portal checks run each example and then find what it sent in the
dashboard.

## Tests

```bash
cargo test
```

The official SDKs, unchanged, against a running Oxtrail: posthog-node, and
posthog-js in Chromium through Vitest's Playwright provider (`tests/sdk`). The
browser test checks that every event posthog-js sent, its unload beacon
included, is stored exactly once.

```bash
vp install
vp -C tests/sdk exec playwright install chromium
cargo test --test sdk_node --test sdk_browser -- --ignored
vp check                               # format, lint and types of the TypeScript
vp -C apps/app test run                # the dashboard's own logic, under Vitest
```

The portal checks (`tests/e2e`) start Oxtrail on a fresh database and drive
its dashboard in Chromium with Playwright, starting with the first sign-up. CI
builds the image and starts it from `compose.yaml` (with
`tests/e2e/compose.ci.yaml` on top), then points them at it through
`OXTRAIL_E2E_URL`. Without that variable they start the binary in
`target/debug`. The iOS check runs on macOS only, the Android one where the
Android SDK is, and the Flutter one where `flutter` is on the PATH:

```bash
docker build --tag oxtrail:ci .
docker compose -f compose.yaml -f tests/e2e/compose.ci.yaml up --detach --wait
OXTRAIL_E2E_URL=http://127.0.0.1:8199 vp -C tests/e2e exec playwright test
docker compose -f compose.yaml -f tests/e2e/compose.ci.yaml down --volumes
# or, without Docker:
vp run build && cargo build && vp -C tests/e2e exec playwright test
```

The device checks (`15-android-replay.spec.ts`, `16-flutter-replay.spec.ts`,
`17-react-native-replay.spec.ts`, `18-ios-replay.spec.ts`) run only in the
Devices workflow, nightly, on request, and on pull requests that touch replay
or a mobile example. An Android emulator runs `examples/android`,
`examples/flutter` and `examples/react-native`, and an iOS simulator on a macOS
runner runs `examples/ios`'s app, each with its SDK's session replay on.
Maestro taps through each (`maestro/shop.yaml` in each example), and the portal
finds its events and its log and plays its recording back. Elsewhere they are
skipped.

The GeoIP check (`27-geoip.spec.ts`) needs Oxtrail started with `OXTRAIL_GEOIP_DB` at
`tests/fixtures/geoip.mmdb`, a database of made-up records on documentation addresses that
`tests/geoip.rs` writes itself (`OXTRAIL_WRITE_FIXTURES=1 cargo test --test geoip` rewrites it):
`OXTRAIL_GEOIP_DB=$PWD/tests/fixtures/geoip.mmdb vp -C tests/e2e exec playwright test`.
Without it, it is skipped.

`tests/mcp` runs PostHog's MCP server), unchanged, against Oxtrail. Build it
from a sparse checkout of `PostHog/posthog` as `.github/workflows/ci.yml`
does, start Redis, then:

```bash
OXTRAIL_BIN=target/debug/oxtrail \
  POSTHOG_MCP_SERVER=<checkout>/services/mcp/dist/hono-server.mjs \
  REDIS_URL=redis://127.0.0.1:6379 vp -C tests/mcp test run
```

## Schema changes

Tables are [Toasty](https://github.com/tokio-rs/toasty) models in
`src/models.rs`. After changing one, generate the migration with the Toasty
CLI, built from the same Toasty commit as `Cargo.toml`:

```bash
cargo install --git https://github.com/tokio-rs/toasty --rev 90a9094272f49675e94e5c37b8e60dda1ca93c4c \
  toasty-cli --no-default-features --features turso --locked
toasty migrate generate --name <change>
```

Migrations under `toasty/` are built into the binary and applied at startup,
each in one transaction: a failed migration changes nothing.

- A new field on an existing table is `Option<T>`: that is a plain
  `ADD COLUMN`. Most other column changes rebuild the whole table, which
  is slow on big tables such as events and logs.
- Making a field required, or adding a required one, fails while existing rows
  hold no value: Toasty's `#[default]` applies to new inserts only. Fill those
  rows before that migration runs, as `src/db.rs` numbers projects before 0010.
- A rebuild drops the table's other indexes: this Toasty recreates only the ones the change touches.
  Add the rest back at the end of the generated migration, as 0010 does for the `projects` token index.

## License

MIT. See `LICENSE` and `THIRD_PARTY_NOTICES.md`.

CI checks every dependency's license. `cargo-deny` checks the Rust crates
against `deny.toml`, and the `licenses` job checks every npm package the
workspace installs, dev dependencies included, with `pnpm licenses list` against
the allow list in `.github/workflows/ci.yml`. Only permissive licenses pass, with
four allowed for one package each: MPL-2.0 for lightningcss (Tailwind's CSS
compiler, used only at build time), CC-BY-4.0 for caniuse-lite's browser data,
Python-2.0 for argparse and OFL-1.1 for the Geist typeface. `vp env exec pnpm
licenses list --recursive` lists them locally.

The image also carries `/usr/share/doc/oxtrail/RUST_LICENSES.md`, listing every Rust crate in
its binary with its license text. The image build writes it with cargo-about (`about.toml`,
`about.md.tmpl`) and fails when a crate's license is not one `deny.toml` allows or its text
cannot be found. `about.toml` names the source of each text cargo-about cannot find on its own,
and CI checks that it accepts exactly the licenses `deny.toml` allows. After `cargo install
--locked cargo-about --version 0.9.3`, `cargo about generate --target x86_64-unknown-linux-musl
--output-file RUST_LICENSES.md about.md.tmpl` writes it locally.
