use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use md5::Md5;
use reqwest::header::{AUTHORIZATION, HeaderValue, RETRY_AFTER};
use reqwest::{Client, RequestBuilder, StatusCode, Url};
use serde::Deserialize;
use serde_json::{Value, json};
use sha1::Sha1;
use sha2::Digest;
use tokio::sync::Mutex;

use crate::config::{QqConfig, parse_http_url};
use crate::inbox::{Delivery, ReplyTo, Target};

const MAX_INLINE_WAIT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    Permission,
    Expired,
    Duplicate,
    Retryable,
    Rejected,
}

#[derive(Clone, Copy, Debug)]
pub struct ApiError {
    pub kind: ErrorKind,
    pub status: Option<StatusCode>,
    pub code: Option<i64>,
    pub retry_after: Option<Duration>,
}

impl ApiError {
    fn new(kind: ErrorKind) -> Self {
        Self {
            kind,
            status: None,
            code: None,
            retry_after: None,
        }
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "QQ request {:?} (HTTP {:?}, code {:?})",
            self.kind, self.status, self.code
        )
    }
}

impl std::error::Error for ApiError {}

type Result<T> = std::result::Result<T, ApiError>;

#[derive(Clone)]
pub struct QqApi {
    client: Client,
    base: Url,
    token_url: Url,
    credentials: Arc<Credentials>,
    token: Arc<Mutex<TokenState>>,
}

struct Credentials {
    app_id: String,
    secret: String,
}

#[derive(Default)]
struct TokenState {
    current: Option<Token>,
    failure: Option<(Instant, ApiError)>,
}

