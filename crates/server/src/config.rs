use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use docktornet_core::{Secret, WeakSecret, validate_shared_secret};
use url::Url;

/// The public Cloudflare v4 API, used unless `DOCKTORNET_CF_API_URL` overrides it.
pub const CLOUDFLARE_API_URL: &str = "https://api.cloudflare.com/client/v4";

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub listen: String,
    pub secret: Secret,
    pub db_path: PathBuf,
    /// Start even when the database sits on a container's own filesystem.
    pub allow_ephemeral_db: bool,
    pub dry_run: bool,
    pub adopt_existing: bool,
    pub gatus_config_dir: PathBuf,
    pub full_resync_interval: Duration,
    pub npm: NpmConfig,
    pub cloudflare: CloudflareConfig,
    pub cloudflare_api_url: Url,
    /// `None` when `DOCKTORNET_CADDY_ADMIN_URL` is unset: the integration is off.
    pub caddy: Option<CaddyConfig>,
}

/// The `@id` of the anchor route unless `DOCKTORNET_CADDY_ANCHOR_ID` sets one.
pub const DEFAULT_CADDY_ANCHOR_ID: &str = "docktornet";

#[derive(Debug, Clone)]
pub struct CaddyConfig {
    pub admin_url: Url,
    /// The `@id` of the anchor route, the only place docktornet writes routes.
    pub anchor_id: String,
}

#[derive(Debug, Clone)]
pub struct NpmConfig {
    pub url: Url,
    pub user: String,
    pub password: Secret,
}

#[derive(Debug, Clone)]
pub struct CloudflareConfig {
    pub api_token: Secret,
    /// The default zone: a `cf.dns` label set without a zone label goes here.
    pub zone_id: String,
    /// Further managed zones, from `DOCKTORNET_CF_EXTRA_ZONE_IDS`.
    pub extra_zone_ids: Vec<String>,
}

impl CloudflareConfig {
    /// Every managed zone ID, the default zone first.
    pub fn zone_ids(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.zone_id.as_str()).chain(self.extra_zone_ids.iter().map(String::as_str))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("missing environment variable '{0}'")]
    Missing(&'static str),
    #[error(transparent)]
    WeakSecret(#[from] WeakSecret),
    #[error("invalid boolean value for '{name}': '{value}'")]
    InvalidBool { name: &'static str, value: String },
    #[error("invalid url for '{name}': '{value}'")]
    InvalidUrl { name: &'static str, value: String },
    #[error("invalid duration for '{name}': '{value}'")]
    InvalidDuration { name: &'static str, value: String },
    #[error("DOCKTORNET_CADDY_ANCHOR_ID must be a non-empty id without '/'; got '{0}'")]
    InvalidCaddyAnchorId(String),
    #[error(
        "Cloudflare zone ID '{0}' is configured twice in DOCKTORNET_CF_ZONE_ID and DOCKTORNET_CF_EXTRA_ZONE_IDS"
    )]
    DuplicateZoneId(String),
    #[error("DOCKTORNET_DB_PATH must be absolute, e.g. /data/docktornet.db; got '{0}'")]
    RelativeDbPath(String),
    #[error("DOCKTORNET_DB_PATH must name a file, e.g. /data/docktornet.db; got '{0}'")]
    DbPathNotAFile(String),
}

impl ServerConfig {
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_map(std::env::vars().collect())
    }

    pub fn from_map(env: HashMap<String, String>) -> Result<Self, ConfigError> {
        let required = |k: &'static str| env.get(k).cloned().ok_or(ConfigError::Missing(k));

        let listen = required("DOCKTORNET_LISTEN")?;
        let secret = required("DOCKTORNET_SECRET")?;
        validate_shared_secret(&secret)?;
        let dry_run = parse_bool_opt(env.get("DOCKTORNET_DRY_RUN"), "DOCKTORNET_DRY_RUN", true)?;
        let adopt_existing = parse_bool_opt(
            env.get("DOCKTORNET_ADOPT_EXISTING"),
            "DOCKTORNET_ADOPT_EXISTING",
            false,
        )?;
        let allow_ephemeral_db = parse_bool_opt(
            env.get("DOCKTORNET_ALLOW_EPHEMERAL_DB"),
            "DOCKTORNET_ALLOW_EPHEMERAL_DB",
            false,
        )?;
        let db_path = DbConfig::from_map(&env)?.db_path;
        let full_resync_interval = match env.get("DOCKTORNET_FULL_RESYNC_INTERVAL") {
            Some(value) => {
                humantime::parse_duration(value).map_err(|_| ConfigError::InvalidDuration {
                    name: "DOCKTORNET_FULL_RESYNC_INTERVAL",
                    value: value.clone(),
                })?
            }
            None => Duration::from_secs(3600),
        };

        Ok(Self {
            listen,
            secret: secret.into(),
            db_path,
            allow_ephemeral_db,
            dry_run,
            adopt_existing,
            gatus_config_dir: PathBuf::from(required("DOCKTORNET_GATUS_CONFIG_DIR")?),
            full_resync_interval,
            npm: NpmConfig {
                url: parse_url(required("DOCKTORNET_NPM_URL")?, "DOCKTORNET_NPM_URL")?,
                user: required("DOCKTORNET_NPM_USER")?,
                password: required("DOCKTORNET_NPM_PASSWORD")?.into(),
            },
            cloudflare: parse_cloudflare_config(
                required("DOCKTORNET_CF_API_TOKEN")?,
                required("DOCKTORNET_CF_ZONE_ID")?,
                env.get("DOCKTORNET_CF_EXTRA_ZONE_IDS").map(String::as_str),
            )?,
            cloudflare_api_url: parse_cloudflare_api_url(
                env.get("DOCKTORNET_CF_API_URL")
                    .cloned()
                    .unwrap_or_else(|| CLOUDFLARE_API_URL.to_string()),
            )?,
            caddy: parse_caddy_config(&env)?,
        })
    }
}

/// The database settings alone, for a command that needs nothing else.
#[derive(Debug, Clone)]
pub struct DbConfig {
    pub db_path: PathBuf,
}

impl DbConfig {
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_map(&std::env::vars().collect())
    }

    pub fn from_map(env: &HashMap<String, String>) -> Result<Self, ConfigError> {
        // A relative path resolves against the image's working directory,
        // which is the container layer: every recreate would start empty.
        let db_path = PathBuf::from(
            env.get("DOCKTORNET_DB_PATH")
                .ok_or(ConfigError::Missing("DOCKTORNET_DB_PATH"))?,
        );
        if !db_path.is_absolute() {
            return Err(ConfigError::RelativeDbPath(
                db_path.to_string_lossy().into_owned(),
            ));
        }
        if db_path.as_os_str().as_encoded_bytes().ends_with(b"/") || db_path.file_name().is_none() {
            return Err(ConfigError::DbPathNotAFile(
                db_path.to_string_lossy().into_owned(),
            ));
        }
        Ok(Self { db_path })
    }
}

