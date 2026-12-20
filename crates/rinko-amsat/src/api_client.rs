//! Read-only AMSAT catalogue and bulk report endpoints.

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use reqwest::{Client, Url};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};

use crate::{AmsatReport, ReportStatus};

const AMSAT_API_BASE: &str = "https://status.amsat.org/api/v1/";
const REPORT_PAGE_LIMIT: u16 = 500;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const USER_AGENT: &str = concat!(
    "RinkoBot/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/Ives-Natsume/CiRCLE_sat_bot)"
);

#[derive(Debug, Deserialize)]
struct Page<T> {
    data: Vec<T>,
    meta: PageMeta,
    #[serde(default)]
    links: Option<PageLinks>,
}

#[derive(Debug, Deserialize)]
struct PageMeta {
    count: usize,
    #[serde(default)]
    next_cursor: Option<String>,
    #[serde(default)]
    limit: Option<u16>,
    since: Option<String>,
    #[serde(default)]
    include_superseded: bool,
}

#[derive(Debug, Deserialize)]
struct PageLinks {
    // Outer None means the key was absent; Some(None) means an explicit null.
    #[serde(default, deserialize_with = "present_value")]
    next: Option<Option<String>>,
}

fn present_value<'de, D, T>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

#[derive(Debug, Deserialize)]
struct CatalogEntry {
    name: String,
}

#[derive(Debug, Deserialize)]
struct RawReport {
    name: String,
    observation_time: Option<String>,
    reported_time: Option<String>,
    callsign: String,
    report: String,
    grid_square: Option<String>,
}

impl RawReport {
    fn normalize(self) -> Result<(String, AmsatReport)> {
        ensure!(
            !self.name.trim().is_empty(),
            "AMSAT report has an empty name"
        );
        ensure!(
            !self.callsign.trim().is_empty(),
            "AMSAT report has an empty callsign"
        );
        ensure!(
            !self.report.trim().is_empty(),
            "AMSAT report has an empty status"
        );
        let time = self
            .observation_time
            .or(self.reported_time)
            .context("AMSAT report is missing its observation time")?;
        let reported_at = DateTime::parse_from_rfc3339(&time)
            .context("invalid AMSAT report observation time")?
            .with_timezone(&Utc);
        let mut report = AmsatReport {
            callsign: self.callsign,
            reported_at,
            status: ReportStatus::from_str_lossy(&self.report),
            grid_square: self.grid_square.unwrap_or_default(),
        };
        report.normalize_fields();
        Ok((self.name, report))
    }
}

/// Read-only client for the AMSAT v1 API.
#[derive(Debug, Clone)]
pub struct AmsatClient {
    client: Client,
    base: Url,
}

impl Default for AmsatClient {
    fn default() -> Self {
        Self::new()
    }
}

impl AmsatClient {
    pub fn new() -> Self {
        Self::with_base(Url::parse(AMSAT_API_BASE).expect("valid AMSAT API base URL"))
    }

    fn with_base(base: Url) -> Self {
        let client = Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .user_agent(USER_AGENT)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .expect("building AMSAT client");
        Self { client, base }
    }

    /// Fetch the catalogue, preserving exact names used by the report endpoint.
    pub async fn fetch_labels(&self) -> Result<Vec<String>> {
        let endpoint = self.base.join("catalog.php")?;
        let mut url = endpoint.clone();
        let mut seen = HashSet::new();
        let mut labels = Vec::new();
        loop {
            let page: Page<CatalogEntry> = self.fetch_page(&url, &mut seen).await?;
            for entry in page.data {
                ensure!(
                    !entry.name.trim().is_empty(),
                    "AMSAT catalogue contains an empty name"
                );
                labels.push(entry.name);
            }
            match catalog_next_page(&url, &endpoint, page.links, page.meta)? {
                Some(next) => url = next,
                None => break,
            }
        }
        ensure!(!labels.is_empty(), "AMSAT catalogue is empty");
        tracing::info!(
            pages = seen.len(),
            labels = labels.len(),
            "fetched AMSAT catalogue"
        );
        Ok(labels)
    }

