CREATE TABLE "dashboards" (
    "id" INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT,
    "project_id" BLOB NOT NULL,
    "name" TEXT,
    "description" TEXT NOT NULL,
    "pinned" BOOLEAN NOT NULL,
    "tags" TEXT NOT NULL,
    "filters" TEXT NOT NULL,
    "deleted" BOOLEAN NOT NULL,
    "created_at_ms" INTEGER NOT NULL,
    "created_by" BLOB
);
-- #[toasty::breakpoint]
CREATE INDEX "index_dashboards_by_project_id" ON "dashboards" ("project_id");
-- #[toasty::breakpoint]
CREATE TABLE "dashboard_tiles" (
    "id" INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT,
    "dashboard_id" INTEGER NOT NULL,
    "insight_id" INTEGER,
    "text" TEXT,
    "layouts" TEXT NOT NULL,
    "color" TEXT,
    "deleted" BOOLEAN NOT NULL
);
-- #[toasty::breakpoint]
CREATE INDEX "index_dashboard_tiles_by_dashboard_id" ON "dashboard_tiles" ("dashboard_id");
-- #[toasty::breakpoint]
CREATE INDEX "index_dashboard_tiles_by_insight_id" ON "dashboard_tiles" ("insight_id");
-- #[toasty::breakpoint]
CREATE TABLE "insights" (
    "id" INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT,
    "short_id" TEXT NOT NULL,
    "project_id" BLOB NOT NULL,
    "name" TEXT,
    "derived_name" TEXT,
    "description" TEXT,
    "query" TEXT NOT NULL,
    "tags" TEXT NOT NULL,
    "favorited" BOOLEAN NOT NULL,
    "saved" BOOLEAN NOT NULL,
    "deleted" BOOLEAN NOT NULL,
    "created_at_ms" INTEGER NOT NULL,
    "created_by" BLOB,
    "last_modified_at_ms" INTEGER NOT NULL,
    "last_modified_by" BLOB
);
-- #[toasty::breakpoint]
CREATE INDEX "index_insights_by_project_id_and_last_modified_at_ms" ON "insights" ("project_id", "last_modified_at_ms");
-- #[toasty::breakpoint]
CREATE UNIQUE INDEX "index_insights_by_short_id" ON "insights" ("short_id");
