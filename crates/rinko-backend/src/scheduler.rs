use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use rinko_amsat::api_client::{SatelliteScraper, batch_fetch_satellites};
use rinko_amsat::{RetirePolicy, SatelliteList};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::config::AmsatConfig;
use crate::media::MediaStore;
use crate::store::RinkoStore;

const BATCH_DELAY_MS: u64 = 200;
const MEDIA_CLEANUP_INTERVAL_SECS: u64 = 1800;

/// Single-flight background scheduler for AMSAT refreshes and media eviction.
pub struct AmsatScheduler {
    store: Arc<RinkoStore>,
    media: Arc<MediaStore>,
    cfg: AmsatConfig,
    satellites_toml_path: PathBuf,
    last_good_curated: Mutex<Option<SatelliteList>>,
    refresh_guard: Mutex<()>,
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
        }
    }

    /// Spawn background refresh and media cleanup loops controlled by `cancel`.
    pub fn spawn(self: Arc<Self>, cancel: CancellationToken) {
        let amsat_task = Arc::clone(&self);
        let amsat_cancel = cancel.clone();
        tokio::spawn(async move {
            let mut is_first = true;
            loop {
                let snap = amsat_task.store.current_sat_snapshot();
                let hours = amsat_task.compute_fetch_hours(&snap, Utc::now(), is_first);

                match amsat_task.run_once(hours).await {
                    Ok(_) => {
                        is_first = false;
                    }
                    Err(e) => {
                        tracing::error!("AMSAT refresh cycle failed: {:#}", e);
                    }
                }

                tokio::select! {
                    _ = amsat_cancel.cancelled() => {
                        tracing::info!("AMSAT scheduler stopping");
                        break;
                    }
                    _ = tokio::time::sleep(Duration::from_secs(amsat_task.cfg.refresh_interval_secs)) => {}
                }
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
    pub async fn run_once(&self, fetch_hours: u64) -> anyhow::Result<u64> {
        let _singleflight = self.refresh_guard.lock().await;
        let now = Utc::now();

        let curated = self.load_curated_or_last_good().await;
        let current_snap = self.store.current_sat_snapshot();
        let expected_gen = current_snap.generation;
        let mut next_registry = current_snap.registry.clone();

        let scraper = SatelliteScraper::new();
        let policy = RetirePolicy {
            retire_after_hours: self.cfg.retire_after_hours,
            min_consecutive_misses: self.cfg.retire_min_consecutive_misses,
        };

        let mut catalogue_ok = false;
        match scraper.fetch_labels().await {
            Ok(labels) if !labels.is_empty() => {
                catalogue_ok = true;
                let outcome =
                    next_registry.reconcile_upstream(&labels, curated.as_ref(), policy, now);
                tracing::info!(
                    upstream_count = labels.len(),
                    added = outcome.drift.added.len(),
                    retired = outcome.drift.retired.len(),
                    reactivated = outcome.drift.reactivated.len(),
                    "Reconciled upstream AMSAT catalogue"
                );
            }
            Ok(_) => {
                tracing::warn!(
                    "Upstream AMSAT catalogue returned empty; preserving existing state"
                );
                if let Some(list) = curated.as_ref() {
                    next_registry.apply_curated_only(list);
                }
            }
            Err(e) => {
                tracing::warn!(
                    "Upstream AMSAT catalogue fetch failed ({}); preserving existing state",
                    e
                );
                if let Some(list) = curated.as_ref() {
                    next_registry.apply_curated_only(list);
                }
            }
        }

        // Fetch reports carrying original (SatKey, api_name) so identity overrides
        // never misroute reports.
        let targets = next_registry.fetch_targets();
        let mut fetched_ok = 0usize;
        let mut fetched_err = 0usize;
        if !targets.is_empty() {
            let results = batch_fetch_satellites(&targets, fetch_hours, BATCH_DELAY_MS).await;
            for item in results {
                match item.result {
                    Ok(reports) => {
                        fetched_ok += 1;
                        next_registry.merge_reports_for_key(&item.key, reports, true, now);
                    }
                    Err(e) => {
                        fetched_err += 1;
                        tracing::debug!(
                            key = %item.key.encode(),
                            api_name = %item.api_name,
                            "AMSAT report fetch failed: {}",
                            e
                        );
                        next_registry.merge_reports_for_key(&item.key, Vec::new(), false, now);
                    }
                }
            }
        }

        if !catalogue_ok && !targets.is_empty() && fetched_ok == 0 {
            anyhow::bail!(
                "entire AMSAT refresh cycle failed (catalogue unavailable, 0/{} report fetches succeeded); preserving existing snapshot generation {}",
                targets.len(),
                expected_gen
            );
        }

        // ASRTU (AO-123) telemetry API is currently migrating; temporarily disabled.
        // Re-enable once the upstream endpoint stabilizes.
        if self.cfg.asrtu_api_url.is_some() {
            tracing::debug!(
                "ASRTU telemetry API is temporarily disabled during upstream migration"
            );
        }

        next_registry.prune_reports(now, self.cfg.report_retention_hours);

        let new_gen = self
            .store
            .commit_sat_registry(expected_gen, next_registry, now)
            .await?;
        tracing::info!(
            generation = new_gen,
            fetch_hours,
            fetched_ok,
            fetched_err,
            "Published AMSAT snapshot"
        );
        Ok(new_gen)
    }

    fn compute_fetch_hours(
        &self,
        snap: &rinko_amsat::SatSnapshot,
        now: chrono::DateTime<Utc>,
        is_first: bool,
    ) -> u64 {
        let retention = self.cfg.report_retention_hours.max(1) as u64;
        if snap.is_empty() {
            return self.cfg.cold_start_hours.max(1);
        }
        let elapsed_hours = snap
            .updated_at
            .map(|t| ((now - t).num_seconds().max(0) as u64).div_ceil(3600))
            .unwrap_or(self.cfg.gap_fill_hours);
        // Add 1h overlap to absorb late reports and minor clock skew.
        let needed = elapsed_hours.saturating_add(1);
        let floor = if is_first {
            self.cfg.gap_fill_hours
        } else {
            self.cfg.incremental_hours
        };
        needed
            .max(floor)
            .min(retention.max(self.cfg.cold_start_hours))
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