    /// Fetch an entire report snapshot grouped by exact AMSAT satellite name.
    pub async fn fetch_reports(&self, hours: u64) -> Result<BTreeMap<String, Vec<AmsatReport>>> {
        let endpoint = self.base.join("reports.php")?;
        let mut url = endpoint.clone();
        url.query_pairs_mut()
            .append_pair("hours", &hours.to_string())
            .append_pair("limit", &REPORT_PAGE_LIMIT.to_string());

        let mut seen = HashSet::new();
        let mut seen_cursors = HashSet::new();
        let mut expected_since = None;
        let mut reports = BTreeMap::<_, Vec<_>>::new();
        loop {
            let page: Page<RawReport> = self.fetch_page(&url, &mut seen).await?;
            for row in page.data {
                let (name, report) = row.normalize()?;
                reports.entry(name).or_default().push(report);
            }
            match reports_next_page(
                &url,
                &endpoint,
                page.links,
                page.meta,
                &mut expected_since,
                &mut seen_cursors,
            )? {
                Some(next) => url = next,
                None => break,
            }
        }
        tracing::info!(
            pages = seen.len(),
            satellites = reports.len(),
            rows = reports.values().map(Vec::len).sum::<usize>(),
            "fetched AMSAT reports"
        );
        Ok(reports)
    }

    async fn fetch_page<T: DeserializeOwned>(
        &self,
        url: &Url,
        seen: &mut HashSet<Url>,
    ) -> Result<Page<T>> {
        ensure!(seen.insert(url.clone()), "AMSAT pagination loop at {url}");
        let response = self
            .client
            .get(url.clone())
            .send()
            .await
            .with_context(|| format!("fetching AMSAT page at {url}"))?
            .error_for_status()
            .with_context(|| format!("fetching AMSAT page at {url}"))?;
        ensure!(
            response.status().is_success(),
            "unexpected AMSAT HTTP status {} at {url}",
            response.status()
        );
        let page: Page<T> = response
            .json()
            .await
            .with_context(|| format!("decoding AMSAT page at {url}"))?;
        ensure!(
            page.data.len() == page.meta.count,
            "AMSAT page count does not match data length at {url}"
        );
        Ok(page)
    }
}

fn is_endpoint_target(url: &Url, endpoint: &Url) -> bool {
    url.origin() == endpoint.origin()
        && url.path() == endpoint.path()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
}

fn catalog_next_page(
    current: &Url,
    endpoint: &Url,
    links: Option<PageLinks>,
    meta: PageMeta,
) -> Result<Option<Url>> {
    let Some(next) = links.and_then(|links| links.next.flatten()) else {
        ensure!(
            meta.next_cursor.is_none(),
            "AMSAT cursor is missing its next link"
        );
        return Ok(None);
    };
    let next = current
        .join(&next)
        .context("invalid AMSAT next-page link")?;
    ensure!(
        is_endpoint_target(&next, endpoint)
            && next
                .query_pairs()
                .any(|(key, value)| key == "cursor" && !value.is_empty())
            && !next
                .query_pairs()
                .any(|(key, _)| matches!(key.as_ref(), "name" | "include_superseded")),
        "invalid AMSAT continuation target"
    );
    Ok(Some(next))
}

