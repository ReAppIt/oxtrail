CREATE TABLE "recording_console_logs" (
    "id" INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT,
    "project_id" BLOB NOT NULL,
    "session_id" TEXT NOT NULL,
    "timestamp_ms" INTEGER NOT NULL,
    "level" TEXT NOT NULL,
    "message" TEXT NOT NULL
);
-- #[toasty::breakpoint]
CREATE INDEX "index_recording_console_logs_by_project_id_and_session_id" ON "recording_console_logs" ("project_id", "session_id");
-- #[toasty::breakpoint]
CREATE INDEX "index_recording_console_logs_by_project_id_and_timestamp_ms" ON "recording_console_logs" ("project_id", "timestamp_ms");
