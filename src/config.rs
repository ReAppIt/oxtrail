use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::Context;

use crate::client::{Https, Proxies};

/// Runtime settings, read from `OXTRAIL_*` environment variables.
#[derive(Debug, Clone)]
pub struct Config {
    /// `OXTRAIL_LISTEN`, default `0.0.0.0:8000`.
    pub listen: SocketAddr,
    /// `OXTRAIL_DATA_DIR`, default `data`: holds the database file.
    pub data_dir: PathBuf,
    /// `OXTRAIL_ALLOW_REGISTRATION=true`: anyone may sign up, not only the first user.
    pub allow_registration: bool,
    /// `OXTRAIL_HTTPS`: `auto` (default), `true` or `false`.
    pub https: Https,
    /// `OXTRAIL_TRUSTED_PROXIES`: `auto` (default) or how many proxies append to `X-Forwarded-For`.
    pub proxies: Proxies,
    /// `OXTRAIL_SYMBOL_SETS_MAX_GB`, default 10: the bytes uploaded symbol sets may take on disk.
    pub symbol_sets_max_bytes: u64,
    /// `OXTRAIL_GEOIP_DB`: a MaxMind-format `.mmdb` file events get `$geoip_*` properties from.
    pub geoip_db: Option<PathBuf>,
    /// `OXTRAIL_CONCURRENT_QUERIES`: insight queries run at once; unset, [`crate::db::default_concurrent_queries`].
    pub concurrent_queries: Option<usize>,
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
        let https = std::env::var("OXTRAIL_HTTPS").unwrap_or_default();
        let https = Https::parse(&https)
            .with_context(|| format!("OXTRAIL_HTTPS is {https:?}; use auto, true or false"))?;
        let proxies = std::env::var("OXTRAIL_TRUSTED_PROXIES").unwrap_or_default();
        let proxies = Proxies::parse(&proxies).with_context(|| {
            format!("OXTRAIL_TRUSTED_PROXIES is {proxies:?}; use auto or a number")
        })?;
        let symbol_sets_max_bytes = match std::env::var("OXTRAIL_SYMBOL_SETS_MAX_GB") {
            Ok(gib) if !gib.trim().is_empty() => gib
                .trim()
                .parse::<u64>()
                .ok()
                .filter(|gib| (1..=1 << 20).contains(gib))
                .map(|gib| gib << 30)
                .with_context(|| {
                    format!("OXTRAIL_SYMBOL_SETS_MAX_GB is {gib:?}; use a whole number of GiB, at least 1")
                })?,
            _ => crate::errors::symbols::DEFAULT_MAX_TOTAL_BYTES,
        };
        let geoip_db = std::env::var_os("OXTRAIL_GEOIP_DB")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from);
        let concurrent_queries = match std::env::var("OXTRAIL_CONCURRENT_QUERIES") {
            Ok(count) if !count.trim().is_empty() => Some(
                count
                    .trim()
                    .parse::<usize>()
                    .ok()
                    .filter(|count| (1..=1024).contains(count))
                    .with_context(|| {
                        format!("OXTRAIL_CONCURRENT_QUERIES is {count:?}; use a whole number from 1 to 1024")
                    })?,
            ),
            _ => None,
        };
        Ok(Self {
            listen,
            data_dir,
            allow_registration,
            https,
            proxies,
            symbol_sets_max_bytes,
            geoip_db,
            concurrent_queries,
        })
    }

    /// Toasty URL of the Turso database file inside `data_dir`.
    pub fn database_url(&self) -> String {
        format!("turso:{}", self.data_dir.join("oxtrail.db").display())
    }
}
