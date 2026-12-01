CREATE TABLE "log_resources" (
    "project_id" BLOB NOT NULL,
    "fingerprint" TEXT NOT NULL,
    "attributes" TEXT NOT NULL,
    "last_seen_us" INTEGER NOT NULL,
    PRIMARY KEY ("project_id", "fingerprint")
);
