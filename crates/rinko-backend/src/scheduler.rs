use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use rinko_amsat::api_client::AmsatClient;
use rinko_amsat::{RetirePolicy, SatelliteList};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::config::AmsatConfig;
use crate::media::MediaStore;
use crate::store::RinkoStore;

const CATALOGUE_HOURS: i64 = 6;
const MEDIA_CLEANUP_INTERVAL_SECS: u64 = 1800;

/// Single-flight background scheduler for AMSAT refreshes and media eviction.
pub struct AmsatScheduler {
    store: Arc<RinkoStore>,
    media: Arc<MediaStore>,
    cfg: AmsatConfig,
    satellites_toml_path: PathBuf,
    last_good_curated: Mutex<Option<SatelliteList>>,
    refresh_guard: Mutex<()>,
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
            refresh_guard: Mutex::new(()),
            client: AmsatClient::new(),
        }
    }

    /// Spawn background refresh and media cleanup loops controlled by `cancel`.
    pub fn spawn(self: Arc<Self>, cancel: CancellationToken) {
        let amsat_task = Arc::clone(&self);
        let amsat_cancel = cancel.clone();
        tokio::spawn(async move {
            let interval = amsat_task.cfg.refresh_interval_secs.max(300);
            // Avoid re-polling immediately after a service restart.
            let initial_delay = amsat_task
                .store
                .current_sat_snapshot()
                .updated_at
                .map(|last| {
                    interval.saturating_sub((Utc::now() - last).num_seconds().max(0) as u64)
                })
                .unwrap_or(0);
            let mut delay = Duration::from_secs(initial_delay);
            let mut failures = 0u32;
            loop {
                tokio::select! {
                    _ = amsat_cancel.cancelled() => break,
                    _ = tokio::time::sleep(delay) => {}
                }
                let started = tokio::time::Instant::now();
                match amsat_task.run_once().await {
                    Ok(_) => failures = 0,
                    Err(e) => {
                        failures = (failures + 1).min(3);
                        tracing::error!("AMSAT refresh failed, retaining previous snapshot: {e:#}");
                    }
                }
                delay = next_delay(Duration::from_secs(interval), started.elapsed(), failures);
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
    async fn run_once(&self) -> anyhow::Result<u64> {
        let _singleflight = self.refresh_guard.lock().await;
        let now = Utc::now();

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
        if due {
            match self.client.fetch_labels().await {
                Ok(labels) if !labels.is_empty() => {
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
                    tracing::warn!(error = ?result.err(), "AMSAT catalogue unavailable, keeping cached identities");
                    if let Some(list) = curated.as_ref() {
                        next_registry.apply_curated_only(list);
                    }
                }
            }
        } else if let Some(list) = curated.as_ref() {
            next_registry.apply_curated_only(list);
        }

        let hours = self.cfg.report_retention_hours;
        let reports = tokio::time::timeout(
            Duration::from_secs(120),
            self.client.fetch_reports(hours as u64),
        )
        .await??;
        let completed = Utc::now();
        next_registry.replace_report_window(reports, curated.as_ref(), completed, hours)?;
        self.store
            .commit_sat_registry(expected_gen, next_registry, completed)
            .await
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
