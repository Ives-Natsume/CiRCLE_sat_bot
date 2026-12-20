use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use rinko_amsat::api_client::AmsatClient;
use rinko_amsat::{AmsatReport, RetirePolicy, SatelliteList};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::config::AmsatConfig;
use crate::media::MediaStore;
use crate::store::RinkoStore;

const CATALOGUE_HOURS: i64 = 6;
const CATALOGUE_TIMEOUT: Duration = Duration::from_secs(60);
const REPORT_TIMEOUT: Duration = Duration::from_secs(120);
const MEDIA_CLEANUP_INTERVAL_SECS: u64 = 1800;

/// Single-flight background scheduler for AMSAT refreshes and media eviction.
pub struct AmsatScheduler {
    store: Arc<RinkoStore>,
    media: Arc<MediaStore>,
    cfg: AmsatConfig,
    satellites_toml_path: PathBuf,
    last_good_curated: Mutex<Option<SatelliteList>>,
    refresh_guard: Mutex<CatalogueBackoff>,
    client: AmsatClient,
}

impl AmsatScheduler {
    pub fn new(
        store: Arc<RinkoStore>,
        media: Arc<MediaStore>,
        cfg: AmsatConfig,
        satellites_toml_path: PathBuf,
    ) -> Self {
        Self {
            store,
            media,
            cfg,
            satellites_toml_path,
            last_good_curated: Mutex::new(None),
            refresh_guard: Mutex::new(CatalogueBackoff::default()),
            client: AmsatClient::new(),
        }
    }

    /// Spawn background refresh and media cleanup loops controlled by `cancel`.
    pub fn spawn(self: Arc<Self>, cancel: CancellationToken) {
        let amsat_task = Arc::clone(&self);
        let amsat_cancel = cancel.clone();
        tokio::spawn(async move {
            let interval = Duration::from_secs(amsat_task.cfg.refresh_interval_secs.max(300));
            // Avoid re-polling immediately after a service restart.
            let mut delay = initial_delay(
                interval,
                amsat_task.store.current_sat_snapshot().updated_at,
                Utc::now(),
            );
            let mut failures = 0u32;
            loop {
                tokio::select! {
                    _ = amsat_cancel.cancelled() => break,
                    _ = tokio::time::sleep(delay) => {}
                }
                let started = tokio::time::Instant::now();
                let hours = amsat_task.cfg.report_retention_hours as u64;
                match amsat_task
                    .run_once(
                        &amsat_cancel,
                        Utc::now(),
                        amsat_task.client.fetch_labels(),
                        amsat_task.client.fetch_reports(hours),
                    )
                    .await
                {
                    Ok(Some(_)) => failures = 0,
                    Ok(None) => break,
                    Err(e) => {
                        failures = (failures + 1).min(3);
                        tracing::error!("AMSAT refresh failed, retaining previous snapshot: {e:#}");
                    }
                }
                delay = next_delay(interval, started.elapsed(), failures);
            }
        });

        let media_task = Arc::clone(&self);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => {
                        tracing::info!("Media cleanup loop stopping");
                        break;
                    }
                    _ = tokio::time::sleep(Duration::from_secs(MEDIA_CLEANUP_INTERVAL_SECS)) => {
                        match media_task.media.cleanup().await {
                            Ok(deleted) if deleted > 0 => {
                                tracing::info!("Evicted {} expired media cache file(s)", deleted);
                            }
                            Ok(_) => {}
                            Err(e) => tracing::warn!("Media cache cleanup failed: {}", e),
                        }
                    }
                }
            }
        });
    }

    /// Execute one single-flight refresh cycle:
    /// all network I/O happens outside SQLite transactions, and the resulting
    /// registry is committed atomically before publishing to `ArcSwap`.
    /// A cancelled fetch returns `None`; an accepted store transaction runs to completion.
    async fn run_once(
        &self,
        cancel: &CancellationToken,
        now: DateTime<Utc>,
        labels: impl Future<Output = anyhow::Result<Vec<String>>>,
        reports: impl Future<Output = anyhow::Result<BTreeMap<String, Vec<AmsatReport>>>>,
    ) -> anyhow::Result<Option<u64>> {
        let mut backoff = self.refresh_guard.lock().await;

        let curated = self.load_curated_or_last_good().await;
        let current_snap = self.store.current_sat_snapshot();
        let expected_gen = current_snap.generation;
        let mut next_registry = current_snap.registry.clone();

        let last_catalogue = next_registry
            .records()
            .iter()
            .filter_map(|record| record.last_seen_upstream_at)
            .max();
        let due = last_catalogue
            .is_none_or(|last| now - last >= chrono::Duration::hours(CATALOGUE_HOURS));
        if due && backoff.retry_at.is_none_or(|retry| now >= retry) {
            let result = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Ok(None),
                result = tokio::time::timeout(CATALOGUE_TIMEOUT, labels) =>
                    result.unwrap_or_else(|err| Err(err.into())),
            };
            match result {
                Ok(labels) if !labels.is_empty() => {
                    *backoff = CatalogueBackoff::default();
                    let policy = RetirePolicy {
                        retire_after_hours: self.cfg.retire_after_hours,
                        min_consecutive_misses: self.cfg.retire_min_consecutive_misses,
                    };
                    let outcome =
                        next_registry.reconcile_upstream(&labels, curated.as_ref(), policy, now);
                    tracing::info!(
                        upstream_count = labels.len(),
                        added = outcome.drift.added.len(),
                        retired = outcome.drift.retired.len(),
                        "Reconciled AMSAT catalogue"
                    );
                }
                result => {
                    backoff.failed(
                        now,
                        Duration::from_secs(self.cfg.refresh_interval_secs.max(300)),
                    );
                    tracing::warn!(error = ?result.err(), retry_at = ?backoff.retry_at, "AMSAT catalogue unavailable, keeping cached identities");
                    if let Some(list) = curated.as_ref() {
                        next_registry.apply_curated_only(list);
                    }
                }
            }
        } else if let Some(list) = curated.as_ref() {
            next_registry.apply_curated_only(list);
        }

        let hours = self.cfg.report_retention_hours;
        let reports = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(None),
            result = tokio::time::timeout(REPORT_TIMEOUT, reports) => result??,
        };
        let completed = Utc::now();
        next_registry.replace_report_window(reports, curated.as_ref(), completed, hours)?;
        self.store
            .commit_sat_registry(expected_gen, next_registry, completed)
            .await
            .map(Some)
    }

    async fn load_curated_or_last_good(&self) -> Option<SatelliteList> {
        if !self.satellites_toml_path.exists() {
            return self.last_good_curated.lock().await.clone();
        }
        match SatelliteList::load_from_path(&self.satellites_toml_path) {
            Ok(list) => {
                *self.last_good_curated.lock().await = Some(list.clone());
                Some(list)
            }
            Err(e) => {
                tracing::warn!(
                    "Failed to parse '{}', keeping last valid curated satellite list: {}",
                    self.satellites_toml_path.display(),
                    e
                );
                self.last_good_curated.lock().await.clone()
            }
        }
    }
}

