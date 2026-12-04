CREATE TABLE "feature_flags" (
    "id" INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT,
    "project_id" BLOB NOT NULL,
    "key" TEXT NOT NULL,
    "name" TEXT NOT NULL,
    "filters" TEXT NOT NULL,
    "active" BOOLEAN NOT NULL,
    "deleted" BOOLEAN NOT NULL,
    "archived" BOOLEAN NOT NULL,
    "version" INTEGER NOT NULL,
    "ensure_experience_continuity" BOOLEAN NOT NULL,
    "is_remote_configuration" BOOLEAN NOT NULL,
    "evaluation_runtime" TEXT NOT NULL,
    "bucketing_identifier" TEXT NOT NULL,
    "tags" TEXT NOT NULL,
    "evaluation_contexts" TEXT NOT NULL,
    "creation_context" TEXT,
    "created_by" BLOB,
    "last_modified_by" BLOB,
    "created_at_ms" INTEGER NOT NULL,
    "updated_at_ms" INTEGER NOT NULL
);
-- #[toasty::breakpoint]
CREATE UNIQUE INDEX "index_feature_flags_by_project_id_and_key" ON "feature_flags" ("project_id", "key");
