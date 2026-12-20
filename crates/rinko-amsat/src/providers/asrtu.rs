//! ASRTU-1 commanded repeater state, parsed separately from AMSAT observations.

use crate::identity::SatTarget;
use crate::naming::ModeClass;
use crate::overlay::{
    OverlayEntry, OverlayPayload, OverlayProvider, OverlaySource, TargetedOverlay,
};
use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDateTime, Utc};
use reqwest::Client;
use serde_json::Value;
use std::time::Duration;

/// Satellite designator this provider reports on.
const ASRTU_BASE: &str = "AO-123";

/// The AO-123 payload carrying the repeater is its voice transponder.
const ASRTU_CLASS: ModeClass = ModeClass::Voice;

/// CTCSS enable register value meaning "repeater on".
const CTCSS_ON_VALUE: &str = "0x5A";

const MAX_RETRIES: u32 = 3;
const RETRY_DELAY_SECONDS: u64 = 2;
const REQUEST_TIMEOUT_SECONDS: u64 = 30;

/// Polls the ASRTU-1 telemetry endpoint.
pub struct AsrtuProvider {
    api_url: reqwest::Url,
    client: Client,
}

impl AsrtuProvider {
    /// Build a provider for the given endpoint.
    ///
    /// Returns [`None`] when the URL is absent or blank, so an unconfigured
    /// deployment simply has no ASRTU overlay rather than a broken one.
    pub fn new(api_url: Option<&str>) -> Option<Self> {
        let api_url = reqwest::Url::parse(api_url?.trim()).ok()?;
        if !matches!(api_url.scheme(), "http" | "https") {
            return None;
        }

        let client = Client::builder()
            .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECONDS))
            .build()
            .ok()?;

        Some(Self { api_url, client })
    }

    /// Fetch and parse the current repeater state, retrying transient failures.
    async fn fetch_state(&self) -> Result<RepeaterState> {
        let mut last_error = None;

        for attempt in 1..=MAX_RETRIES {
            if attempt > 1 {
                tokio::time::sleep(Duration::from_secs(RETRY_DELAY_SECONDS * attempt as u64)).await;
            }

            match self.fetch_once().await {
                Ok(state) => return Ok(state),
                Err(e) => {
                    tracing::warn!(
                        "ASRTU telemetry attempt {}/{} failed: {}",
                        attempt,
                        MAX_RETRIES,
                        e
                    );
                    last_error = Some(e);
                }
            }
        }

        Err(last_error.unwrap_or_else(|| anyhow::anyhow!("ASRTU telemetry failed")))
    }

    /// One request/parse round trip.
    async fn fetch_once(&self) -> Result<RepeaterState> {
        let response = self
            .client
            .get(self.api_url.clone())
            .send()
            .await
            .context("sending ASRTU telemetry request")?;

        if !response.status().is_success() {
            return Err(anyhow::anyhow!(
                "ASRTU telemetry HTTP {}",
                response.status()
            ));
        }

        let body = response
            .text()
            .await
            .context("reading ASRTU telemetry body")?;

        let json = unwrap_callback(&body)?;
        extract_repeater_state(&json, Utc::now())
    }
}

impl OverlayProvider for AsrtuProvider {
    fn source(&self) -> OverlaySource {
        OverlaySource::Asrtu
    }

    async fn poll(&self) -> Result<Vec<TargetedOverlay>> {
        let state = self.fetch_state().await?;

        let payload = OverlayPayload::CommandedState {
            on: state.repeater_on,
            detail: format!("CTCSS={}", state.ctcss_value),
        };
        Ok(vec![TargetedOverlay {
            target: SatTarget::base_class(ASRTU_BASE, Some(ASRTU_CLASS)),
            overlay: OverlayEntry::new(self.source(), &payload, state.observed_at, None)?,
        }])
    }
}

/// Parsed repeater telemetry.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RepeaterState {
    /// Raw CTCSS register value, kept for the overlay detail string.
    ctcss_value: String,
    /// Whether the repeater is commanded on.
    repeater_on: bool,
    /// When the telemetry server received the frame.
    observed_at: DateTime<Utc>,
}