fn parse_bool_opt(
    value: Option<&String>,
    name: &'static str,
    default: bool,
) -> Result<bool, ConfigError> {
    match value {
        None => Ok(default),
        Some(value) => parse_bool(value, name),
    }
}

fn parse_bool(value: &str, name: &'static str) -> Result<bool, ConfigError> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Ok(true),
        "false" | "0" | "no" => Ok(false),
        _ => Err(ConfigError::InvalidBool {
            name,
            value: value.to_string(),
        }),
    }
}

fn parse_url(value: String, name: &'static str) -> Result<Url, ConfigError> {
    let url = Url::parse(&value).map_err(|_| ConfigError::InvalidUrl {
        name,
        value: value.clone(),
    })?;

    match url.scheme() {
        "http" | "https" => Ok(url),
        _ => Err(ConfigError::InvalidUrl { name, value }),
    }
}

fn parse_caddy_config(env: &HashMap<String, String>) -> Result<Option<CaddyConfig>, ConfigError> {
    let Some(admin_url) = env.get("DOCKTORNET_CADDY_ADMIN_URL") else {
        return Ok(None);
    };
    let admin_url = parse_url(admin_url.clone(), "DOCKTORNET_CADDY_ADMIN_URL")?;
    let anchor_id = env
        .get("DOCKTORNET_CADDY_ANCHOR_ID")
        .cloned()
        .unwrap_or_else(|| DEFAULT_CADDY_ANCHOR_ID.to_string());
    // The id is one segment of an admin API path.
    if anchor_id.is_empty() || anchor_id.contains('/') {
        return Err(ConfigError::InvalidCaddyAnchorId(anchor_id));
    }
    Ok(Some(CaddyConfig {
        admin_url,
        anchor_id,
    }))
}

