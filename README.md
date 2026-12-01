# Oxtrail

A self-hosted backend for PostHog's official SDKs: product and web analytics,
error tracking and logs in one Rust binary, on an embedded
[Turso](https://github.com/tursodatabase/turso) database.

Point `posthog-js`, `posthog-flutter`, `posthog-ios`, `posthog-android`,
PostHog's MCP server or Convex's PostHog log streams at Oxtrail's address,
and they work unchanged.

> **Status:** early development. The SDKs can send events and Oxtrail stores
> them; the UI is a start page so far, and there is no query API yet.

Oxtrail is not affiliated with PostHog. It implements the API that PostHog's
open-source SDKs speak; "PostHog" is a trademark of PostHog Inc.

## Run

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
| `OXTRAIL_DATA_DIR` | `data` | Directory of the database file |
| `RUST_LOG` | `info` | Log filter |

Set the SDK's host to Oxtrail's address and its API key to the project token.

## What the SDKs can call

| Route | For |
| --- | --- |
| `/e/`, `/i/v0/e/`, `/batch/`, `/capture/`, `/track/`, `/engage/` | Events from posthog-js and older SDKs |
| `/i/v1/analytics/events` | Events from posthog-node 6, posthog-android 4 and posthog-ios 4 |
| `/flags/`, `/decide/` | Feature flags: always none for now |
| `/array/<token>/config`, `/config.js` | Remote config: no flags, surveys or session recording |
| `/static/…` | posthog-js's lazy-loaded scripts: redirected to the same files on npm (jsDelivr), not hosted |
| `/_health` | `ok` while the database is reachable |
| Any other `GET` page | The UI |

[`docs/compat/intake.md`](docs/compat/intake.md) is the exact contract, taken
from PostHog's own capture and flags services. Persons (`$identify`, aliases,
`$set`, merges) follow PostHog's ingestion rules, written down in
[`docs/compat/persons.md`](docs/compat/persons.md). Not yet: a query API,
session replay, error grouping and logs.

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
  rows in the generated migration first.

## License

MIT. See `LICENSE` and `THIRD_PARTY_NOTICES.md`.
