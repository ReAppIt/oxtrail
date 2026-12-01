ALTER TABLE "projects" ADD COLUMN "capture_console_log_opt_in" BOOLEAN;
-- #[toasty::breakpoint]
ALTER TABLE "projects" ADD COLUMN "session_recording_opt_in" BOOLEAN;
-- #[toasty::breakpoint]
CREATE TABLE "recording_blocks" (
    "id" INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT,
    "project_id" BLOB NOT NULL,
    "session_id" TEXT NOT NULL,
    "first_ms" INTEGER NOT NULL,
    "last_ms" INTEGER NOT NULL,
    "data" BLOB NOT NULL
);
-- #[toasty::breakpoint]
CREATE INDEX "index_recording_blocks_by_project_id_and_session_id" ON "recording_blocks" ("project_id", "session_id");
-- #[toasty::breakpoint]
CREATE TABLE "recordings" (
    "project_id" BLOB NOT NULL,
    "session_id" TEXT NOT NULL,
    "distinct_id" TEXT NOT NULL,
    "start_ms" INTEGER NOT NULL,
    "end_ms" INTEGER NOT NULL,
    "first_url" TEXT,
    "click_count" INTEGER NOT NULL,
    "keypress_count" INTEGER NOT NULL,
    "mouse_activity_count" INTEGER NOT NULL,
    "active_ms" INTEGER NOT NULL,
    "console_log_count" INTEGER NOT NULL,
    "console_warn_count" INTEGER NOT NULL,
    "console_error_count" INTEGER NOT NULL,
    "size" INTEGER NOT NULL,
    "event_count" INTEGER NOT NULL,
    "message_count" INTEGER NOT NULL,
    "snapshot_source" TEXT NOT NULL,
    "snapshot_library" TEXT,
    "received_ms" INTEGER NOT NULL,
    PRIMARY KEY ("project_id", "session_id")
);
-- #[toasty::breakpoint]
CREATE INDEX "index_recordings_by_project_id_and_start_ms" ON "recordings" ("project_id", "start_ms");
-- #[toasty::breakpoint]
CREATE TABLE "recording_views" (
    "project_id" BLOB NOT NULL,
    "session_id" TEXT NOT NULL,
    "user_id" BLOB NOT NULL,
    PRIMARY KEY ("project_id", "session_id", "user_id")
);
