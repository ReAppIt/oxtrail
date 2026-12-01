CREATE TABLE "invitations" (
    "id" BLOB NOT NULL,
    "token_hash" TEXT NOT NULL,
    "email" TEXT NOT NULL,
    "invited_by" BLOB NOT NULL,
    "created_at_ms" INTEGER NOT NULL,
    "expires_at_ms" INTEGER NOT NULL,
    PRIMARY KEY ("id")
);
-- #[toasty::breakpoint]
CREATE UNIQUE INDEX "index_invitations_by_token_hash" ON "invitations" ("token_hash");
-- #[toasty::breakpoint]
CREATE TABLE "personal_api_keys" (
    "id" BLOB NOT NULL,
    "user_id" BLOB NOT NULL,
    "label" TEXT NOT NULL,
    "key_hash" TEXT NOT NULL,
    "last_four" TEXT NOT NULL,
    "created_at_ms" INTEGER NOT NULL,
    "last_used_at_ms" INTEGER,
    PRIMARY KEY ("id")
);
-- #[toasty::breakpoint]
CREATE INDEX "index_personal_api_keys_by_user_id" ON "personal_api_keys" ("user_id");
-- #[toasty::breakpoint]
CREATE UNIQUE INDEX "index_personal_api_keys_by_key_hash" ON "personal_api_keys" ("key_hash");