struct Token {
    authorization: HeaderValue,
    expires_at: Instant,
    refresh_at: Instant,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Number {
    Integer(u64),
    String(String),
}

impl Number {
    fn get(self) -> Option<u64> {
        match self {
            Self::Integer(value) => Some(value),
            Self::String(value) => value.parse().ok(),
        }
    }
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    expires_in: Number,
}

#[derive(Deserialize)]
struct PreparedUpload {
    upload_id: String,
    block_size: Number,
    parts: Vec<Part>,
}

#[derive(Deserialize)]
struct Part {
    index: usize,
    presigned_url: String,
}

impl QqApi {
    pub fn new(config: &QqConfig) -> anyhow::Result<Self> {
        config.validate()?;
        let client = Client::builder()
            .timeout(config.request_timeout())
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            client,
            base: parse_http_url(&config.api_base_url)?,
            token_url: parse_http_url(&config.token_url)?,
            credentials: Arc::new(Credentials {
                app_id: config.app_id.clone(),
                secret: config.client_secret.clone(),
            }),
            token: Arc::new(Mutex::new(TokenState::default())),
        })
    }

    /// Prefetch (or renew) the shared credential without exposing its value.
    pub async fn ensure_token(&self) -> Result<()> {
        self.authorization().await.map(|_| ())
    }

    async fn authorization(&self) -> Result<HeaderValue> {
        // Waiting callers recheck the cache after a single in-flight refresh.
        let mut state = self.token.lock().await;
        let now = Instant::now();
        if let Some(token) = &state.current
            && token.refresh_at > now
        {
            return Ok(token.authorization.clone());
        }
        if let Some((until, error)) = state.failure
            && until > now
        {
            return usable_token(&state).ok_or(error);
        }

        match self.fetch_token().await {
            Ok(token) => {
                let authorization = token.authorization.clone();
                state.current = Some(token);
                state.failure = None;
                Ok(authorization)
            }
            Err(error) => {
                let wait = error
                    .retry_after
                    .unwrap_or(Duration::from_secs(2))
                    .clamp(Duration::from_secs(1), Duration::from_secs(300));
                state.failure = Some((Instant::now() + wait, error));
                usable_token(&state).ok_or(error)
            }
        }
    }

    async fn fetch_token(&self) -> Result<Token> {
        let value = self
            .request(|| {
                self.client.post(self.token_url.clone()).json(&json!({
                    "appId": self.credentials.app_id, "clientSecret": self.credentials.secret,
                }))
            })
            .await?;
        let response: TokenResponse =
            serde_json::from_value(value).map_err(|_| ApiError::new(ErrorKind::Rejected))?;
        let seconds = response
            .expires_in
            .get()
            .filter(|&seconds| seconds != 0)
            .ok_or_else(|| ApiError::new(ErrorKind::Rejected))?;
        if response.access_token.trim().is_empty() {
            return Err(ApiError::new(ErrorKind::Rejected));
        }
        let mut authorization = HeaderValue::from_str(&format!("QQBot {}", response.access_token))
            .map_err(|_| ApiError::new(ErrorKind::Rejected))?;
        authorization.set_sensitive(true);
        let now = Instant::now();
        let duration = Duration::from_secs(seconds);
        let expires_at = now
            .checked_add(duration)
            .ok_or_else(|| ApiError::new(ErrorKind::Rejected))?;
        let lead = (duration / 10).min(Duration::from_secs(60));
        Ok(Token {
            authorization,
            expires_at,
            refresh_at: expires_at - lead,
        })
    }

    pub(crate) async fn send(
        &self,
        target: &Target,
        reply_to: &ReplyTo,
        seq: u32,
        delivery: &Delivery,
    ) -> Result<()> {
        let mut body = match delivery {
            Delivery::Text { content, .. } => json!({"msg_type": 0, "content": content}),
            Delivery::Image { file_info } => {
                json!({"msg_type": 7, "media": {"file_info": file_info}})
            }
        };
        body[reply_to.field()] = json!(reply_to.id());
        if matches!(reply_to, ReplyTo::Message(_)) {
            body["msg_seq"] = json!(seq);
        }
        self.post(target, "messages", &body).await?;
        Ok(())
    }

    pub(crate) async fn upload_url(&self, target: &Target, url: &str) -> Result<String> {
        let url = parse_http_url(url).map_err(|_| ApiError::new(ErrorKind::Rejected))?;
        let response = self
            .post(
                target,
                "files",
                &json!({
                    "file_type": 1, "url": url.as_str(), "srv_send_msg": false,
                }),
            )
            .await?;
        file_info(&response)
    }

    /// Use QQ's presigned-part protocol with bytes fetched from GetMedia.
    pub(crate) async fn upload_parts(
        &self,
        target: &Target,
        bytes: &[u8],
        mime_type: &str,
    ) -> Result<String> {
        let file_name = match mime_type {
            "image/png" => "status.png",
            "image/jpeg" => "status.jpg",
            _ => return Err(ApiError::new(ErrorKind::Rejected)),
        };
        let md5 = hex::encode(Md5::digest(bytes));
        let value = self
            .post(
                target,
                "upload_prepare",
                &json!({
                    "file_type": 1, "file_size": bytes.len().to_string(), "file_name": file_name,
                    "md5": md5, "sha1": hex::encode(Sha1::digest(bytes)),
                    "md5_10m": hex::encode(Md5::digest(&bytes[..bytes.len().min(10_002_432)])),
                }),
            )
            .await?;
        let mut upload: PreparedUpload =
            serde_json::from_value(value).map_err(|_| ApiError::new(ErrorKind::Rejected))?;
        let block_size = upload
            .block_size
            .get()
            .and_then(|num| usize::try_from(num).ok())
            .filter(|&num| num != 0)
            .ok_or_else(|| ApiError::new(ErrorKind::Rejected))?;
        if bytes.is_empty()
            || upload.upload_id.is_empty()
            || upload.parts.len() != bytes.len().div_ceil(block_size)
        {
            return Err(ApiError::new(ErrorKind::Rejected));
        }
        upload.parts.sort_by_key(|part| part.index);
        for (index, (part, chunk)) in upload
            .parts
            .iter()
            .zip(bytes.chunks(block_size))
            .enumerate()
        {
            if index != part.index {
                return Err(ApiError::new(ErrorKind::Rejected));
            }
            let url = parse_http_url(&part.presigned_url)
                .map_err(|_| ApiError::new(ErrorKind::Rejected))?;
            if url.scheme() != "https" && url.origin() != self.base.origin() {
                return Err(ApiError::new(ErrorKind::Rejected));
            }
            // Presigned URLs authorize this PUT; QQBot credentials stay on QQ API calls.
            self.request(|| self.client.put(url.clone()).body(chunk.to_vec()))
                .await?;
            self.post(
                target,
                "upload_part_finish",
                &json!({
                    "upload_id": upload.upload_id, "part_index": index,
                    "block_size": chunk.len().to_string(), "md5": hex::encode(Md5::digest(chunk)),
                }),
            )
            .await?;
        }
        let value = self.post(target, "files", &json!({
            "file_type": 1, "file_name": file_name, "upload_id": upload.upload_id, "srv_send_msg": false,
        })).await?;
        file_info(&value)
    }

    async fn post(&self, target: &Target, method: &str, body: &Value) -> Result<Value> {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .map_err(|_| ApiError::new(ErrorKind::Rejected))?
            .pop_if_empty()
            .extend(["v2", target.resource(), target.id(), method]);
        let token = self.authorization().await?;
        let response = self
            .request(|| {
                self.client
                    .post(url.clone())
                    .header(AUTHORIZATION, token.clone())
                    .json(body)
            })
            .await;
        if response
            .as_ref()
            .is_err_and(|error| error.status == Some(StatusCode::UNAUTHORIZED))
        {
            let mut state = self.token.lock().await;
            if state
                .current
                .as_ref()
                .is_some_and(|current| current.authorization == token)
            {
                state.current = None;
            }
        }
        response
    }

    async fn request(&self, build: impl Fn() -> RequestBuilder) -> Result<Value> {
        for attempt in 0..=2 {
            let response = build().send().await.map_err(|err| {
                tracing::warn!(
                    timeout = err.is_timeout(),
                    connect = err.is_connect(),
                    "QQ HTTP request transport error: {}",
                    err
                );
                ApiError::new(ErrorKind::Retryable)
            })?;
            let status = response.status();
            let wait = response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|header| header.to_str().ok())
                .and_then(retry_after);
            let bytes = response
                .bytes()
                .await
                .map_err(|_| ApiError::new(ErrorKind::Retryable))?;
            let decoded = if bytes.is_empty() {
                Ok(Value::Null)
            } else {
                serde_json::from_slice(&bytes)
            };
            let code = decoded.as_ref().ok().and_then(business_code);
            let kind = classify(status, code);
            let rate_limited = !matches!(
                kind,
                ErrorKind::Permission | ErrorKind::Expired | ErrorKind::Duplicate
            ) && (status == StatusCode::TOO_MANY_REQUESTS
                || matches!(code, Some(22009 | 40034100)));
            if rate_limited {
                let delay = wait.unwrap_or(Duration::from_millis(250 << attempt));
                if attempt < 2 && delay <= MAX_INLINE_WAIT {
                    tokio::time::sleep(delay).await;
                    continue;
                }
                return Err(ApiError {
                    kind: ErrorKind::Retryable,
                    status: Some(status),
                    code,
                    retry_after: Some(delay),
                });
            }
            if !status.is_success() || code.is_some() {
                let message = decoded
                    .as_ref()
                    .ok()
                    .and_then(|v| {
                        v.get("message")
                            .or_else(|| v.get("msg"))
                            .or_else(|| v.get("err_msg"))
                            .and_then(Value::as_str)
                    })
                    .unwrap_or("");
                let trace_id = decoded
                    .as_ref()
                    .ok()
                    .and_then(|v| v.get("trace_id").and_then(Value::as_str))
                    .unwrap_or("");
                tracing::warn!(
                    ?kind,
                    %status,
                    ?code,
                    message,
                    trace_id,
                    "QQ API returned non-success response"
                );
                return Err(ApiError {
                    kind,
                    status: Some(status),
                    code,
                    retry_after: None,
                });
            }
            // A storage PUT can succeed with an XML body. Authenticated JSON
            // callers validate the fields they need from the decoded response.
            return Ok(decoded.unwrap_or(Value::Null));
        }
        unreachable!("all HTTP outcomes return or retry within the bounded loop")
    }
}

