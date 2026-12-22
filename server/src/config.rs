//! Settings, from the environment (the unit's `EnvironmentFile`).

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, ensure};

/// Without `BUZZ_BOARD_ASK_MINUTES`.
const ASK_MINUTES: u64 = 60;

pub struct Config {
    /// Each community's origin on this server; a request's Host picks one.
    pub origins: Vec<String>,
    /// Where each owner's board file is.
    pub boards: PathBuf,
    /// Listen here; without it, on the socket systemd passes.
    pub socket: Option<PathBuf>,
    /// CA bundle for a relay on a private authority.
    pub ca: Option<PathBuf>,
    /// How long after the owner's message the agent it names may use the board.
    pub ask_for: Duration,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let origins = parse_origins(&std::env::var("BUZZ_RELAY_URLS").context("set BUZZ_RELAY_URLS")?)?;
        let path = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty()).map(PathBuf::from);
        Ok(Self {
            origins,
            boards: path("BUZZ_BOARDS_DIR").context("set BUZZ_BOARDS_DIR")?,
            socket: path("BUZZ_BOARD_SOCKET"),
            ca: path("BUZZ_BOARD_CA"),
            ask_for: ask_for(std::env::var("BUZZ_BOARD_ASK_MINUTES").ok().as_deref())?,
        })
    }

    /// The community whose Host is `host`.
    pub fn origin_for(&self, host: &str) -> Option<&str> {
        self.origins.iter().map(String::as_str).find(|origin| origin_host(origin).eq_ignore_ascii_case(host))
    }
}

/// `board.example` for `https://board.example`.
pub fn origin_host(origin: &str) -> &str {
    origin.split_once("://").map_or(origin, |(_, host)| host)
}

fn ask_for(minutes: Option<&str>) -> Result<Duration> {
    let minutes = match minutes.map(str::trim).filter(|minutes| !minutes.is_empty()) {
        Some(minutes) => minutes.parse().ok().filter(|minutes| *minutes > 0),
        None => Some(ASK_MINUTES),
    };
    let minutes: u64 = minutes.context("BUZZ_BOARD_ASK_MINUTES is not a number of minutes")?;
    Ok(Duration::from_secs(minutes * 60))
}

fn parse_origins(list: &str) -> Result<Vec<String>> {
    let origins: Vec<String> = list
        .split(',')
        .map(|origin| origin.trim().trim_end_matches('/').to_string())
        .filter(|origin| !origin.is_empty())
        .collect();
    ensure!(!origins.is_empty(), "BUZZ_RELAY_URLS names no community");
    for origin in &origins {
        let host = origin.strip_prefix("https://").unwrap_or_default();
        ensure!(!host.is_empty() && !host.contains('/'), "{origin} is not an https:// origin");
    }
    Ok(origins)
}
