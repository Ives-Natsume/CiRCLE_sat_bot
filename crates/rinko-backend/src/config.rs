use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// Top-level file wrapper so multiple processes can share one `rinko.toml`
/// while each process only deserializes its own section.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BackendFileConfig {
    #[serde(default)]
    pub logging: LoggingConfig,
    #[serde(default)]
    pub backend: BackendConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoggingConfig {
    #[serde(default = "default_log_level")]
    pub level: String,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: default_log_level(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackendConfig {
    #[serde(default = "default_state_dir")]
    pub state_dir: PathBuf,
    #[serde(default = "default_cache_dir")]
    pub cache_dir: PathBuf,
    #[serde(default = "default_assets_dir")]
    pub assets_dir: PathBuf,
    #[serde(default)]
    pub grpc: GrpcListenConfig,
    #[serde(default)]
    pub media_http: MediaHttpConfig,
    #[serde(default)]
    pub amsat: AmsatConfig,
    #[serde(default)]
    pub intel: IntelConfig,
}

impl Default for BackendConfig {
    fn default() -> Self {
        Self {
            state_dir: default_state_dir(),
            cache_dir: default_cache_dir(),
            assets_dir: default_assets_dir(),
            grpc: GrpcListenConfig::default(),
            media_http: MediaHttpConfig::default(),
            amsat: AmsatConfig::default(),
            intel: IntelConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GrpcListenConfig {
    #[serde(default = "default_loopback")]
    pub host: String,
    #[serde(default = "default_grpc_port")]
    pub port: u16,
}

impl Default for GrpcListenConfig {
    fn default() -> Self {
        Self {
            host: default_loopback(),
            port: default_grpc_port(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaHttpConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_loopback")]
    pub host: String,
    #[serde(default = "default_media_port")]
    pub port: u16,
    #[serde(default)]
    pub public_base_url: Option<String>,
}

impl Default for MediaHttpConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            host: default_loopback(),
            port: default_media_port(),
            public_base_url: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AmsatConfig {
    #[serde(default = "default_refresh_interval_secs")]
    pub refresh_interval_secs: u64,
    #[serde(default = "default_report_retention_hours")]
    pub report_retention_hours: i64,
    #[serde(default = "default_retire_after_hours")]
    pub retire_after_hours: i64,
    #[serde(default = "default_retire_min_misses")]
    pub retire_min_consecutive_misses: u32,
    #[serde(default)]
    pub asrtu_api_url: Option<String>,
}

impl Default for AmsatConfig {
    fn default() -> Self {
        Self {
            refresh_interval_secs: default_refresh_interval_secs(),
            report_retention_hours: default_report_retention_hours(),
            retire_after_hours: default_retire_after_hours(),
            retire_min_consecutive_misses: default_retire_min_misses(),
            asrtu_api_url: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntelConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_x_feed_url")]
    pub x_feed_base_url: String,
    #[serde(default)]
    pub x_feed_read_token_file: Option<PathBuf>,
    #[serde(default = "default_intel_poll_secs")]
    pub poll_interval_secs: u64,
    #[serde(default)]
    pub allowed_handles: Vec<String>,
}

impl Default for IntelConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            x_feed_base_url: default_x_feed_url(),
            x_feed_read_token_file: None,
            poll_interval_secs: default_intel_poll_secs(),
            allowed_handles: Vec::new(),
        }
    }
}

impl BackendFileConfig {
    /// Load configuration from `$RINKO_CONFIG` or the given default path,
    /// apply environment variable overrides, and validate all invariants.
    pub fn load(default_path: impl AsRef<Path>) -> Result<Self> {
        let path = std::env::var("RINKO_CONFIG")
            .map(PathBuf::from)
            .unwrap_or_else(|_| default_path.as_ref().to_path_buf());
        Self::load_from_path(&path)
    }

    pub fn load_from_path(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read config file '{}'", path.display()))?;
        let mut cfg: Self = toml::from_str(&raw)
            .with_context(|| format!("failed to parse config file '{}'", path.display()))?;
        cfg.apply_env_overrides()?;
        cfg.validate()?;
        Ok(cfg)
    }

    fn apply_env_overrides(&mut self) -> Result<()> {
        if let Ok(level) = std::env::var("RINKO_LOG_LEVEL") {
            self.logging.level = level;
        }
        if let Ok(dir) = std::env::var("RINKO_BACKEND_STATE_DIR") {
            self.backend.state_dir = PathBuf::from(dir);
        } else if let Ok(dir) = std::env::var("STATE_DIRECTORY") {
            // systemd StateDirectory= integration
            self.backend.state_dir = PathBuf::from(dir);
        }
        if let Ok(dir) = std::env::var("RINKO_BACKEND_CACHE_DIR") {
            self.backend.cache_dir = PathBuf::from(dir);
        } else if let Ok(dir) = std::env::var("CACHE_DIRECTORY") {
            // systemd CacheDirectory= integration
            self.backend.cache_dir = PathBuf::from(dir);
        }
        if let Ok(dir) = std::env::var("RINKO_BACKEND_ASSETS_DIR") {
            self.backend.assets_dir = PathBuf::from(dir);
        }
        if let Ok(host) = std::env::var("RINKO_BACKEND_GRPC_HOST") {
            self.backend.grpc.host = host;
        }
        if let Ok(port) = std::env::var("RINKO_BACKEND_GRPC_PORT") {
            self.backend.grpc.port = port
                .parse()
                .context("RINKO_BACKEND_GRPC_PORT must be a valid u16")?;
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<()> {
        let valid_levels = ["trace", "debug", "info", "warn", "error"];
        if !valid_levels.contains(&self.logging.level.to_ascii_lowercase().as_str()) {
            bail!(
                "invalid logging.level '{}', expected one of {:?}",
                self.logging.level,
                valid_levels
            );
        }
        if self.backend.grpc.port == 0 {
            bail!("backend.grpc.port must be > 0");
        }
        if self.backend.media_http.enabled {
            if self.backend.media_http.port == 0 {
                bail!("backend.media_http.port must be > 0 when media_http is enabled");
            }
            if let Some(url) = &self.backend.media_http.public_base_url
                && !url.starts_with("https://")
                && !url.starts_with("http://")
            {
                bail!("backend.media_http.public_base_url must start with http:// or https://");
            }
        }
        if self.backend.amsat.refresh_interval_secs < 300 {
            bail!("backend.amsat.refresh_interval_secs must be >= 300");
        }
        if !(1..=720).contains(&self.backend.amsat.report_retention_hours) {
            bail!("backend.amsat.report_retention_hours must be in 1..=720");
        }
        if self.backend.amsat.retire_after_hours <= 0 {
            bail!("backend.amsat.retire_after_hours must be > 0");
        }
        if self.backend.amsat.retire_min_consecutive_misses == 0 {
            bail!("backend.amsat.retire_min_consecutive_misses must be >= 1");
        }
        if self.backend.intel.enabled && self.backend.intel.x_feed_read_token_file.is_none() {
            bail!("backend.intel.x_feed_read_token_file is required when intel is enabled");
        }
        Ok(())
    }
}

impl BackendConfig {
    pub fn db_path(&self) -> PathBuf {
        self.state_dir.join("rinko.db")
    }

    pub fn satellites_toml_path(&self) -> PathBuf {
        self.assets_dir.join("satellites.toml")
    }

    pub fn sat_svg_template_path(&self) -> PathBuf {
        self.assets_dir.join("sat_template.svg")
    }

    pub fn grpc_listen_addr(&self) -> String {
        format!("{}:{}", self.grpc.host, self.grpc.port)
    }
}

fn default_log_level() -> String {
    "info".to_string()
}
fn default_state_dir() -> PathBuf {
    PathBuf::from("./var/state")
}
fn default_cache_dir() -> PathBuf {
    PathBuf::from("./var/cache")
}
fn default_assets_dir() -> PathBuf {
    PathBuf::from("./assets")
}
fn default_loopback() -> String {
    "127.0.0.1".to_string()
}
fn default_grpc_port() -> u16 {
    50051
}
fn default_media_port() -> u16 {
    50080
}
fn default_refresh_interval_secs() -> u64 {
    900
}
fn default_report_retention_hours() -> i64 {
    48
}
fn default_retire_after_hours() -> i64 {
    72
}
fn default_retire_min_misses() -> u32 {
    3
}
fn default_x_feed_url() -> String {
    "http://127.0.0.1:5010".to_string()
}
fn default_intel_poll_secs() -> u64 {
    120
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    #[test]
    fn parses_example_config_and_derives_paths() {
        let mut f = NamedTempFile::new().unwrap();
        writeln!(
            f,
            r#"
[logging]
level = "debug"

[backend]
state_dir = "/srv/rinko/state"
cache_dir = "/srv/rinko/cache"
assets_dir = "/srv/rinko/assets"
"#
        )
        .unwrap();

        let cfg = BackendFileConfig::load_from_path(f.path()).unwrap();
        assert_eq!(cfg.logging.level, "debug");
        assert_eq!(
            cfg.backend.db_path(),
            PathBuf::from("/srv/rinko/state/rinko.db")
        );
        assert_eq!(
            cfg.backend.satellites_toml_path(),
            PathBuf::from("/srv/rinko/assets/satellites.toml")
        );
    }

    #[test]
    fn amsat_respects_api_limits_and_accepts_legacy_window_settings() {
        let mut cfg: BackendFileConfig = toml::from_str(
            "[backend.amsat]\ncold_start_hours = 24\ngap_fill_hours = 6\nincremental_hours = 2",
        )
        .unwrap();
        assert_eq!(cfg.backend.amsat.report_retention_hours, 48);
        cfg.backend.amsat.refresh_interval_secs = 299;
        assert!(cfg.validate().is_err());
        cfg.backend.amsat.refresh_interval_secs = 300;
        assert!(cfg.validate().is_ok());
        cfg.backend.amsat.report_retention_hours = 721;
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn rejects_invalid_config() {
        let mut cfg = BackendFileConfig::default();
        cfg.backend.amsat.retire_min_consecutive_misses = 0;
        assert!(cfg.validate().is_err());

        let mut cfg2 = BackendFileConfig::default();
        cfg2.logging.level = "verbose".into();
        assert!(cfg2.validate().is_err());
    }
}
