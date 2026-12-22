//! `buzz-board`: personal task boards for the members of a Buzz community,
//! on OpenBoard's core (`../core`, unchanged). The screens are buzz-web's
//! `plugins/board`; the README has the API and the setup.

mod api;
mod auth;
mod boards;
mod config;
mod methods;
mod reasons;

use std::sync::Arc;

use anyhow::Result;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    let config = config::Config::from_env()?;
    let listener = api::listener(config.socket.as_deref())?;
    api::serve(listener, Arc::new(api::Service::new(config)?)).await
}