/// Strip the `data_callback(...)` wrapper and parse the JSON inside.
///
/// Bare JSON is accepted too, so the endpoint can drop the wrapper without breaking
/// this provider.
fn unwrap_callback(raw: &str) -> Result<Value> {
    let trimmed = raw.trim().trim_end_matches(';').trim();

    let json_str = if let Some(callback) = trimmed.strip_prefix("data_callback") {
        callback
            .trim_start()
            .strip_prefix('(')
            .and_then(|body| body.strip_suffix(')'))
            .context("ASRTU payload has malformed callback parentheses")?
    } else {
        trimmed
    };

    serde_json::from_str(json_str).context("parsing ASRTU telemetry JSON")
}

/// Locate the CTCSS enable point and derive the repeater state.
fn extract_repeater_state(root: &Value, now: DateTime<Utc>) -> Result<RepeaterState> {
    let sat_name = root
        .get("sat")
        .and_then(|v| v.as_str())
        .unwrap_or("ASRTU-1");

    let data = root
        .get("data")
        .and_then(|v| v.as_object())
        .context("ASRTU payload missing data object")?;

    // Prefer the block named by `sat`, but fall back to the sole block present:
    // the endpoint has been observed to disagree with itself about the name.
    let block = data
        .get(sat_name)
        .or_else(|| {
            if data.len() == 1 {
                data.values().next()
            } else {
                None
            }
        })
        .and_then(|v| v.as_object())
        .context("ASRTU payload missing telemetry block")?;

    for (label, item) in block {
        // Match on the stable English code name, with the localised label as a
        // fallback for older payloads.
        let code = item
            .get("english_code_name")
            .and_then(|v| v.as_str())
            .unwrap_or_default();

        let is_ctcss = code.eq_ignore_ascii_case("ctcss_en")
            || (label.contains("CTCSS") && label.contains('使'));

        if !is_ctcss {
            continue;
        }

        // `f_text` carries the hex form; fall back to the numeric field.
        let ctcss_value = item
            .get("f_text")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                item.get("f_double")
                    .and_then(Value::as_number)
                    .map(ToString::to_string)
            })
            .filter(|s| !s.is_empty())
            .context("ASRTU CTCSS value is empty")?;

        let observed_at = item
            .get("server_receive_time")
            .and_then(|v| v.as_str())
            .and_then(parse_server_time)
            .unwrap_or(now);

        return Ok(RepeaterState {
            repeater_on: ctcss_value.eq_ignore_ascii_case(CTCSS_ON_VALUE)
                || ctcss_value.parse::<f64>().ok() == Some(90.0),
            ctcss_value,
            observed_at,
        });
    }

    Err(anyhow::anyhow!(
        "ASRTU payload contains no CTCSS enable telemetry"
    ))
}