fn reports_next_page(
    current: &Url,
    endpoint: &Url,
    links: Option<PageLinks>,
    meta: PageMeta,
    expected_since: &mut Option<String>,
    seen_cursors: &mut HashSet<String>,
) -> Result<Option<Url>> {
    let links = links.context("AMSAT report page is missing links")?;
    let next = links
        .next
        .context("AMSAT report page is missing links.next")?;
    ensure!(
        meta.limit == Some(REPORT_PAGE_LIMIT) && meta.count <= usize::from(REPORT_PAGE_LIMIT),
        "invalid AMSAT report page size"
    );
    ensure!(
        !meta.include_superseded,
        "AMSAT returned superseded reports"
    );
    let window_start = meta
        .since
        .context("AMSAT report page is missing meta.since")?;
    DateTime::parse_from_rfc3339(&window_start).context("invalid AMSAT window start")?;
    let start = expected_since.get_or_insert_with(|| window_start.clone());
    ensure!(
        *start == window_start,
        "AMSAT report page changed the window"
    );
    let Some(next) = next else {
        ensure!(
            meta.next_cursor.is_none(),
            "AMSAT report page has a cursor without a next link"
        );
        return Ok(None);
    };
    let meta_cursor = meta
        .next_cursor
        .context("AMSAT report page has a next link without meta.next_cursor")?;
    ensure!(
        !meta_cursor.is_empty(),
        "AMSAT report page has an empty next cursor"
    );
    let next = current
        .join(&next)
        .context("invalid AMSAT next-page link")?;
    ensure!(
        is_endpoint_target(&next, endpoint),
        "invalid AMSAT continuation target"
    );
    let mut since = None;
    let mut limit = None;
    let mut cursor = None;
    for (key, value) in next.query_pairs() {
        let slot = match key.as_ref() {
            "since" => &mut since,
            "limit" => &mut limit,
            "cursor" => &mut cursor,
            _ => anyhow::bail!("unexpected AMSAT report continuation parameter {key}"),
        };
        ensure!(
            slot.replace(value).is_none(),
            "duplicate AMSAT report continuation parameter {key}"
        );
    }
    let since = since
        .context("AMSAT report continuation is missing since")?
        .into_owned();
    let limit = limit.context("AMSAT report continuation is missing limit")?;
    let cursor = cursor
        .context("AMSAT report continuation is missing cursor")?
        .into_owned();
    ensure!(
        !since.is_empty(),
        "AMSAT report continuation has an empty since"
    );
    ensure!(
        limit == REPORT_PAGE_LIMIT.to_string(),
        "AMSAT report continuation has unexpected limit"
    );
    ensure!(
        !cursor.is_empty(),
        "AMSAT report continuation has an empty cursor"
    );
    ensure!(
        cursor == meta_cursor,
        "AMSAT report continuation cursor does not match meta.next_cursor"
    );
    ensure!(
        since == window_start,
        "AMSAT report continuation since changed"
    );
    ensure!(
        seen_cursors.insert(cursor),
        "AMSAT report pagination repeated cursor"
    );
    Ok(Some(next))
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;
    use tokio::task::JoinHandle;

    use super::*;

    const CATALOG: &str = "/api/v1/catalog.php";
    const REPORTS: &str = "/api/v1/reports.php?hours=48&limit=500";
    const SECOND: &str = "/api/v1/reports.php?since=2026-12-18T08%3A30%3A00Z&limit=500&cursor=two";

    struct MockServer {
        client: AmsatClient,
        requests: mpsc::UnboundedReceiver<String>,
        task: JoinHandle<()>,
    }

    impl MockServer {
        async fn start(responses: Vec<(&str, String)>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = Url::parse(&format!(
                "http://{}/api/v1/",
                listener.local_addr().unwrap()
            ))
            .unwrap();
            let (request_tx, requests) = mpsc::unbounded_channel();
            let mut responses = responses
                .into_iter()
                .map(|(status, body)| {
                    format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                })
                .collect::<Vec<_>>()
                .into_iter();
            let task = tokio::spawn(async move {
                loop {
                    let (stream, _) = listener.accept().await.unwrap();
                    let mut stream = BufReader::new(stream);
                    let mut headers = String::new();
                    loop {
                        let read = stream.read_line(&mut headers).await.unwrap();
                        if read <= 2 {
                            break;
                        }
                    }
                    request_tx.send(headers).unwrap();
                    let response = responses.next().unwrap_or_else(|| {
                        "HTTP/1.1 500 Unexpected Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_owned()
                    });
                    stream.write_all(response.as_bytes()).await.unwrap();
                }
            });
            Self {
                client: AmsatClient::with_base(base),
                requests,
                task,
            }
        }

        fn assert_requests(&mut self, targets: &[&str]) {
            for target in targets {
                let request = self.requests.try_recv().unwrap();
                assert_eq!(
                    request.lines().next().unwrap(),
                    format!("GET {target} HTTP/1.1")
                );
                assert!(request.contains(&format!("user-agent: {USER_AGENT}\r\n")));
            }
            assert!(self.requests.try_recv().is_err());
        }
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    fn report(name: &str, callsign: &str) -> Value {
        json!({
            "name": name,
            "observation_time": "2026-12-20T00:30:00+02:00",
            "reported_time": "2026-12-19T23:00:00Z",
            "callsign": callsign,
            "report": "Heard",
            "grid_square": " n/a "
        })
    }

    fn report_page(data: Vec<Value>, next: Option<&str>) -> String {
        let next_cursor = next.and_then(|next| {
            Url::parse("http://localhost")
                .unwrap()
                .join(next)
                .unwrap()
                .query_pairs()
                .find(|(key, _)| key == "cursor")
                .map(|(_, value)| value.into_owned())
        });
        json!({
            "meta": { "count": data.len(), "limit": 500, "since": "2026-12-18T08:30:00Z", "next_cursor": next_cursor },
            "data": data,
            "links": { "next": next }
        })
        .to_string()
    }

    #[tokio::test]
    async fn catalogue_fetches_exact_api_names_in_one_request() {
        let mut server = MockServer::start(vec![(
            "200 OK",
            json!({
                "data": [
                    {"name":"AO-7_[U/v]", "display_name":"AO-7 [U/v]"},
                    {"name":"ISS_[FM]"}
                ],
                "meta": {"count": 2}
            })
            .to_string(),
        )])
        .await;
        assert_eq!(
            server.client.fetch_labels().await.unwrap(),
            ["AO-7_[U/v]", "ISS_[FM]"]
        );
        server.assert_requests(&[CATALOG]);
    }

    #[tokio::test]
    async fn report_pages_are_fetched_once_and_grouped_by_exact_name() {
        let mut server = MockServer::start(vec![
            (
                "200 OK",
                report_page(vec![report("AO-7_[U/v]", " w1aw ")], Some(SECOND)),
            ),
            (
                "200 OK",
                report_page(
                    vec![report("AO-7_[U/v]", "w2aw"), report("ISS_[FM]", "w3aw")],
                    None,
                ),
            ),
        ])
        .await;
        let reports = server.client.fetch_reports(48).await.unwrap();
        assert_eq!(
            reports.keys().map(String::as_str).collect::<Vec<_>>(),
            ["AO-7_[U/v]", "ISS_[FM]"]
        );
        let ao7 = &reports["AO-7_[U/v]"];
        assert_eq!(ao7.len(), 2);
        assert_eq!(ao7[0].callsign, "W1AW");
        assert_eq!(ao7[0].bucket_hour(), "2026-12-19T22");
        assert_eq!(ao7[0].status, ReportStatus::Blue);
        assert_eq!(ao7[0].grid_square, "");
        assert_eq!(ao7[1].callsign, "W2AW");
        assert_eq!(reports["ISS_[FM]"][0].callsign, "W3AW");
        server.assert_requests(&[REPORTS, SECOND]);
    }

    #[tokio::test]
    async fn report_snapshot_is_empty_when_the_api_returns_no_rows() {
        let mut server = MockServer::start(vec![("200 OK", report_page(Vec::new(), None))]).await;
        assert!(server.client.fetch_reports(48).await.unwrap().is_empty());
        server.assert_requests(&[REPORTS]);
    }

    #[tokio::test]
    async fn a_failed_later_page_discards_the_snapshot_without_retrying() {
        for (status, body) in [
            ("429 Too Many Requests", String::new()),
            ("503 Service Unavailable", String::new()),
            (
                "200 OK",
                report_page(vec![json!({"name":"ISS_[FM]"})], None),
            ),
            (
                "200 OK",
                json!({"data": [], "meta": {"count": 2}, "links": {"next": null}}).to_string(),
            ),
        ] {
            let mut server = MockServer::start(vec![
                (
                    "200 OK",
                    report_page(vec![report("AO-7_[U/v]", "w1aw")], Some(SECOND)),
                ),
                (status, body),
            ])
            .await;
            assert!(server.client.fetch_reports(48).await.is_err());
            server.assert_requests(&[REPORTS, SECOND]);
        }
    }

    #[tokio::test]
    async fn a_repeated_cursor_stops_before_a_third_request() {
        let page = report_page(vec![report("ISS", "W1AW")], Some(SECOND));
        let mut server = MockServer::start(vec![("200 OK", page.clone()), ("200 OK", page)]).await;
        assert!(server.client.fetch_reports(48).await.is_err());
        server.assert_requests(&[REPORTS, SECOND]);
    }

    #[tokio::test]
    async fn off_endpoint_and_repeated_next_links_fail_before_request() {
        for next in [
            "https://example.com/api/v1/reports.php?since=2026-12-18T08%3A30%3A00Z&limit=500&cursor=a",
            CATALOG,
            REPORTS,
            "/api/v1/reports.php?since=2026-12-18T08%3A30%3A00Z&limit=500&cursor=two&name=ISS",
        ] {
            let mut server = MockServer::start(vec![(
                "200 OK",
                report_page(vec![report("AO-7_[U/v]", "w1aw")], Some(next)),
            )])
            .await;
            assert!(server.client.fetch_reports(48).await.is_err());
            server.assert_requests(&[REPORTS]);
        }
    }

    #[tokio::test]
    async fn report_pages_require_an_explicit_next_field() {
        for body in [
            json!({
                "data": [report("AO-7_[U/v]", "w1aw")],
                "meta": { "count": 1, "limit": 500, "since": "2026-12-18T08:30:00Z", "next_cursor": null },
                "links": {}
            }),
            json!({
                "data": [report("AO-7_[U/v]", "w1aw")],
                "meta": { "count": 1, "limit": 500, "since": "2026-12-18T08:30:00Z", "next_cursor": null }
            }),
            json!({
                "data": [report("AO-7_[U/v]", "w1aw")],
                "meta": { "count": 1, "limit": 500, "since": "2026-12-18T08:30:00Z", "next_cursor": "two" },
                "links": { "next": null }
            }),
            json!({
                "data": [report("AO-7_[U/v]", "w1aw")],
                "meta": { "count": 1, "limit": 500, "since": "2026-12-18T08:30:00Z" },
                "links": { "next": SECOND }
            }),
            json!({
                "data": [report("AO-7_[U/v]", "w1aw")],
                "meta": { "count": 1, "limit": 500, "since": "2026-12-18T08:30:00Z", "next_cursor": "other" },
                "links": { "next": SECOND }
            }),
        ] {
            let mut server = MockServer::start(vec![("200 OK", body.to_string())]).await;
            assert!(server.client.fetch_reports(48).await.is_err());
            server.assert_requests(&[REPORTS]);
        }
    }

    #[tokio::test]
    async fn report_next_pages_allow_only_stable_since_limit_and_cursor() {
        let first = report_page(vec![report("AO-7_[U/v]", "w1aw")], Some(SECOND));
        let third_changed_since =
            "/api/v1/reports.php?since=2026-12-18T09%3A30%3A00Z&limit=500&cursor=three";
        let second = report_page(vec![report("ISS_[FM]", "w2aw")], Some(third_changed_since));
        let mut server = MockServer::start(vec![("200 OK", first), ("200 OK", second)]).await;
        assert!(server.client.fetch_reports(48).await.is_err());
        server.assert_requests(&[REPORTS, SECOND]);

        for next in [
            "/api/v1/reports.php?since=2026-12-18T08%3A30%3A00Z&limit=100&cursor=two",
            "/api/v1/reports.php?since=2026-12-18T09%3A30%3A00Z&limit=500&cursor=two",
            "/api/v1/reports.php?since=2026-12-18T08%3A30%3A00Z&limit=500&cursor=two&status=Heard",
            "/api/v1/reports.php?since=2026-12-18T08%3A30%3A00Z&limit=500&cursor=two&name=ISS",
            "/api/v1/reports.php?since=2026-12-18T08%3A30%3A00Z&limit=500&cursor=two&cursor=three",
            "/api/v1/reports.php?since=2026-12-18T08%3A30%3A00Z&limit=500",
        ] {
            let mut server = MockServer::start(vec![(
                "200 OK",
                report_page(vec![report("ISS_[FM]", "w2aw")], Some(next)),
            )])
            .await;
            assert!(server.client.fetch_reports(48).await.is_err());
            server.assert_requests(&[REPORTS]);
        }
    }

    #[tokio::test]
    async fn report_good_pages_with_explicit_next_and_null_finish() {
        let third = "/api/v1/reports.php?limit=500&cursor=three&since=2026-12-18T08%3A30%3A00Z";
        let mut server = MockServer::start(vec![
            (
                "200 OK",
                report_page(vec![report("AO-7_[U/v]", "w1aw")], Some(SECOND)),
            ),
            (
                "200 OK",
                report_page(vec![report("ISS_[FM]", "w2aw")], Some(third)),
            ),
            (
                "200 OK",
                json!({
                    "data": [report("ISS_[FM]", "w3aw")],
                    "meta": { "count": 1, "limit": 500, "since": "2026-12-18T08:30:00Z", "next_cursor": null },
                    "links": { "next": null }
                })
                .to_string(),
            ),
        ])
        .await;
        let reports = server.client.fetch_reports(48).await.unwrap();
        assert_eq!(reports["AO-7_[U/v]"][0].callsign, "W1AW");
        assert_eq!(reports["ISS_[FM]"][0].callsign, "W2AW");
        assert_eq!(reports["ISS_[FM]"][1].callsign, "W3AW");
        server.assert_requests(&[REPORTS, SECOND, third]);
    }
}
