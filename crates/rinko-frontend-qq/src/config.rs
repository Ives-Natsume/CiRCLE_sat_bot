use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use reqwest::Url;
use serde::Deserialize;

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AckMode {
    #[serde(rename = "http_200")]
    Http200,
    #[default]
    #[serde(rename = "http_204")]
    Http204,
    #[serde(rename = "op12_json")]
    Op12Json,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MediaUploadMode {
    Url,
    #[default]
    GetMediaMultipart,
}

#[derive(Clone, Deserialize)]
#[serde(default)]
pub struct QqConfig {
    pub app_id: String,
    pub client_secret: String,
    pub api_base_url: String,
    pub token_url: String,
    pub ack_mode: AckMode,
    pub media_upload_mode: MediaUploadMode,
    pub state_dir: PathBuf,
    pub backend_grpc_url: String,
    pub frontend_id: String,
    pub listen_host: IpAddr,
    pub listen_port: u16,
    pub webhook_path: String,
    pub signature_max_age_secs: u64,
    pub reply_window_secs: u64,
    pub request_timeout_secs: u64,
    pub max_media_bytes: usize,
    pub inbox_capacity: u32,
}

impl Default for QqConfig {
    fn default() -> Self {
        Self {
            app_id: String::new(),
            client_secret: String::new(),
            api_base_url: "https://api.bot.qq.com".into(),
            token_url: "https://bots.qq.com/app/getAppAccessToken".into(),
            ack_mode: AckMode::default(),
            media_upload_mode: MediaUploadMode::default(),
            state_dir: "./var/qq-state".into(),
            backend_grpc_url: "http://127.0.0.1:50051".into(),
            frontend_id: "qq-primary".into(),
            listen_host: IpAddr::from([127, 0, 0, 1]),
            listen_port: 3110,
            webhook_path: "/webhook".into(),
            signature_max_age_secs: 300,
            reply_window_secs: 300,
            request_timeout_secs: 8,
            max_media_bytes: 2 * 1024 * 1024,
            inbox_capacity: 1024,
        }
    }
}

impl QqConfig {
    pub fn listen_addr(&self) -> SocketAddr {
        SocketAddr::new(self.listen_host, self.listen_port)
    }

    pub fn request_timeout(&self) -> Duration {
        Duration::from_secs(self.request_timeout_secs)
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            valid_identifier(&self.app_id),
            "invalid frontends.qq.app_id"
        );
        ensure!(
            !self.client_secret.is_empty() && self.client_secret.trim() == self.client_secret,
            "invalid frontends.qq.client_secret"
        );
        ensure!(
            valid_identifier(&self.frontend_id),
            "invalid frontends.qq.frontend_id"
        );
        ensure!(
            !self.state_dir.as_os_str().is_empty(),
            "frontends.qq.state_dir is empty"
        );
        ensure!(
            self.listen_port != 0,
            "frontends.qq.listen_port must be nonzero"
        );
        ensure!(
            self.webhook_path.starts_with('/')
                && self.webhook_path != "/healthz"
                && self
                    .webhook_path
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"/-._".contains(&byte)),
            "frontends.qq.webhook_path must be a literal route"
        );
        for (name, value) in [
            ("api_base_url", &self.api_base_url),
            ("token_url", &self.token_url),
            ("backend_grpc_url", &self.backend_grpc_url),
        ] {
            let url =
                parse_http_url(value).with_context(|| format!("invalid frontends.qq.{name}"))?;
            ensure!(
                url.query().is_none(),
                "frontends.qq.{name} must not contain a query"
            );
            if name == "backend_grpc_url" {
                ensure!(
                    url.path() == "/",
                    "frontends.qq.backend_grpc_url must be an origin"
                );
            }
        }
        ensure!(
            (1..=3600).contains(&self.signature_max_age_secs),
            "invalid signature_max_age_secs"
        );
        ensure!(
            (1..=3600).contains(&self.reply_window_secs),
            "invalid reply_window_secs"
        );
        ensure!(
            (1..=30).contains(&self.request_timeout_secs),
            "invalid request_timeout_secs"
        );
        ensure!(
            (1..=20 * 1024 * 1024).contains(&self.max_media_bytes),
            "invalid max_media_bytes"
        );
        ensure!(self.inbox_capacity != 0, "inbox_capacity must be nonzero");
        Ok(())
    }
}

pub(crate) fn parse_http_url(value: &str) -> Result<Url> {
    if let Ok(url) = Url::parse(value)
        && matches!(url.scheme(), "http" | "https")
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
    {
        return Ok(url);
    }
    bail!("expected an HTTP(S) URL without credentials or a fragment")
}

fn valid_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
}

