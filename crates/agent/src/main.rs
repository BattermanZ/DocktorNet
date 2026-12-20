mod config;
mod loop_;
mod push;
mod snapshot;
mod sockets;

use anyhow::Result;
use tracing::info;
use tracing_subscriber::EnvFilter;

use crate::sockets::{BollardSource, ContainerSource};

#[tokio::main]
async fn main() -> Result<()> {
    let _ = dotenvy::dotenv();
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cfg = config::AgentConfig::from_env()?;
    let client = push::PushClient::new(&cfg.server_url, cfg.secret.expose())?;

    let sources: Vec<Box<dyn ContainerSource>> = cfg
        .sockets
        .iter()
        .map(|spec| Box::new(BollardSource::new(spec)) as Box<dyn ContainerSource>)
        .collect();

    info!(
        version = env!("CARGO_PKG_VERSION"),
        machine_id = %cfg.machine_id.as_str(),
        sources = sources.len(),
        interval = ?cfg.poll_interval,
        "agent ready"
    );
    loop_::run(
        cfg.machine_id,
        cfg.forward_host,
        sources,
        client,
        cfg.poll_interval,
    )
    .await;
    Ok(())
}
