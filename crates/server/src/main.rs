use std::ffi::OsString;
use std::net::SocketAddr;
use std::time::Duration;

const FLAPPING_WINDOW: Duration = Duration::from_secs(300);
const VERSION: &str = env!("CARGO_PKG_VERSION");

use anyhow::Result;
use docktornet_server::agent_versions::AgentVersionTracker;
use docktornet_server::db_location::{self, Placement};
use docktornet_server::flapping::FlappingTracker;
use docktornet_server::{audit, backup, healthcheck};
use docktornet_server::{config, db, routes};
use tracing::info;
use tracing_subscriber::EnvFilter;

/// Returns `true` when binding `listen` exposes the plaintext HTTP transport
/// beyond the local host.
///
/// Docktornet terminates no TLS itself, so the bearer token and the full
/// snapshot travel in cleartext on every push. A loopback bind keeps that
/// traffic on the local host; any wildcard bind (`0.0.0.0` / `::`) or a
/// specific LAN address puts the cleartext token on a shared network segment
/// and warrants an operator warning to front the service with TLS.
fn bind_exposes_plaintext(listen: &str) -> bool {
    match listen.parse::<SocketAddr>() {
        Ok(addr) => !addr.ip().is_loopback(),
        Err(_) => {
            // Not an ip:port literal (e.g. "localhost:5363" or a bare host).
            // Only an explicit loopback hostname is treated as safe.
            let host = listen.rsplit_once(':').map_or(listen, |(h, _)| h);
            !host.eq_ignore_ascii_case("localhost")
        }
    }
}

const USAGE: &str = "usage: docktornet-server [audit [--only caddy] | backup | healthcheck]";

/// What the server binary was asked to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Command {
    Serve,
    Audit(audit::Scope),
    Backup,
    Healthcheck,
}

/// The command named by the arguments after the program name, or the usage
/// line when they name none the binary knows.
fn parse_command<I: IntoIterator<Item = OsString>>(args: I) -> Result<Command, &'static str> {
    let args: Vec<OsString> = args.into_iter().collect();
    match args.as_slice() {
        [] => Ok(Command::Serve),
        [arg] if arg == "audit" => Ok(Command::Audit(audit::Scope::All)),
        [arg, only, provider] if arg == "audit" && only == "--only" && provider == "caddy" => {
            Ok(Command::Audit(audit::Scope::Caddy))
        }
        [arg] if arg == "backup" => Ok(Command::Backup),
        [arg] if arg == "healthcheck" => Ok(Command::Healthcheck),
        _ => Err(USAGE),
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c().await.ok();
    };
    let sigterm = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };
    tokio::select! {
        () = ctrl_c => {},
        _ = sigterm => {},
    }
    info!("shutdown signal received");
}

#[tokio::main]
async fn main() -> Result<()> {
    let _ = dotenvy::dotenv();
    match parse_command(std::env::args_os().skip(1)) {
        Ok(Command::Serve) => serve().await,
        Ok(Command::Audit(scope)) => {
            init_stderr_logging();
            std::process::exit(audit::cli(scope).await)
        }
        Ok(Command::Backup) => {
            init_stderr_logging();
            std::process::exit(backup::cli().await)
        }
        Ok(Command::Healthcheck) => {
            init_stderr_logging();
            std::process::exit(healthcheck::cli().await)
        }
        Err(usage) => {
            eprintln!("{usage}");
            std::process::exit(2)
        }
    }
}

/// Logging for a subcommand whose stdout carries its output alone.
fn init_stderr_logging() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();
}