/// Parse the endpoint's `YYYY-MM-DD HH:MM:SS` timestamp, which is UTC.
fn parse_server_time(raw: &str) -> Option<DateTime<Utc>> {
    NaiveDateTime::parse_from_str(raw.trim(), "%Y-%m-%d %H:%M:%S")
        .ok()
        .map(|naive| naive.and_utc())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::SatKey;
    use crate::registry::{RetirePolicy, SatRegistry};

    fn now() -> DateTime<Utc> {
        "2026-02-20T15:00:00Z".parse().unwrap()
    }

    /// A representative payload, trimmed from a real capture.
    fn payload(ctcss: &str) -> String {
        format!(
            r#"data_callback({{"sat":"ASRTU-1","data":{{"ASRTU-1":{{"CTCSS使能":{{"full_code_name":"TTC-C1","f_double":90,"f_text":"{ctcss}","server_receive_time":"2026-02-20 14:41:25","english_code_name":"ctcss_en"}}}}}}}})"#
        )
    }

    #[test]
    fn unwraps_jsonp_envelope() {
        let json = unwrap_callback(&payload("0x5A")).expect("should unwrap");
        assert_eq!(json["sat"], "ASRTU-1");
    }

    #[test]
    fn accepts_bare_json() {
        let json = unwrap_callback(r#"{"sat":"X","data":{}}"#).expect("bare JSON is valid");
        assert_eq!(json["sat"], "X");
    }

    #[test]
    fn rejects_malformed_envelope() {
        assert!(unwrap_callback("data_callback").is_err());
        assert!(unwrap_callback("not json at all").is_err());
    }

    #[test]
    fn reads_repeater_on() {
        let json = unwrap_callback(&payload("0x5A")).unwrap();
        let state = extract_repeater_state(&json, now()).expect("should parse");
        assert!(state.repeater_on);
        assert_eq!(state.ctcss_value, "0x5A");
    }

    #[test]
    fn reads_repeater_off() {
        let json = unwrap_callback(&payload("0x00")).unwrap();
        let state = extract_repeater_state(&json, now()).unwrap();
        assert!(!state.repeater_on);
    }

    #[test]
    fn parses_server_timestamp_as_utc() {
        let json = unwrap_callback(&payload("0x5A")).unwrap();
        let state = extract_repeater_state(&json, now()).unwrap();
        assert_eq!(
            state.observed_at,
            "2026-02-20T14:41:25Z".parse::<DateTime<Utc>>().unwrap()
        );
    }

    /// Older payloads lacked `english_code_name`; the localised label must still work.
    #[test]
    fn falls_back_to_localised_label() {
        let raw = r#"{"sat":"ASRTU-1","data":{"ASRTU-1":{"CTCSS使能":{"f_text":"0x5A","server_receive_time":"2026-02-20 14:41:25"}}}}"#;
        let json = unwrap_callback(raw).unwrap();
        let state = extract_repeater_state(&json, now()).unwrap();
        assert!(state.repeater_on);
    }

    /// The block name is allowed to disagree with the `sat` field.
    #[test]
    fn tolerates_mismatched_block_name() {
        let raw = r#"{"sat":"ASRTU-1","data":{"SOMETHING-ELSE":{"x":{"english_code_name":"ctcss_en","f_text":"0x5A"}}}}"#;
        let json = unwrap_callback(raw).unwrap();
        assert!(extract_repeater_state(&json, now()).is_ok());
    }

    #[test]
    fn accepts_numeric_ctcss_and_uses_fixed_time_when_the_timestamp_is_missing() {
        let raw = r#"{"data":{"ASRTU-1":{"x":{"english_code_name":"ctcss_en","f_double":90.0}}}}"#;
        let state = extract_repeater_state(&unwrap_callback(raw).unwrap(), now()).unwrap();
        assert!(state.repeater_on);
        assert_eq!(state.observed_at, now());
    }

    #[test]
    fn errors_when_ctcss_absent() {
        let raw = r#"{"sat":"ASRTU-1","data":{"ASRTU-1":{"other":{"english_code_name":"vbat","f_text":"3600"}}}}"#;
        let json = unwrap_callback(raw).unwrap();
        assert!(extract_repeater_state(&json, now()).is_err());
    }

    /// An unconfigured deployment must yield no provider rather than a broken one.
    #[test]
    fn requires_a_configured_url() {
        assert!(AsrtuProvider::new(None).is_none());
        assert!(AsrtuProvider::new(Some("   ")).is_none());
        assert!(AsrtuProvider::new(Some("https://example.invalid/api")).is_some());
    }

    /// The regression that made the old integration useless: the provider's target
    /// must resolve to the same key the real upstream label produces.
    #[test]
    fn target_matches_the_real_satellite_key() {
        let mut registry = SatRegistry::new();
        registry.reconcile_upstream(
            &["AO-123_[FM]".into(), "AO-123_[SSTV]".into()],
            None,
            RetirePolicy::default(),
            now(),
        );

        let from_provider = registry
            .resolve_target(&SatTarget::base_class(ASRTU_BASE, Some(ASRTU_CLASS)))
            .expect("the AO-123 voice payload exists");
        assert_eq!(from_provider, SatKey::from_label("AO-123_[FM]"));
        // And explicitly *not* what the old code assumed.
        assert_ne!(from_provider, SatKey::from_label("AO-123"));
    }
}
