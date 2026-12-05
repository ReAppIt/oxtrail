CREATE TABLE "flag_calls" (
    "project_id" BLOB NOT NULL,
    "flag_key" TEXT NOT NULL,
    "day" INTEGER NOT NULL,
    "response" TEXT NOT NULL,
    "count" INTEGER NOT NULL,
    PRIMARY KEY ("project_id", "flag_key", "day", "response")
);
-- #[toasty::breakpoint]
CREATE TABLE "flag_last_calls" (
    "project_id" BLOB NOT NULL,
    "flag_key" TEXT NOT NULL,
    "last_at_ms" INTEGER NOT NULL,
    PRIMARY KEY ("project_id", "flag_key")
);
