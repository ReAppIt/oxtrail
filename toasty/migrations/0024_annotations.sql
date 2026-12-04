CREATE TABLE "annotations" (
    "id" INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT,
    "project_id" BLOB NOT NULL,
    "organization_id" BLOB NOT NULL,
    "content" TEXT,
    "date_marker_ms" INTEGER,
    "scope" TEXT NOT NULL,
    "insight_id" INTEGER,
    "dashboard_id" INTEGER,
    "emoji" TEXT,
    "creation_type" TEXT NOT NULL,
    "hidden_in_user_interface" BOOLEAN,
    "deleted" BOOLEAN NOT NULL,
    "created_by" BLOB,
    "created_at_ms" INTEGER NOT NULL,
    "updated_at_ms" INTEGER NOT NULL
);
-- #[toasty::breakpoint]
CREATE INDEX "index_annotations_by_project_id_and_deleted_and_date_marker_ms_and_id" ON "annotations" ("project_id", "deleted", "date_marker_ms", "id");
-- #[toasty::breakpoint]
CREATE INDEX "index_annotations_by_project_id_and_scope_and_deleted_and_date_marker_ms_and_id" ON "annotations" ("project_id", "scope", "deleted", "date_marker_ms", "id");
