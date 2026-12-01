use anyhow::Context;
use clap::{Parser, Subcommand};
use oxtrail::config::Config;
use oxtrail::intake::writer::EventWriter;
use oxtrail::{db, http, projects};
use tracing_subscriber::EnvFilter;

/// Events waiting to be written before intake answers 503.
const QUEUE_CAPACITY: usize = 100_000;

#[derive(Parser)]
#[command(version, about = "Self-hosted backend for PostHog's official SDKs")]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run the server (the default).
    Serve,
    /// Manage projects. Stop the server first: the database file takes one process at a time.
    #[command(subcommand)]
    Project(ProjectCommand),
}

#[derive(Subcommand)]
enum ProjectCommand {
    /// Create a project and print its API token.
    Create { name: String },
    /// List projects and their API tokens.
    List,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let command = Cli::parse().command.unwrap_or(Command::Serve);
    let config = Config::from_env()?;
    std::fs::create_dir_all(&config.data_dir)?;
    let mut db = db::open(&config.database_url()).await.with_context(|| {
        format!(
            "cannot open {}; if Oxtrail is running, stop it first",
            config.database_url()
        )
    })?;

    match command {
        Command::Serve => serve(config, db).await,
        Command::Project(ProjectCommand::Create { name }) => {
            let project = projects::create(&mut db, &name).await?;
            println!("{}\t{}", project.api_token, project.name);
            Ok(())
        }
        Command::Project(ProjectCommand::List) => {
            for project in projects::list(&mut db).await? {
                println!("{}\t{}", project.api_token, project.name);
            }
            Ok(())
        }
    }
}

async fn serve(config: Config, db: toasty::Db) -> anyhow::Result<()> {
    let (events, writer) = EventWriter::start(db.clone(), QUEUE_CAPACITY);
    let listener = tokio::net::TcpListener::bind(config.listen).await?;
    tracing::info!(listen = %config.listen, "oxtrail started");
    let app = http::router(http::AppState::new(db, events));
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await?;
    // The router and its writer handles are gone now, so the writer drains its queue and stops.
    writer.await?;
    Ok(())
}

/// Resolves on Ctrl-C or, on Unix, SIGTERM (what `docker stop` sends).
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
}
