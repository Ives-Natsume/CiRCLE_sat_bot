//! Read-only AMSAT status and report endpoints.

use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use reqwest::{Client, ClientBuilder, RequestBuilder, StatusCode};
use scraper::{Html, Selector};
use serde::Deserialize;
use serde_json::Value;

use crate::{AmsatReport, ReportStatus, SatKey};

const AMSAT_STATUS_URL: &str = "https://status.amsat.org/";
const AMSAT_API_URL: &str = "https://status.amsat.org/api/v1/sat_info.php";
const REPORT_MAX_RETRIES: u32 = 2;
const LABEL_MAX_RETRIES: u32 = 3;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const USER_AGENT: &str = "RinkoBot/0.2 (+https://example.org)";

fn client_builder() -> ClientBuilder {
    Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .user_agent(USER_AGENT)
}

#[derive(Debug, Deserialize)]
struct RawReport {
    reported_time: String,
    callsign: String,
    report: String,
    grid_square: Option<String>,
}

impl RawReport {
    fn normalize(self) -> chrono::ParseResult<AmsatReport> {
        let reported_at = DateTime::parse_from_rfc3339(&self.reported_time)?.with_timezone(&Utc);
        let mut report = AmsatReport {
            callsign: self.callsign,
            reported_at,
            status: ReportStatus::from_str_lossy(&self.report),
            grid_square: self.grid_square.unwrap_or_default(),
        };
        report.normalize_fields();
        Ok(report)
    }
}

fn normalize_reports(reports: Vec<Value>) -> Vec<AmsatReport> {
    let count = reports.len();
    let normalized: Vec<_> = reports
        .into_iter()
        .filter_map(|row| {
            serde_json::from_value::<RawReport>(row)
                .ok()?
                .normalize()
                .ok()
        })
        .collect();
    if normalized.len() < count {
        tracing::warn!(
            discarded = count - normalized.len(),
            "discarded invalid AMSAT report rows"
        );
    }
    normalized
}

/// The outcome for one original registry target.
#[derive(Debug)]
pub struct ReportFetch {
    pub key: SatKey,
    pub api_name: String,
    pub result: Result<Vec<AmsatReport>>,
}

/// Poll targets in order with one client and a delay between requests.
/// Every target produces an outcome carrying its original key and API label.
pub async fn batch_fetch_satellites(
    targets: &[(SatKey, String)],
    hours: u64,
    delay_ms: u64,
) -> Vec<ReportFetch> {
    let client = match client_builder().build() {
        Ok(client) => client,
        Err(error) => {
            return targets
                .iter()
                .map(|(key, api_name)| ReportFetch {
                    key: key.clone(),
                    api_name: api_name.clone(),
                    result: Err(anyhow::anyhow!("building AMSAT client: {error}")),
                })
                .collect();
        }
    };
    fetch_batch(targets, delay_ms, |name| {
        let client = client.clone();
        let name = name.to_owned();
        async move { fetch_reports(&client, AMSAT_API_URL, &name, hours).await }
    })
    .await
}

async fn fetch_batch<F, Fut>(
    targets: &[(SatKey, String)],
    delay_ms: u64,
    mut fetch: F,
) -> Vec<ReportFetch>
where
    F: FnMut(&str) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<AmsatReport>>>,
{
    let mut results = Vec::with_capacity(targets.len());
    for (index, (key, api_name)) in targets.iter().enumerate() {
        if index != 0 && delay_ms != 0 {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
        let result = fetch(api_name).await;
        results.push(ReportFetch {
            key: key.clone(),
            api_name: api_name.clone(),
            result,
        });
    }
    results
}

async fn fetch_reports(
    client: &Client,
    endpoint: &str,
    name: &str,
    hours: u64,
) -> Result<Vec<AmsatReport>> {
    retry(name, REPORT_MAX_RETRIES, Duration::from_secs(2), || {
        let request = report_request(client, endpoint, name, hours);
        async move {
            let response = request.send().await?.error_for_status()?;
            let reports = response.json().await.context("decoding AMSAT reports")?;
            Ok(normalize_reports(reports))
        }
    })
    .await
    .with_context(|| format!("fetching AMSAT reports for {name}"))
}

fn report_request(client: &Client, endpoint: &str, name: &str, hours: u64) -> RequestBuilder {
    client
        .get(endpoint)
        .query(&[("name", name), ("hours", &hours.to_string())])
}

fn is_permanent_status(status: StatusCode) -> bool {
    status.is_client_error()
        && status != StatusCode::REQUEST_TIMEOUT
        && status != StatusCode::TOO_MANY_REQUESTS
}

async fn retry<T, F, Fut>(
    target: &str,
    max_retries: u32,
    backoff: Duration,
    mut fetch_once: F,
) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    for attempt in 1..=max_retries {
        match fetch_once().await {
            Err(error) => {
                if error
                    .downcast_ref::<reqwest::Error>()
                    .and_then(reqwest::Error::status)
                    .is_some_and(is_permanent_status)
                {
                    return Err(error);
                }
                tracing::warn!(%target, attempt, %error, "AMSAT request failed; retrying");
            }
            ok => return ok,
        }
        tokio::time::sleep(backoff * attempt).await;
    }
    fetch_once().await
}