#[derive(Clone, Deserialize)]
#[serde(default)]
pub struct LoggingConfig {
    pub level: String,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: "info".into(),
        }
    }
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct Frontends {
    pub qq: QqConfig,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct FileConfig {
    pub frontends: Frontends,
    pub logging: LoggingConfig,
}

impl FileConfig {
    pub fn load(default_path: impl AsRef<Path>) -> Result<Self> {
        let path = std::env::var_os("RINKO_CONFIG")
            .map(PathBuf::from)
            .unwrap_or_else(|| default_path.as_ref().to_owned());
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("reading configuration from {}", path.display()))?;
        let mut config: Self = toml::from_str(&raw).map_err(|error: toml::de::Error| {
            // TOML errors normally include a source line which could contain a secret.
            match error.span() {
                Some(span) => {
                    anyhow::anyhow!("invalid TOML in {} at byte {}", path.display(), span.start)
                }
                None => anyhow::anyhow!("invalid TOML in {}", path.display()),
            }
        })?;
        config.apply_env(|key| std::env::var(key).ok())?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            matches!(
                self.logging.level.to_ascii_lowercase().as_str(),
                "trace" | "debug" | "info" | "warn" | "error"
            ),
            "invalid logging.level"
        );
        self.frontends.qq.validate()
    }

    fn apply_env(&mut self, var: impl Fn(&str) -> Option<String>) -> Result<()> {
        let qq = &mut self.frontends.qq;
        macro_rules! override_value {
            ($field:ident, $name:literal) => {
                if let Some(value) = var(concat!("RINKO_QQ_", $name)) {
                    qq.$field = value
                        .parse()
                        .ok()
                        .context(concat!("invalid RINKO_QQ_", $name))?;
                }
            };
        }
        override_value!(app_id, "APP_ID");
        override_value!(client_secret, "CLIENT_SECRET");
        override_value!(api_base_url, "API_BASE_URL");
        override_value!(token_url, "TOKEN_URL");
        override_value!(backend_grpc_url, "BACKEND_GRPC_URL");
        override_value!(frontend_id, "FRONTEND_ID");
        override_value!(listen_host, "LISTEN_HOST");
        override_value!(listen_port, "LISTEN_PORT");
        override_value!(webhook_path, "WEBHOOK_PATH");
        override_value!(signature_max_age_secs, "SIGNATURE_MAX_AGE_SECS");
        override_value!(reply_window_secs, "REPLY_WINDOW_SECS");
        override_value!(request_timeout_secs, "REQUEST_TIMEOUT_SECS");
        override_value!(max_media_bytes, "MAX_MEDIA_BYTES");
        override_value!(inbox_capacity, "INBOX_CAPACITY");
        if let Some(path) = var("RINKO_QQ_STATE_DIR").or_else(|| var("STATE_DIRECTORY")) {
            qq.state_dir = path.into();
        }
        if let Some(value) = var("RINKO_QQ_ACK_MODE") {
            qq.ack_mode = match value.as_str() {
                "http_200" => AckMode::Http200,
                "http_204" => AckMode::Http204,
                "op12_json" => AckMode::Op12Json,
                _ => bail!("invalid RINKO_QQ_ACK_MODE"),
            };
        }
        if let Some(value) = var("RINKO_QQ_MEDIA_UPLOAD_MODE") {
            qq.media_upload_mode = match value.as_str() {
                "url" => MediaUploadMode::Url,
                "get_media_multipart" => MediaUploadMode::GetMediaMultipart,
                _ => bail!("invalid RINKO_QQ_MEDIA_UPLOAD_MODE"),
            };
        }
        if let Some(level) = var("RINKO_LOG_LEVEL") {
            self.logging.level = level;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_uses_grpc_for_media_without_a_public_url() {
        let example = include_str!("../../../config/rinko.example.toml");
        let config: FileConfig = toml::from_str(example).unwrap();
        assert_eq!(
            config.frontends.qq.media_upload_mode,
            MediaUploadMode::GetMediaMultipart
        );
    }

    #[test]
    fn shared_toml_and_overrides() {
        let mut config: FileConfig = toml::from_str(
            r#"
            [backend]
            unrelated = true
            [logging]
            level = "warn"
            [frontends.qq]
            app_id = "bot"
            client_secret = "test-only"
            ack_mode = "op12_json"
            media_upload_mode = "url"
        "#,
        )
        .unwrap();
        assert_eq!(config.frontends.qq.ack_mode, AckMode::Op12Json);
        config
            .apply_env(|key| match key {
                "RINKO_QQ_ACK_MODE" => Some("http_200".into()),
                "RINKO_QQ_STATE_DIR" => Some("/tmp/qq-inbox".into()),
                "STATE_DIRECTORY" => Some("/tmp/systemd-qq".into()),
                "RINKO_QQ_LISTEN_PORT" => Some("3111".into()),
                "RINKO_LOG_LEVEL" => Some("debug".into()),
                _ => None,
            })
            .unwrap();
        config.validate().unwrap();
        assert_eq!(config.frontends.qq.ack_mode, AckMode::Http200);
        assert_eq!(config.frontends.qq.media_upload_mode, MediaUploadMode::Url);
        assert_eq!(config.frontends.qq.state_dir, Path::new("/tmp/qq-inbox"));
        assert_eq!(config.frontends.qq.listen_addr().port(), 3111);
        assert_eq!(config.logging.level, "debug");
    }

    #[test]
    fn rejects_invalid_credentials_and_addresses_without_echoing_values() {
        let mut qq = QqConfig {
            app_id: "bot".into(),
            ..QqConfig::default()
        };
        assert!(qq.validate().is_err());
        qq.client_secret = "test-only".into();
        qq.api_base_url = "https://test-user:credential@example.invalid".into();
        let error = format!("{:#}", qq.validate().unwrap_err());
        assert!(!error.contains("credential@"));
    }
}
