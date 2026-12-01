use std::net::SocketAddr;
use std::path::PathBuf;

/// Runtime settings, read from `OXTRAIL_*` environment variables.
#[derive(Debug, Clone)]
pub struct Config {
    /// `OXTRAIL_LISTEN`, default `0.0.0.0:8000`.
    pub listen: SocketAddr,
    /// `OXTRAIL_DATA_DIR`, default `data`: holds the database file.
    pub data_dir: PathBuf,
    /// `OXTRAIL_ALLOW_REGISTRATION=true`: anyone may sign up, not only the first user.
    pub allow_registration: bool,
}

impl Config {
    pub fn from_env() -> anyhow::Result<Self> {
        let listen = std::env::var("OXTRAIL_LISTEN")
            .unwrap_or_else(|_| "0.0.0.0:8000".to_owned())
            .parse()?;
        let data_dir = std::env::var_os("OXTRAIL_DATA_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("data"));
        let allow_registration = std::env::var("OXTRAIL_ALLOW_REGISTRATION")
            .is_ok_and(|value| matches!(value.trim(), "true" | "1"));
        Ok(Self {
            listen,
            data_dir,
            allow_registration,
        })
    }

    /// Toasty URL of the Turso database file inside `data_dir`.
    pub fn database_url(&self) -> String {
        format!("turso:{}", self.data_dir.join("oxtrail.db").display())
    }
}
