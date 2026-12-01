use toasty::migration::MigrationSet;

static MIGRATIONS: MigrationSet = toasty::embed_migrations!();

/// Connects to `url` (a Toasty URL such as `turso:data/oxtrail.db`) and applies pending migrations.
pub async fn open(url: &str) -> anyhow::Result<toasty::Db> {
    let db = toasty::Db::builder()
        .models(toasty::models!(crate::*))
        .connect(url)
        .await?;
    let report = MIGRATIONS.apply(&db).await?;
    tracing::info!(
        applied = report.applied(),
        skipped = report.skipped(),
        "migrations"
    );
    Ok(db)
}