/// The Cloudflare settings. `extra` is a comma-separated list of zone IDs;
/// whitespace around an entry is ignored, and an empty value or entry adds
/// nothing. No zone ID may appear twice, the default included.
fn parse_cloudflare_config(
    api_token: String,
    zone_id: String,
    extra: Option<&str>,
) -> Result<CloudflareConfig, ConfigError> {
    let zone_id = zone_id.trim().to_string();
    if zone_id.is_empty() {
        return Err(ConfigError::Missing("DOCKTORNET_CF_ZONE_ID"));
    }
    let mut extra_zone_ids: Vec<String> = Vec::new();
    for id in extra.unwrap_or_default().split(',').map(str::trim) {
        if id.is_empty() {
            continue;
        }
        if id == zone_id || extra_zone_ids.iter().any(|seen| seen == id) {
            return Err(ConfigError::DuplicateZoneId(id.to_string()));
        }
        extra_zone_ids.push(id.to_string());
    }
    Ok(CloudflareConfig {
        api_token: api_token.into(),
        zone_id,
        extra_zone_ids,
    })
}

/// Like [`parse_url`], but the path must be the v4 API root.  Cloudflare
/// answers 404 off that path, and the client reads a 404 on delete as "already
/// gone", so a bare host would make every DNS deletion a silent no-op.
fn parse_cloudflare_api_url(value: String) -> Result<Url, ConfigError> {
    const NAME: &str = "DOCKTORNET_CF_API_URL";
    let url = parse_url(value.clone(), NAME)?;
    if url.path().trim_end_matches('/').ends_with("/client/v4") {
        Ok(url)
    } else {
        Err(ConfigError::InvalidUrl { name: NAME, value })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn happy_path() {
        let c = ServerConfig::from_map(env(&[
            ("DOCKTORNET_LISTEN", "0.0.0.0:5363"),
            ("DOCKTORNET_SECRET", SECRET),
            ("DOCKTORNET_DB_PATH", "/data/x.db"),
            ("DOCKTORNET_GATUS_CONFIG_DIR", "/etc/gatus/config"),
            ("DOCKTORNET_NPM_URL", "http://npm:81"),
            ("DOCKTORNET_NPM_USER", "admin@example.com"),
            ("DOCKTORNET_NPM_PASSWORD", "pw"),
            ("DOCKTORNET_CF_API_TOKEN", "token"),
            ("DOCKTORNET_CF_ZONE_ID", "zone"),
        ]))
        .unwrap();
        assert_eq!(c.listen, "0.0.0.0:5363");
        assert_eq!(c.db_path, PathBuf::from("/data/x.db"));
        assert!(c.dry_run);
        assert!(!c.adopt_existing);
        assert_eq!(c.gatus_config_dir, PathBuf::from("/etc/gatus/config"));
        assert_eq!(c.npm.url.as_str(), "http://npm:81/");
        assert_eq!(c.cloudflare.zone_id, "zone");
    }

    #[test]
    fn missing_var() {
        let err = ServerConfig::from_map(env(&[])).unwrap_err();
        match err {
            ConfigError::Missing(v) => assert_eq!(v, "DOCKTORNET_LISTEN"),
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn parses_integration_config_with_safe_defaults() {
        let c = ServerConfig::from_map(env(&[
            ("DOCKTORNET_LISTEN", "0.0.0.0:5363"),
            ("DOCKTORNET_SECRET", SECRET),
            ("DOCKTORNET_DB_PATH", "/data/x.db"),
            ("DOCKTORNET_GATUS_CONFIG_DIR", "/etc/gatus/config"),
            ("DOCKTORNET_NPM_URL", "http://npm:81"),
            ("DOCKTORNET_NPM_USER", "admin@example.com"),
            ("DOCKTORNET_NPM_PASSWORD", "pw"),
            ("DOCKTORNET_CF_API_TOKEN", "token"),
            ("DOCKTORNET_CF_ZONE_ID", "zone"),
        ]))
        .unwrap();

        assert!(c.dry_run);
        assert!(!c.adopt_existing);
        assert_eq!(c.gatus_config_dir, PathBuf::from("/etc/gatus/config"));
        assert_eq!(c.npm.url.as_str(), "http://npm:81/");
        assert_eq!(c.cloudflare.zone_id, "zone");
    }

    #[test]
    fn parses_explicit_write_flags() {
        let c = ServerConfig::from_map(env(&[
            ("DOCKTORNET_LISTEN", "0.0.0.0:5363"),
            ("DOCKTORNET_SECRET", SECRET),
            ("DOCKTORNET_DB_PATH", "/data/x.db"),
            ("DOCKTORNET_DRY_RUN", "false"),
            ("DOCKTORNET_ADOPT_EXISTING", "true"),
            ("DOCKTORNET_GATUS_CONFIG_DIR", "/etc/gatus/config"),
            ("DOCKTORNET_NPM_URL", "http://npm:81"),
            ("DOCKTORNET_NPM_USER", "admin@example.com"),
            ("DOCKTORNET_NPM_PASSWORD", "pw"),
            ("DOCKTORNET_CF_API_TOKEN", "token"),
            ("DOCKTORNET_CF_ZONE_ID", "zone"),
        ]))
        .unwrap();

        assert!(!c.dry_run);
        assert!(c.adopt_existing);
    }

    #[test]
    fn rejects_invalid_bool() {
        let err = ServerConfig::from_map(env(&[
            ("DOCKTORNET_LISTEN", "0.0.0.0:5363"),
            ("DOCKTORNET_SECRET", SECRET),
            ("DOCKTORNET_DB_PATH", "/data/x.db"),
            ("DOCKTORNET_DRY_RUN", "maybe"),
            ("DOCKTORNET_GATUS_CONFIG_DIR", "/etc/gatus/config"),
            ("DOCKTORNET_NPM_URL", "http://npm:81"),
            ("DOCKTORNET_NPM_USER", "admin@example.com"),
            ("DOCKTORNET_NPM_PASSWORD", "pw"),
            ("DOCKTORNET_CF_API_TOKEN", "token"),
            ("DOCKTORNET_CF_ZONE_ID", "zone"),
        ]))
        .unwrap_err();

        match err {
            ConfigError::InvalidBool { name, value } => {
                assert_eq!(name, "DOCKTORNET_DRY_RUN");
                assert_eq!(value, "maybe");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn rejects_invalid_url() {
        let err = ServerConfig::from_map(env(&[
            ("DOCKTORNET_LISTEN", "0.0.0.0:5363"),
            ("DOCKTORNET_SECRET", SECRET),
            ("DOCKTORNET_DB_PATH", "/data/x.db"),
            ("DOCKTORNET_GATUS_CONFIG_DIR", "/etc/gatus/config"),
            ("DOCKTORNET_NPM_URL", "not a url"),
            ("DOCKTORNET_NPM_USER", "admin@example.com"),
            ("DOCKTORNET_NPM_PASSWORD", "pw"),
            ("DOCKTORNET_CF_API_TOKEN", "token"),
            ("DOCKTORNET_CF_ZONE_ID", "zone"),
        ]))
        .unwrap_err();

        match err {
            ConfigError::InvalidUrl { name, value } => {
                assert_eq!(name, "DOCKTORNET_NPM_URL");
                assert_eq!(value, "not a url");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn full_resync_interval_defaults_to_one_hour() {
        let c = ServerConfig::from_map(env(&[
            ("DOCKTORNET_LISTEN", "0.0.0.0:5363"),
            ("DOCKTORNET_SECRET", SECRET),
            ("DOCKTORNET_DB_PATH", "/data/x.db"),
            ("DOCKTORNET_GATUS_CONFIG_DIR", "/etc/gatus/config"),
            ("DOCKTORNET_NPM_URL", "http://npm:81"),
            ("DOCKTORNET_NPM_USER", "admin@example.com"),
            ("DOCKTORNET_NPM_PASSWORD", "pw"),
            ("DOCKTORNET_CF_API_TOKEN", "token"),
            ("DOCKTORNET_CF_ZONE_ID", "zone"),
        ]))
        .unwrap();
        assert_eq!(c.full_resync_interval, Duration::from_secs(3600));
    }

    #[test]
    fn full_resync_interval_parses_humantime() {
        let c = ServerConfig::from_map(env(&[
            ("DOCKTORNET_LISTEN", "0.0.0.0:5363"),
            ("DOCKTORNET_SECRET", SECRET),
            ("DOCKTORNET_DB_PATH", "/data/x.db"),
            ("DOCKTORNET_GATUS_CONFIG_DIR", "/etc/gatus/config"),
            ("DOCKTORNET_NPM_URL", "http://npm:81"),
            ("DOCKTORNET_NPM_USER", "admin@example.com"),
            ("DOCKTORNET_NPM_PASSWORD", "pw"),
            ("DOCKTORNET_CF_API_TOKEN", "token"),
            ("DOCKTORNET_CF_ZONE_ID", "zone"),
            ("DOCKTORNET_FULL_RESYNC_INTERVAL", "15m"),
        ]))
        .unwrap();
        assert_eq!(c.full_resync_interval, Duration::from_secs(900));
    }

    #[test]
    fn rejects_invalid_full_resync_interval() {
        let err = ServerConfig::from_map(env(&[
            ("DOCKTORNET_LISTEN", "0.0.0.0:5363"),
            ("DOCKTORNET_SECRET", SECRET),
            ("DOCKTORNET_DB_PATH", "/data/x.db"),
            ("DOCKTORNET_GATUS_CONFIG_DIR", "/etc/gatus/config"),
            ("DOCKTORNET_NPM_URL", "http://npm:81"),
            ("DOCKTORNET_NPM_USER", "admin@example.com"),
            ("DOCKTORNET_NPM_PASSWORD", "pw"),
            ("DOCKTORNET_CF_API_TOKEN", "token"),
            ("DOCKTORNET_CF_ZONE_ID", "zone"),
            ("DOCKTORNET_FULL_RESYNC_INTERVAL", "soonish"),
        ]))
        .unwrap_err();
        match err {
            ConfigError::InvalidDuration { name, value } => {
                assert_eq!(name, "DOCKTORNET_FULL_RESYNC_INTERVAL");
                assert_eq!(value, "soonish");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn rejects_weak_secrets() {
        let changeme_40 = format!("{}CHANGEME{}", "a".repeat(16), "b".repeat(16));
        for secret in ["", "s", "changeme", "changeme-please", changeme_40.as_str()] {
            let err = ServerConfig::from_map(env(&[
                ("DOCKTORNET_LISTEN", "0.0.0.0:5363"),
                ("DOCKTORNET_SECRET", secret),
                ("DOCKTORNET_DB_PATH", "/data/x.db"),
                ("DOCKTORNET_GATUS_CONFIG_DIR", "/etc/gatus/config"),
                ("DOCKTORNET_NPM_URL", "http://npm:81"),
                ("DOCKTORNET_NPM_USER", "admin@example.com"),
                ("DOCKTORNET_NPM_PASSWORD", "pw"),
                ("DOCKTORNET_CF_API_TOKEN", "token"),
                ("DOCKTORNET_CF_ZONE_ID", "zone"),
            ]))
            .unwrap_err();

            let message = err.to_string();
            assert!(
                message.contains("DOCKTORNET_SECRET") && message.contains("openssl rand -hex 32"),
                "expected a weak-secret error for {secret:?}, got {message}"
            );
        }
    }

    #[test]
    fn debug_output_redacts_secrets() {
        let c = ServerConfig::from_map(env(&[
            ("DOCKTORNET_LISTEN", "0.0.0.0:5363"),
            ("DOCKTORNET_SECRET", SECRET),
            ("DOCKTORNET_DB_PATH", "/data/x.db"),
            ("DOCKTORNET_GATUS_CONFIG_DIR", "/etc/gatus/config"),
            ("DOCKTORNET_NPM_URL", "http://npm:81"),
            ("DOCKTORNET_NPM_USER", "admin@example.com"),
            ("DOCKTORNET_NPM_PASSWORD", "npm-password-value"),
            ("DOCKTORNET_CF_API_TOKEN", "cf-token-value"),
            ("DOCKTORNET_CF_ZONE_ID", "zone"),
        ]))
        .unwrap();

        for printed in [
            format!("{c:?}"),
            format!("{c:#?}"),
            format!("{:?}", c.npm),
            format!("{:?}", c.cloudflare),
        ] {
            for value in [SECRET, "npm-password-value", "cf-token-value"] {
                assert!(!printed.contains(value), "{value:?} leaked into {printed}");
            }
        }
        assert!(format!("{c:?}").contains("admin@example.com"));
    }

    #[test]
    fn cloudflare_api_url_defaults_to_the_public_api() {
        let c = ServerConfig::from_map(env(&[
            ("DOCKTORNET_LISTEN", "0.0.0.0:5363"),
            ("DOCKTORNET_SECRET", SECRET),
            ("DOCKTORNET_DB_PATH", "/data/x.db"),
            ("DOCKTORNET_GATUS_CONFIG_DIR", "/etc/gatus/config"),
            ("DOCKTORNET_NPM_URL", "http://npm:81"),
            ("DOCKTORNET_NPM_USER", "admin@example.com"),
            ("DOCKTORNET_NPM_PASSWORD", "pw"),
            ("DOCKTORNET_CF_API_TOKEN", "token"),
            ("DOCKTORNET_CF_ZONE_ID", "zone"),
        ]))
        .unwrap();
        assert_eq!(
            c.cloudflare_api_url.as_str(),
            "https://api.cloudflare.com/client/v4"
        );
    }

    #[test]
    fn cloudflare_api_url_can_point_at_a_stub() {
        let c = ServerConfig::from_map(env(&[
            ("DOCKTORNET_LISTEN", "0.0.0.0:5363"),
            ("DOCKTORNET_SECRET", SECRET),
            ("DOCKTORNET_DB_PATH", "/data/x.db"),
            ("DOCKTORNET_GATUS_CONFIG_DIR", "/etc/gatus/config"),
            ("DOCKTORNET_NPM_URL", "http://npm:81"),
            ("DOCKTORNET_NPM_USER", "admin@example.com"),
            ("DOCKTORNET_NPM_PASSWORD", "pw"),
            ("DOCKTORNET_CF_API_TOKEN", "token"),
            ("DOCKTORNET_CF_ZONE_ID", "zone"),
            ("DOCKTORNET_CF_API_URL", "http://cf-stub:8080/client/v4"),
        ]))
        .unwrap();
        assert_eq!(
            c.cloudflare_api_url.as_str(),
            "http://cf-stub:8080/client/v4"
        );
    }

    #[test]
    fn rejects_invalid_cloudflare_api_url() {
        let err = ServerConfig::from_map(env(&[
            ("DOCKTORNET_LISTEN", "0.0.0.0:5363"),
            ("DOCKTORNET_SECRET", SECRET),
            ("DOCKTORNET_DB_PATH", "/data/x.db"),
            ("DOCKTORNET_GATUS_CONFIG_DIR", "/etc/gatus/config"),
            ("DOCKTORNET_NPM_URL", "http://npm:81"),
            ("DOCKTORNET_NPM_USER", "admin@example.com"),
            ("DOCKTORNET_NPM_PASSWORD", "pw"),
            ("DOCKTORNET_CF_API_TOKEN", "token"),
            ("DOCKTORNET_CF_ZONE_ID", "zone"),
            ("DOCKTORNET_CF_API_URL", "cf-stub:8080"),
        ]))
        .unwrap_err();

        match err {
            ConfigError::InvalidUrl { name, value } => {
                assert_eq!(name, "DOCKTORNET_CF_API_URL");
                assert_eq!(value, "cf-stub:8080");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn rejects_cloudflare_api_url_without_the_v4_path() {
        let err = ServerConfig::from_map(env(&[
            ("DOCKTORNET_LISTEN", "0.0.0.0:5363"),
            ("DOCKTORNET_SECRET", SECRET),
            ("DOCKTORNET_DB_PATH", "/data/x.db"),
            ("DOCKTORNET_GATUS_CONFIG_DIR", "/etc/gatus/config"),
            ("DOCKTORNET_NPM_URL", "http://npm:81"),
            ("DOCKTORNET_NPM_USER", "admin@example.com"),
            ("DOCKTORNET_NPM_PASSWORD", "pw"),
            ("DOCKTORNET_CF_API_TOKEN", "token"),
            ("DOCKTORNET_CF_ZONE_ID", "zone"),
            ("DOCKTORNET_CF_API_URL", "https://api.cloudflare.com"),
        ]))
        .unwrap_err();

        match err {
            ConfigError::InvalidUrl { name, value } => {
                assert_eq!(name, "DOCKTORNET_CF_API_URL");
                assert_eq!(value, "https://api.cloudflare.com");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    /// The required variables plus `extra`.
    fn required_env_with(extra: &[(&str, &str)]) -> HashMap<String, String> {
        let mut pairs = vec![
            ("DOCKTORNET_LISTEN", "0.0.0.0:5363"),
            ("DOCKTORNET_SECRET", SECRET),
            ("DOCKTORNET_DB_PATH", "/data/x.db"),
            ("DOCKTORNET_GATUS_CONFIG_DIR", "/etc/gatus/config"),
            ("DOCKTORNET_NPM_URL", "http://npm:81"),
            ("DOCKTORNET_NPM_USER", "admin@example.com"),
            ("DOCKTORNET_NPM_PASSWORD", "pw"),
            ("DOCKTORNET_CF_API_TOKEN", "token"),
            ("DOCKTORNET_CF_ZONE_ID", "zone"),
        ];
        pairs.extend_from_slice(extra);
        env(&pairs)
    }

    #[test]
    fn caddy_is_off_without_an_admin_url() {
        let c =
            ServerConfig::from_map(required_env_with(&[("DOCKTORNET_CADDY_ANCHOR_ID", "edge")]))
                .unwrap();
        assert!(c.caddy.is_none());
    }

    #[test]
    fn caddy_anchor_id_defaults_to_docktornet() {
        let c = ServerConfig::from_map(required_env_with(&[(
            "DOCKTORNET_CADDY_ADMIN_URL",
            "http://caddy:2019",
        )]))
        .unwrap();
        let caddy = c.caddy.unwrap();
        assert_eq!(caddy.admin_url.as_str(), "http://caddy:2019/");
        assert_eq!(caddy.anchor_id, "docktornet");
    }

    #[test]
    fn caddy_anchor_id_can_be_set() {
        let c = ServerConfig::from_map(required_env_with(&[
            ("DOCKTORNET_CADDY_ADMIN_URL", "http://caddy:2019"),
            ("DOCKTORNET_CADDY_ANCHOR_ID", "edge"),
        ]))
        .unwrap();
        assert_eq!(c.caddy.unwrap().anchor_id, "edge");
    }

    #[test]
    fn rejects_invalid_caddy_config() {
        let err = ServerConfig::from_map(required_env_with(&[(
            "DOCKTORNET_CADDY_ADMIN_URL",
            "caddy:2019",
        )]))
        .unwrap_err();
        assert!(
            matches!(
                err,
                ConfigError::InvalidUrl {
                    name: "DOCKTORNET_CADDY_ADMIN_URL",
                    ..
                }
            ),
            "{err:?}"
        );

        for bad in ["", "a/b"] {
            let err = ServerConfig::from_map(required_env_with(&[
                ("DOCKTORNET_CADDY_ADMIN_URL", "http://caddy:2019"),
                ("DOCKTORNET_CADDY_ANCHOR_ID", bad),
            ]))
            .unwrap_err();
            assert!(
                matches!(err, ConfigError::InvalidCaddyAnchorId(ref v) if v == bad),
                "{bad:?}: {err:?}"
            );
        }
    }

    #[test]
    fn rejects_relative_db_path() {
        let err = ServerConfig::from_map(env(&[
            ("DOCKTORNET_LISTEN", "0.0.0.0:5363"),
            ("DOCKTORNET_SECRET", SECRET),
            ("DOCKTORNET_DB_PATH", "data/docktornet.db"),
            ("DOCKTORNET_GATUS_CONFIG_DIR", "/etc/gatus/config"),
            ("DOCKTORNET_NPM_URL", "http://npm:81"),
            ("DOCKTORNET_NPM_USER", "admin@example.com"),
            ("DOCKTORNET_NPM_PASSWORD", "pw"),
            ("DOCKTORNET_CF_API_TOKEN", "token"),
            ("DOCKTORNET_CF_ZONE_ID", "zone"),
        ]))
        .unwrap_err();

        assert_eq!(
            err.to_string(),
            "DOCKTORNET_DB_PATH must be absolute, e.g. /data/docktornet.db; got 'data/docktornet.db'"
        );
    }

    #[test]
    fn rejects_db_path_naming_a_directory() {
        let err = ServerConfig::from_map(env(&[
            ("DOCKTORNET_LISTEN", "0.0.0.0:5363"),
            ("DOCKTORNET_SECRET", SECRET),
            ("DOCKTORNET_DB_PATH", "/data/"),
            ("DOCKTORNET_GATUS_CONFIG_DIR", "/etc/gatus/config"),
            ("DOCKTORNET_NPM_URL", "http://npm:81"),
            ("DOCKTORNET_NPM_USER", "admin@example.com"),
            ("DOCKTORNET_NPM_PASSWORD", "pw"),
            ("DOCKTORNET_CF_API_TOKEN", "token"),
            ("DOCKTORNET_CF_ZONE_ID", "zone"),
        ]))
        .unwrap_err();

        assert_eq!(
            err.to_string(),
            "DOCKTORNET_DB_PATH must name a file, e.g. /data/docktornet.db; got '/data/'"
        );
    }

    #[test]
    fn rejects_non_http_npm_url() {
        let err = ServerConfig::from_map(env(&[
            ("DOCKTORNET_LISTEN", "0.0.0.0:5363"),
            ("DOCKTORNET_SECRET", SECRET),
            ("DOCKTORNET_DB_PATH", "/data/x.db"),
            ("DOCKTORNET_GATUS_CONFIG_DIR", "/etc/gatus/config"),
            ("DOCKTORNET_NPM_URL", "file:///tmp/npm"),
            ("DOCKTORNET_NPM_USER", "admin@example.com"),
            ("DOCKTORNET_NPM_PASSWORD", "pw"),
            ("DOCKTORNET_CF_API_TOKEN", "token"),
            ("DOCKTORNET_CF_ZONE_ID", "zone"),
        ]))
        .unwrap_err();

        match err {
            ConfigError::InvalidUrl { name, value } => {
                assert_eq!(name, "DOCKTORNET_NPM_URL");
                assert_eq!(value, "file:///tmp/npm");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn db_config_reads_the_database_path_alone() {
        let c = DbConfig::from_map(&env(&[("DOCKTORNET_DB_PATH", "/data/x.db")])).unwrap();
        assert_eq!(c.db_path, PathBuf::from("/data/x.db"));

        assert!(matches!(
            DbConfig::from_map(&env(&[])),
            Err(ConfigError::Missing("DOCKTORNET_DB_PATH"))
        ));
        assert!(matches!(
            DbConfig::from_map(&env(&[("DOCKTORNET_DB_PATH", "x.db")])),
            Err(ConfigError::RelativeDbPath(_))
        ));
        assert!(matches!(
            DbConfig::from_map(&env(&[("DOCKTORNET_DB_PATH", "/data/")])),
            Err(ConfigError::DbPathNotAFile(_))
        ));
    }

    fn with_extra_zones(extra: Option<&str>) -> Result<ServerConfig, ConfigError> {
        let mut pairs = vec![
            ("DOCKTORNET_LISTEN", "0.0.0.0:5363"),
            ("DOCKTORNET_SECRET", SECRET),
            ("DOCKTORNET_DB_PATH", "/data/x.db"),
            ("DOCKTORNET_GATUS_CONFIG_DIR", "/etc/gatus/config"),
            ("DOCKTORNET_NPM_URL", "http://npm:81"),
            ("DOCKTORNET_NPM_USER", "admin@example.com"),
            ("DOCKTORNET_NPM_PASSWORD", "pw"),
            ("DOCKTORNET_CF_API_TOKEN", "token"),
            ("DOCKTORNET_CF_ZONE_ID", "zone-a"),
        ];
        if let Some(extra) = extra {
            pairs.push(("DOCKTORNET_CF_EXTRA_ZONE_IDS", extra));
        }
        ServerConfig::from_map(env(&pairs))
    }

    #[test]
    fn extra_zone_ids_are_optional_and_may_be_empty() {
        for extra in [None, Some(""), Some(" , ,")] {
            let c = with_extra_zones(extra).unwrap();
            assert!(c.cloudflare.extra_zone_ids.is_empty(), "{extra:?}");
            assert_eq!(c.cloudflare.zone_ids().collect::<Vec<_>>(), ["zone-a"]);
        }
    }

    #[test]
    fn a_blank_default_zone_id_is_refused() {
        let mut env_map = env(&[
            ("DOCKTORNET_LISTEN", "0.0.0.0:5363"),
            ("DOCKTORNET_SECRET", SECRET),
            ("DOCKTORNET_DB_PATH", "/data/x.db"),
            ("DOCKTORNET_GATUS_CONFIG_DIR", "/etc/gatus/config"),
            ("DOCKTORNET_NPM_URL", "http://npm:81"),
            ("DOCKTORNET_NPM_USER", "admin@example.com"),
            ("DOCKTORNET_NPM_PASSWORD", "pw"),
            ("DOCKTORNET_CF_API_TOKEN", "token"),
        ]);
        env_map.insert("DOCKTORNET_CF_ZONE_ID".into(), "  ".into());
        assert!(matches!(
            ServerConfig::from_map(env_map),
            Err(ConfigError::Missing("DOCKTORNET_CF_ZONE_ID"))
        ));
    }

    #[test]
    fn extra_zone_ids_ignore_whitespace_around_entries() {
        let c = with_extra_zones(Some(" zone-b ,zone-c,, ")).unwrap();
        assert_eq!(c.cloudflare.extra_zone_ids, ["zone-b", "zone-c"]);
        assert_eq!(
            c.cloudflare.zone_ids().collect::<Vec<_>>(),
            ["zone-a", "zone-b", "zone-c"]
        );
    }

    #[test]
    fn a_zone_id_listed_twice_is_refused_naming_it() {
        for (extra, twice) in [("zone-b, zone-b", "zone-b"), ("zone-b,zone-a", "zone-a")] {
            match with_extra_zones(Some(extra)) {
                Err(err @ ConfigError::DuplicateZoneId(_)) => {
                    assert!(err.to_string().contains(&format!("'{twice}'")), "{err}");
                }
                other => panic!("{extra}: expected a duplicate zone error, got {other:?}"),
            }
        }
    }
}
