use anyhow::Context;
use clap::{Parser, Subcommand};
use oxtrail::config::Config;
use oxtrail::errors::symbols::Symbols;
use oxtrail::intake::writer::{self, EventWriter};
use oxtrail::{db, http, projects, retention};
use tracing_subscriber::EnvFilter;

/// Events waiting to be written before intake answers 503.
const QUEUE_CAPACITY: usize = 100_000;

/// Lets threads allocate at once; musl's own allocator makes them take turns.
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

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
    /// Exit 0 if the server on `OXTRAIL_LISTEN`'s port answers `/_health` (the image's HEALTHCHECK).
    Healthcheck,
}

#[derive(Subcommand)]
enum ProjectCommand {
    /// Create a project and print its API token.
    Create { name: String },
    /// List projects and their API tokens.
    List,
}

fn main() -> anyhow::Result<()> {
    oxtrail::runtime()?.block_on(start())
}

async fn start() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        // On stderr, so command output (a new project's token) stays clean on stdout. Plain text in
        // containers: log viewers show colour codes as noise.
        .with_writer(std::io::stderr)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let command = Cli::parse().command.unwrap_or(Command::Serve);
    let config = Config::from_env()?;
    if let Command::Healthcheck = command {
        return healthcheck(config.listen.port());
    }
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
        Command::Healthcheck => unreachable!("handled before the database opens"),
        Command::Project(ProjectCommand::List) => {
            for project in projects::list(&mut db).await? {
                println!("{}\t{}", project.api_token, project.name);
            }
            Ok(())
        }
    }
}

async fn serve(config: Config, db: toasty::Db) -> anyhow::Result<()> {
    let spool = config.data_dir.join("spool");
    let recovered = writer::recover(&mut db.clone(), &spool).await?;
    if recovered > 0 {
        tracing::info!(
            recovered,
            "stored the events a previous run left in the spool"
        );
    }
    let (events, writer) = EventWriter::start_spooled(db.clone(), QUEUE_CAPACITY, &spool)?;
    oxtrail::web::check(&mut db.clone(), events.web()).await?;
    let fill = tokio::spawn({
        let events = events.clone();
        async move {
            let _ = tokio::join!(events.fill_web(), events.fill_definitions());
        }
    });
    let retention = retention::start(db.clone(), events.clone());
    let listener = tokio::net::TcpListener::bind(config.listen).await?;
    let reads = db::Reads::for_this_machine(config.concurrent_queries);
    tracing::info!(
        listen = %config.listen,
        https = ?config.https,
        trusted_proxies = ?config.proxies,
        concurrent_queries = reads.size(),
        statements = reads.statements(),
        "oxtrail started"
    );
    let symbols = Symbols::open(
        db.clone(),
        config.data_dir.join("symbol_sets"),
        config.symbol_sets_max_bytes,
    )?;
    let mut state = http::AppState::new(db, events);
    state.symbols = symbols;
    state.allow_registration = config.allow_registration;
    state.https = config.https;
    state.proxies = config.proxies;
    state.reads = reads;
    let geoip_refresh = match config.geoip_db {
        Some(path) => {
            state.geoip =
                tokio::task::spawn_blocking(move || oxtrail::geoip::Geoip::open(path)).await?;
            state.geoip.spawn_refresh()
        }
        None => None,
    };
    let app = http::router(state);
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await?;
    retention.abort();
    let _ = retention.await;
    if let Some(refresh) = geoip_refresh {
        refresh.abort();
        let _ = refresh.await;
    }
    fill.abort();
    let _ = fill.await;
    // No writer handle is left now, so the writer drains its queue, jobs included, and stops.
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

/// A plain HTTP request to the local server, so the image needs no curl.
fn healthcheck(port: u16) -> anyhow::Result<()> {
    use std::io::{Read, Write};
    let timeout = std::time::Duration::from_secs(2);
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = std::net::TcpStream::connect_timeout(&address, timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.write_all(b"GET /_health HTTP/1.0\r\nHost: localhost\r\n\r\n")?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    let status = response.lines().next().unwrap_or_default();
    anyhow::ensure!(
        status.split(' ').nth(1) == Some("200"),
        "unhealthy: {status}"
    );
    Ok(())
}