async fn serve() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cfg = config::ServerConfig::from_env()?;
    let location = db_location::prepare(
        &cfg.db_path,
        cfg.allow_ephemeral_db,
        &db_location::Environment::detect(),
    )?;
    let pool = db::connect(&location.path).await?;
    let (on_mount, mount_point) = match &location.placement {
        Some(Placement::Mounted(mount_point)) => ("yes", mount_point.display().to_string()),
        Some(Placement::RootFilesystem) => ("no", "/".to_string()),
        None => ("unknown", "unknown".to_string()),
    };
    info!(path = %location.path.display(), on_mount, mount_point, "database ready");
    let npm = docktornet_server::integrations::npm::NpmClient::new(cfg.npm.clone());
    let cloudflare = docktornet_server::integrations::cloudflare::CloudflareClient::with_base_url(
        cfg.cloudflare.clone(),
        cfg.cloudflare_api_url.as_str(),
    );
    // Rows stored before zones were recorded lived in the default zone. This
    // needs only the configuration, so it runs even when the zone check below
    // stops the server.
    docktornet_server::storage::fill_cf_zone_ids(&pool, &cfg.cloudflare.zone_id).await?;
    check_cloudflare_zones(&cloudflare).await?;
    let reconciler = docktornet_server::reconcile::Reconciler::with_clients(
        pool,
        docktornet_server::reconcile::ReconcileOptions {
            dry_run: cfg.dry_run,
            adopt_existing: cfg.adopt_existing,
            gatus_config_dir: cfg.gatus_config_dir.clone(),
        },
        npm,
        cloudflare,
    );
    let reconciler = match cfg.caddy.clone() {
        Some(caddy) => {
            info!(admin_url = %caddy.admin_url, anchor = %caddy.anchor_id, "caddy integration enabled");
            reconciler.with_caddy(docktornet_server::integrations::caddy::CaddyClient::new(
                caddy,
            ))
        }
        None => reconciler,
    };
    let app_state = docktornet_server::handlers::snapshot::AppState {
        reconciler,
        secret: std::sync::Arc::new(cfg.secret.expose().to_owned()),
        flapping: std::sync::Arc::new(FlappingTracker::new(FLAPPING_WINDOW)),
        agent_versions: std::sync::Arc::new(AgentVersionTracker::new(VERSION)),
    };
    let reconciler_for_resync = app_state.reconciler.clone();
    let app = routes::build(app_state);

    if bind_exposes_plaintext(&cfg.listen) {
        tracing::warn!(
            listen = %cfg.listen,
            "binding a non-loopback address but serving plaintext HTTP; the bearer token and snapshot travel in cleartext. Terminate TLS at a reverse proxy or bind a loopback address"
        );
    }

    let listener = tokio::net::TcpListener::bind(&cfg.listen).await?;
    info!(
        version = VERSION,
        listen = %cfg.listen,
        "server ready"
    );

    docktornet_server::background::spawn(reconciler_for_resync, cfg.full_resync_interval);

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await?;
    Ok(())
}

/// Read every managed zone's name before serving. A token that cannot read a
/// zone, or two zones with one name, stop the server, naming the zone. When
/// Cloudflare is only out of reach, the server starts anyway and reads the
/// zones again on the first DNS reconcile, as it did with a single zone.
async fn check_cloudflare_zones(
    cloudflare: &docktornet_server::integrations::cloudflare::CloudflareClient,
) -> Result<()> {
    match cloudflare.zones().await {
        Ok(zones) => {
            for zone in zones.all() {
                info!(zone_id = %zone.id, zone = %zone.name, "managing Cloudflare zone");
            }
            Ok(())
        }
        Err(err) if err.is_definitive() => Err(err.into()),
        Err(err) => {
            tracing::warn!(error = %err, "could not read the Cloudflare zones at startup; retrying on the next DNS reconcile");
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    #[test]
    fn no_argument_serves_and_subcommands_are_recognised() {
        assert_eq!(parse_command(args(&[])), Ok(Command::Serve));
        assert_eq!(
            parse_command(args(&["audit"])),
            Ok(Command::Audit(audit::Scope::All))
        );
        assert_eq!(
            parse_command(args(&["audit", "--only", "caddy"])),
            Ok(Command::Audit(audit::Scope::Caddy))
        );
        assert_eq!(parse_command(args(&["backup"])), Ok(Command::Backup));
        assert_eq!(
            parse_command(args(&["healthcheck"])),
            Ok(Command::Healthcheck)
        );
    }

    #[test]
    fn unknown_or_extra_arguments_are_usage_errors() {
        assert_eq!(parse_command(args(&["bogus"])), Err(USAGE));
        assert_eq!(parse_command(args(&["audit", "--only", "npm"])), Err(USAGE));
        assert_eq!(parse_command(args(&["audit", "--only"])), Err(USAGE));
        assert_eq!(
            parse_command(args(&["audit", "--only", "caddy", "extra"])),
            Err(USAGE)
        );
        assert_eq!(parse_command(args(&["--only", "caddy"])), Err(USAGE));
        assert_eq!(parse_command(args(&["backup", "out.db"])), Err(USAGE));
    }

    #[test]
    fn wildcard_and_lan_binds_are_flagged_as_plaintext_exposed() {
        // The default deployment bind and any concrete LAN address expose the
        // cleartext bearer token / snapshot to the network and must warn.
        assert!(bind_exposes_plaintext("0.0.0.0:5363"));
        assert!(bind_exposes_plaintext("[::]:5363"));
        assert!(bind_exposes_plaintext("192.168.1.10:5363"));
    }

    #[test]
    fn loopback_binds_are_not_flagged() {
        // Loopback keeps the plaintext traffic on the local host.
        assert!(!bind_exposes_plaintext("127.0.0.1:5363"));
        assert!(!bind_exposes_plaintext("[::1]:5363"));
        assert!(!bind_exposes_plaintext("localhost:5363"));
    }
}
