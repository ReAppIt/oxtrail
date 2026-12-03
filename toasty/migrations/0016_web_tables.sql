ALTER TABLE "backfills" ADD COLUMN "mark" INTEGER;
-- #[toasty::breakpoint]
CREATE TABLE "web_views" (
    "uuid" BLOB NOT NULL,
    "project_id" BLOB NOT NULL,
    "timestamp_ms" INTEGER NOT NULL,
    "session_id" TEXT,
    "distinct_id" TEXT NOT NULL,
    "screen" BOOLEAN NOT NULL,
    "path" TEXT,
    "path_from_url" BOOLEAN NOT NULL,
    "host" TEXT,
    "referring_domain" TEXT,
    "utm_source" TEXT,
    "utm_medium" TEXT,
    "utm_campaign" TEXT,
    "browser" TEXT,
    "os" TEXT,
    "device_type" TEXT,
    "country" TEXT,
    "language" TEXT,
    "screen_name" TEXT,
    PRIMARY KEY ("uuid")
);
-- #[toasty::breakpoint]
CREATE INDEX "index_web_views_by_project_id_and_timestamp_ms" ON "web_views" ("project_id", "timestamp_ms");
-- #[toasty::breakpoint]
CREATE TABLE "web_sessions" (
    "project_id" BLOB NOT NULL,
    "session_id" TEXT NOT NULL,
    "start_ms" INTEGER NOT NULL,
    "end_ms" INTEGER NOT NULL,
    "entry_uuid" BLOB NOT NULL,
    "exit_uuid" BLOB NOT NULL,
    "pageviews" INTEGER NOT NULL,
    "autocaptures" INTEGER NOT NULL,
    "entry_path" TEXT,
    "exit_path" TEXT,
    "entry_referring_domain" TEXT,
    "entry_utm_source" TEXT,
    "entry_utm_medium" TEXT,
    "entry_utm_campaign" TEXT,
    "entry_utm_term" TEXT,
    "entry_utm_content" TEXT,
    PRIMARY KEY ("project_id", "session_id")
);
-- #[toasty::breakpoint]
CREATE INDEX "index_web_sessions_by_project_id_and_start_ms" ON "web_sessions" ("project_id", "start_ms");