fn usable_token(state: &TokenState) -> Option<HeaderValue> {
    state
        .current
        .as_ref()
        .filter(|token| token.expires_at > Instant::now())
        .map(|token| token.authorization.clone())
}

fn file_info(value: &Value) -> Result<String> {
    value["file_info"]
        .as_str()
        .filter(|info| !info.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| ApiError::new(ErrorKind::Rejected))
}

fn business_code(value: &Value) -> Option<i64> {
    ["code", "err_code", "retcode"].into_iter().find_map(|key| {
        let value = &value[key];
        value
            .as_i64()
            .or_else(|| value.as_str()?.parse().ok())
            .filter(|&code| code != 0)
    })
}

fn retry_after(value: &str) -> Option<Duration> {
    if let Ok(seconds) = value.parse() {
        return Some(Duration::from_secs(seconds));
    }
    let date = DateTime::parse_from_rfc2822(value).ok()?;
    Some(
        (date.with_timezone(&Utc) - Utc::now())
            .to_std()
            .unwrap_or_default(),
    )
}

fn classify(status: StatusCode, code: Option<i64>) -> ErrorKind {
    match code {
        Some(304103 | 40034005 | 40034026 | 40034128) => ErrorKind::Expired,
        Some(40054005) => ErrorKind::Duplicate,
        Some(
            304004 | 304036 | 304064 | 40034024 | 40034025 | 40034027 | 40034105 | 40054002
            | 40054003 | 850018,
        ) => ErrorKind::Permission,
        _ if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) => {
            ErrorKind::Permission
        }
        _ if status.is_server_error() || matches!(status, StatusCode::REQUEST_TIMEOUT) => {
            ErrorKind::Retryable
        }
        _ => ErrorKind::Rejected,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_and_expiry_are_terminal_even_when_http_is_successful() {
        assert_eq!(classify(StatusCode::OK, Some(40034005)), ErrorKind::Expired);
        assert_eq!(
            classify(StatusCode::OK, Some(40034105)),
            ErrorKind::Permission
        );
        assert_eq!(
            classify(StatusCode::BAD_REQUEST, Some(40054005)),
            ErrorKind::Duplicate
        );
        assert_eq!(
            classify(StatusCode::SERVICE_UNAVAILABLE, None),
            ErrorKind::Retryable
        );
        assert_eq!(retry_after("2"), Some(Duration::from_secs(2)));
        assert_eq!(business_code(&json!({"err_code":"304103"})), Some(304103));
    }
}
