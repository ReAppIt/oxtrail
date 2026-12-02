CREATE TABLE "error_stack_frames" (
    "project_id" BLOB NOT NULL,
    "raw_id" TEXT NOT NULL,
    "symbol_set_id" BLOB,
    "contents" TEXT NOT NULL,
    "resolved" BOOLEAN NOT NULL,
    "context" TEXT,
    "created_at_ms" INTEGER NOT NULL,
    PRIMARY KEY ("project_id", "raw_id")
);
-- #[toasty::breakpoint]
CREATE INDEX "index_error_stack_frames_by_symbol_set_id" ON "error_stack_frames" ("symbol_set_id");
-- #[toasty::breakpoint]
CREATE TABLE "error_symbol_sets" (
    "id" BLOB NOT NULL,
    "project_id" BLOB NOT NULL,
    "reference" TEXT NOT NULL,
    "release_id" BLOB,
    "content_hash" TEXT,
    "size" INTEGER,
    "uploaded_at_ms" INTEGER,
    "upload_length" INTEGER,
    "upload_token_hash" TEXT,
    "upload_expires_ms" INTEGER,
    "failure_reason" TEXT,
    "created_at_ms" INTEGER NOT NULL,
    "last_used_ms" INTEGER,
    PRIMARY KEY ("id")
);
-- #[toasty::breakpoint]
CREATE UNIQUE INDEX "index_error_symbol_sets_by_project_id_and_reference" ON "error_symbol_sets" ("project_id", "reference");
-- #[toasty::breakpoint]
CREATE INDEX "index_error_symbol_sets_by_release_id" ON "error_symbol_sets" ("release_id");
-- #[toasty::breakpoint]
CREATE TABLE "error_releases" (
    "id" BLOB NOT NULL,
    "project_id" BLOB NOT NULL,
    "hash_id" TEXT NOT NULL,
    "version" TEXT NOT NULL,
    "name" TEXT NOT NULL,
    "metadata" TEXT,
    "created_at_ms" INTEGER NOT NULL,
    PRIMARY KEY ("id")
);
-- #[toasty::breakpoint]
CREATE UNIQUE INDEX "index_error_releases_by_project_id_and_hash_id" ON "error_releases" ("project_id", "hash_id");