/// Fetches the live catalogue without touching curated configuration or disk.
#[derive(Debug, Clone)]
pub struct SatelliteScraper {
    client: Client,
}

impl Default for SatelliteScraper {
    fn default() -> Self {
        Self {
            client: client_builder().build().expect("building AMSAT client"),
        }
    }
}

impl SatelliteScraper {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn fetch_labels(&self) -> Result<Vec<String>> {
        let client = self.client.clone();
        fetch_catalogue(move || {
            let client = client.clone();
            async move {
                let response = client
                    .get(AMSAT_STATUS_URL)
                    .send()
                    .await?
                    .error_for_status()?;
                response.text().await.context("reading AMSAT status page")
            }
        })
        .await
    }
}

async fn fetch_catalogue<F, Fut>(fetch_body: F) -> Result<Vec<String>>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<String>>,
{
    let body = retry(
        AMSAT_STATUS_URL,
        LABEL_MAX_RETRIES,
        Duration::from_millis(250),
        fetch_body,
    )
    .await
    .context("fetching AMSAT status page")?;
    Ok(parse_labels(&body))
}

fn parse_labels(body: &str) -> Vec<String> {
    let selector =
        Selector::parse(r#"select[name="SatName"] option[value]"#).expect("valid selector");
    Html::parse_document(body)
        .select(&selector)
        .filter_map(|option| option.value().attr("value").map(str::trim))
        .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("Select Satellite"))
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    #[test]
    fn client_configures_user_agent_and_request_timeout() {
        let config = format!("{:?}", client_builder());
        assert!(config.contains(USER_AGENT));
        assert!(config.contains("timeout: 20s"));
    }

    #[test]
    fn amsat_endpoints_use_the_migrated_host_directly() {
        assert_eq!(AMSAT_STATUS_URL, "https://status.amsat.org/");
        assert_eq!(AMSAT_API_URL, "https://status.amsat.org/api/v1/sat_info.php");
        let client = client_builder().build().unwrap();
        let request = report_request(&client, AMSAT_API_URL, "ISS_[FM]", 2)
            .build()
            .unwrap();
        assert_eq!(request.url().host_str(), Some("status.amsat.org"));
        assert_eq!(request.url().path(), "/api/v1/sat_info.php");
    }

    #[test]
    fn report_request_preserves_reserved_characters_in_the_api_name() {
        let client = client_builder().build().unwrap();
        let request = report_request(&client, AMSAT_API_URL, "AO-7_[U/v] &", 2)
            .build()
            .unwrap();
        assert_eq!(
            request.url().query(),
            Some("name=AO-7_%5BU%2Fv%5D+%26&hours=2"),
        );
    }

    #[test]
    fn catalogue_ignores_other_forms_and_placeholder_options() {
        let body = r#"<select name="Unrelated"><option value="extra"></option></select>
            <select name="SatName">
              <option value="">Pick a satellite</option>
              <option value="Select Satellite"></option>
              <option value="AO-7_[U/v]">AO-7</option>
              <optgroup label="FM"><option value=" AO-91_[FM] "></option></optgroup>
            </select>"#;
        assert_eq!(parse_labels(body), ["AO-7_[U/v]", "AO-91_[FM]"]);
        assert!(parse_labels("<html><title>Unavailable</title></html>").is_empty());
    }

    #[test]
    fn report_conversion_keeps_valid_rows_and_normalizes_utc() {
        let json = r#"[
            {"name":"different label","reported_time":"2026-11-20T00:30:00+02:00","callsign":" w1aw ","report":"Heard","grid_square":" FN31 "},
            {"reported_time":"2026-11-20T03:00:00Z","callsign":"w2aw","report":"Not Heard","grid_square":null},
            {"reported_time":"invalid","callsign":"W3AW","report":"Not Heard"},
            {"reported_time":"2026-11-20T04:00:00Z","callsign":"W4AW","report":"Heard","grid_square":7},
            {"reported_time":"2026-11-20T05:00:00Z","callsign":"W5AW","report":"Heard","grid_square":" N/a "},
            {"reported_time":"2026-11-20T06:00:00Z","callsign":"W6AW","report":"Heard"},
            {"reported_time":"2026-11-20T07:00:00Z","callsign":"W7AW","report":"Heard","grid_square":" null "},
            {"reported_time":"2026-11-20T08:00:00Z","callsign":"W8AW","report":"Heard","grid_square":"   "},
            {"callsign":"W9AW","report":"Heard"},
            null
        ]"#;
        let reports = normalize_reports(serde_json::from_str(json).unwrap());
        assert_eq!(
            reports
                .iter()
                .map(|row| row.callsign.as_str())
                .collect::<Vec<_>>(),
            ["W1AW", "W2AW", "W5AW", "W6AW", "W7AW", "W8AW"],
        );
        assert_eq!(reports[0].bucket_hour(), "2026-11-19T22");
        assert_eq!(reports[0].status, ReportStatus::Blue);
        assert_eq!(reports[0].grid_square, "FN31");
        assert_eq!(reports[1].status, ReportStatus::Red);
        assert!(reports[1..].iter().all(|row| row.grid_square.is_empty()));
        assert!(normalize_reports(Vec::new()).is_empty());
        assert!(
            normalize_reports(
                serde_json::from_str(
                    r#"[{"reported_time":"invalid","callsign":"W2AW","report":"Not Heard"}]"#,
                )
                .unwrap()
            )
            .is_empty()
        );
    }

    #[tokio::test]
    async fn batch_preserves_keys_even_when_the_api_names_are_identical() {
        let targets = [
            (
                SatKey::parse_encoded("assigned#uv"),
                "AO-7_[U/v] &".to_string(),
            ),
            (
                SatKey::parse_encoded("other#uv"),
                "AO-7_[U/v] &".to_string(),
            ),
        ];
        let calls = Cell::new(0);
        let batch = fetch_batch(&targets, 0, |name| {
            let name = name.to_owned();
            let calls = &calls;
            async move {
                assert_eq!(name, "AO-7_[U/v] &");
                let call = calls.get();
                calls.set(call + 1);
                if call == 0 {
                    let rows = serde_json::from_str(
                        r#"[{"reported_time":"2026-11-20T00:00:00Z","callsign":" w1aw ","report":"Heard","grid_square":null},{}]"#,
                    )?;
                    Ok(normalize_reports(rows))
                } else {
                    anyhow::bail!("second target failed");
                }
            }
        })
        .await;

        assert_eq!(calls.get(), 2);
        assert_eq!(batch.len(), targets.len());
        for (fetch, (key, api_name)) in batch.iter().zip(targets) {
            assert_eq!(fetch.key, key);
            assert_eq!(fetch.api_name, api_name);
        }
        let reports = batch[0].result.as_ref().unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].callsign, "W1AW");
        assert!(reports[0].grid_square.is_empty());
        assert!(batch[1].result.is_err());
    }

    #[test]
    fn only_permanent_client_statuses_skip_retries() {
        for code in 400..500 {
            let status = StatusCode::from_u16(code).unwrap();
            assert_eq!(is_permanent_status(status), !matches!(code, 408 | 429));
        }
        assert!(!is_permanent_status(StatusCode::SERVICE_UNAVAILABLE));
    }

    #[tokio::test]
    async fn catalogue_recovers_on_the_third_retry() {
        let calls = Cell::new(0);
        let labels = fetch_catalogue(|| async {
            calls.set(calls.get() + 1);
            if calls.get() < 4 {
                anyhow::bail!("transient catalogue fetch error");
            }
            Ok(r#"<select name="SatName"><option value="AO-7_[U/v]"></option></select>"#.into())
        })
        .await
        .unwrap();
        assert_eq!(calls.get(), 4);
        assert_eq!(labels, ["AO-7_[U/v]"]);
    }

    #[tokio::test]
    async fn catalogue_stops_after_three_retries() {
        let calls = Cell::new(0);
        let error = fetch_catalogue(|| async {
            calls.set(calls.get() + 1);
            anyhow::bail!("catalogue fetch error {}", calls.get());
        })
        .await
        .unwrap_err();
        assert_eq!(calls.get(), 4);
        assert_eq!(error.root_cause().to_string(), "catalogue fetch error 4");
    }
}