#[derive(Default)]
struct CatalogueBackoff {
    failures: u32,
    retry_at: Option<DateTime<Utc>>,
}

impl CatalogueBackoff {
    fn failed(&mut self, now: DateTime<Utc>, interval: Duration) {
        self.failures = (self.failures + 1).min(3);
        let delay = next_delay(interval, Duration::ZERO, self.failures);
        let delay = chrono::Duration::from_std(delay).unwrap_or(chrono::Duration::MAX);
        self.retry_at = Some(
            now.checked_add_signed(delay)
                .unwrap_or(DateTime::<Utc>::MAX_UTC),
        );
    }
}

fn initial_delay(interval: Duration, last: Option<DateTime<Utc>>, now: DateTime<Utc>) -> Duration {
    last.map(|last| interval.saturating_sub((now - last).to_std().unwrap_or_default()))
        .unwrap_or_default()
}

fn next_delay(interval: Duration, elapsed: Duration, failures: u32) -> Duration {
    if failures > 0 {
        return interval.saturating_mul(1 << failures);
    }
    // Time normal polls from their start. Skip missed ticks after an overrun.
    interval.checked_sub(elapsed).unwrap_or(interval)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;
    use std::future::{pending, ready};
    use tempfile::TempDir;

    fn fixture() -> (TempDir, AmsatScheduler) {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(RinkoStore::open(&dir.path().join("rinko.db")).unwrap());
        let media = Arc::new(MediaStore::new(dir.path().join("cache"), None).unwrap());
        let path = dir.path().join("satellites.toml");
        std::fs::write(&path, "[[satellites]]\napi_name = \"ISS_[FM]\"\n").unwrap();
        let scheduler = AmsatScheduler::new(store, media, AmsatConfig::default(), path);
        (dir, scheduler)
    }

    fn window(now: DateTime<Utc>) -> BTreeMap<String, Vec<AmsatReport>> {
        BTreeMap::from([(
            "ISS_[FM]".into(),
            vec![AmsatReport {
                callsign: "TEST01".into(),
                reported_at: now,
                status: rinko_amsat::ReportStatus::Blue,
                grid_square: String::new(),
            }],
        )])
    }

    #[test]
    fn restart_delay_and_catalogue_backoff_are_bounded() {
        let interval = Duration::from_secs(900);
        let now = Utc::now();
        assert_eq!(initial_delay(interval, None, now), Duration::ZERO);
        assert_eq!(
            initial_delay(interval, Some(now - TimeDelta::minutes(10)), now),
            Duration::from_secs(300)
        );
        assert_eq!(
            initial_delay(interval, Some(now - TimeDelta::minutes(20)), now),
            Duration::ZERO
        );
        assert_eq!(
            initial_delay(interval, Some(now + TimeDelta::seconds(30)), now),
            interval
        );
        let mut backoff = CatalogueBackoff::default();
        for minutes in [30, 60, 120, 120] {
            backoff.failed(now, interval);
            assert_eq!(backoff.retry_at, Some(now + TimeDelta::minutes(minutes)));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn catalogue_timeout_and_recovery_do_not_block_reports() {
        let (_dir, scheduler) = fixture();
        let now = Utc::now();
        let cancel = CancellationToken::new();
        let reports = || ready(Ok(window(now)));
        let first = scheduler
            .run_once(&cancel, now, pending(), reports())
            .await
            .unwrap();
        assert_eq!(first, Some(1));
        assert_eq!(
            scheduler.store.current_sat_snapshot().registry.records()[0].last_seen_upstream_at,
            None
        );
        let skipped = async { panic!("catalogue requested during backoff") };
        let second = scheduler
            .run_once(&cancel, now + TimeDelta::minutes(15), skipped, reports())
            .await
            .unwrap();
        assert_eq!(second, Some(2));
        let retry = now + TimeDelta::minutes(30);
        let labels = ready(Ok(vec!["ISS_[FM]".into()]));
        let third = scheduler
            .run_once(&cancel, retry, labels, reports())
            .await
            .unwrap();
        assert_eq!(third, Some(3));
        assert_eq!(
            scheduler.store.current_sat_snapshot().registry.records()[0].last_seen_upstream_at,
            Some(retry)
        );
        assert_eq!(scheduler.refresh_guard.lock().await.retry_at, None);
    }

    #[tokio::test(start_paused = true)]
    async fn failed_or_timed_out_reports_leave_the_committed_snapshot_intact() {
        let (_dir, scheduler) = fixture();
        let now = Utc::now();
        let cancel = CancellationToken::new();
        let labels = ready(Ok(vec!["ISS_[FM]".into()]));
        scheduler
            .run_once(&cancel, now, labels, ready(Ok(window(now))))
            .await
            .unwrap();
        let before = scheduler.store.current_sat_snapshot();
        let failed = ready(Err(anyhow::anyhow!("invalid second page")));
        assert!(
            scheduler
                .run_once(&cancel, now, pending(), failed)
                .await
                .is_err()
        );
        assert!(
            scheduler
                .run_once(&cancel, now, pending(), pending())
                .await
                .is_err()
        );
        let after = scheduler.store.current_sat_snapshot();
        assert_eq!(after.generation, before.generation);
        assert_eq!(after.registry.records(), before.registry.records());
    }

    #[tokio::test]
    async fn cancellation_during_either_fetch_does_not_commit_or_back_off() {
        let (_dir, scheduler) = fixture();
        for during_catalogue in [true, false] {
            let cancel = CancellationToken::new();
            let labels = async {
                if during_catalogue {
                    return pending().await;
                }
                Ok(vec!["ISS_[FM]".into()])
            };
            let run = scheduler.run_once(&cancel, Utc::now(), labels, pending());
            let (_, result) = tokio::join!(
                async {
                    tokio::task::yield_now().await;
                    cancel.cancel();
                },
                run
            );
            assert_eq!(result.unwrap(), None);
            assert_eq!(scheduler.store.current_sat_snapshot().generation, 0);
            assert_eq!(scheduler.refresh_guard.lock().await.failures, 0);
        }
    }

    #[test]
    fn refresh_duration_does_not_shift_normal_poll_cadence() {
        let interval = Duration::from_secs(900);
        let work = Duration::from_millis(3891);
        assert_eq!(work + next_delay(interval, work, 0), interval);
        assert_eq!(next_delay(interval, work, 1), interval * 2);
        assert_eq!(next_delay(interval, work, 3), interval * 8);
        assert_eq!(next_delay(interval, interval * 2, 0), interval);
    }
}
