//! In-memory satellite records, independent of transport and persistence.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

use crate::identity::{SatKey, SatTarget, TargetError};
use crate::naming::{self, ParsedLabel};
use crate::overlay::OverlayEntry;
use crate::query::{Outcome, QueryEngine};
use crate::types::{AmsatReport, SatRecord};

pub const RETENTION_HOURS: i64 = 48;
pub const RETIRE_AFTER_HOURS: i64 = 72;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetirePolicy {
    pub retire_after_hours: i64,
    pub min_consecutive_misses: u32,
}

impl Default for RetirePolicy {
    fn default() -> Self {
        Self {
            retire_after_hours: RETIRE_AFTER_HOURS,
            min_consecutive_misses: 3,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SatelliteList {
    #[serde(default)]
    pub satellites: Vec<SatelliteConfigEntry>,
}

impl SatelliteList {
    pub fn load_from_path(path: &Path) -> Result<Self> {
        let contents = std::fs::read_to_string(path)
            .with_context(|| format!("reading satellite list at {}", path.display()))?;
        toml::from_str(&contents)
            .with_context(|| format!("parsing satellite list at {}", path.display()))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SatelliteConfigEntry {
    pub api_name: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub identity: Option<String>,
}

impl SatelliteConfigEntry {
    fn identity_key(&self) -> Option<SatKey> {
        self.identity
            .as_deref()
            .map(SatKey::parse_encoded)
            .filter(|key| !key.base().is_empty())
    }

    fn key(&self, parsed: &ParsedLabel) -> SatKey {
        self.identity_key()
            .unwrap_or_else(|| SatKey::from_parsed(parsed))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DriftReport {
    pub added: Vec<SatKey>,
    /// Keys and their previous and current primary labels.
    pub relabelled: Vec<(SatKey, String, String)>,
    pub absent: Vec<SatKey>,
    pub retired: Vec<SatKey>,
    pub reactivated: Vec<SatKey>,
    pub collisions: Vec<KeyCollision>,
}

impl DriftReport {
    pub fn is_quiet(&self) -> bool {
        self.added.is_empty()
            && self.relabelled.is_empty()
            && self.retired.is_empty()
            && self.reactivated.is_empty()
            && self.collisions.is_empty()
    }

    pub fn looks_like_scheme_change(&self, total: usize) -> bool {
        total >= 10 && self.relabelled.len() as f64 / total as f64 >= 0.30
    }

    pub fn summary(&self) -> String {
        format!(
            "{} added, {} relabelled, {} absent, {} retired, {} reactivated, {} collision(s)",
            self.added.len(),
            self.relabelled.len(),
            self.absent.len(),
            self.retired.len(),
            self.reactivated.len(),
            self.collisions.len(),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyCollision {
    pub key: SatKey,
    pub labels: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReconcileOutcome {
    /// Whether the input contained a usable upstream observation.
    pub upstream_observed: bool,
    pub drift: DriftReport,
}

#[derive(Debug, Clone, Default)]
pub struct SatRegistry {
    // The active prefix serves search and polling. Each partition is sorted by key.
    records: Vec<SatRecord>,
    index: HashMap<SatKey, usize>,
}

impl SatRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Rebuild the index around persisted records while preserving every record field.
    pub fn from_records(records: Vec<SatRecord>) -> Self {
        let mut registry = Self {
            records,
            index: HashMap::new(),
        };
        registry.reorder();
        registry
    }

    pub fn records(&self) -> &[SatRecord] {
        &self.records
    }

    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    pub fn get(&self, key: &SatKey) -> Option<&SatRecord> {
        self.index.get(key).map(|&index| &self.records[index])
    }

    fn get_mut(&mut self, key: &SatKey) -> Option<&mut SatRecord> {
        let &index = self.index.get(key)?;
        self.records.get_mut(index)
    }

    pub fn active(&self) -> Vec<&SatRecord> {
        self.active_records().iter().collect()
    }

    fn active_records(&self) -> &[SatRecord] {
        let count = self.records.partition_point(|record| !record.retired);
        &self.records[..count]
    }

    /// Each result carries its original storage key alongside the upstream label.
    pub fn fetch_targets(&self) -> Vec<(SatKey, String)> {
        self.active_records()
            .iter()
            .map(|record| (record.key.clone(), record.primary_label.clone()))
            .collect()
    }

    /// Apply one trusted upstream list. Use an empty list or
    /// [`Self::apply_curated_only`] when the upstream observation failed.
    pub fn reconcile_upstream(
        &mut self,
        upstream_labels: &[String],
        curated: Option<&SatelliteList>,
        policy: RetirePolicy,
        now: DateTime<Utc>,
    ) -> ReconcileOutcome {
        let overrides: HashMap<_, _> = curated
            .into_iter()
            .flat_map(|list| &list.satellites)
            .filter_map(|entry| Some((entry.api_name.trim(), entry.identity_key()?)))
            .collect();
        let mut groups: BTreeMap<SatKey, BTreeSet<String>> = BTreeMap::new();
        for label in upstream_labels {
            let parsed = naming::parse_label(label);
            let inferred = SatKey::from_parsed(&parsed);
            if inferred.base().is_empty() {
                continue;
            }
            let key = overrides
                .get(parsed.raw.as_str())
                .cloned()
                .unwrap_or(inferred);
            groups.entry(key).or_default().insert(parsed.raw);
        }

        if groups.is_empty() {
            let mut outcome = ReconcileOutcome::default();
            if let Some(curated) = curated {
                let initializing = self.is_empty();
                self.apply_curated_only(curated);
                if initializing {
                    outcome.drift.added = self
                        .records
                        .iter()
                        .map(|record| record.key.clone())
                        .collect();
                }
            }
            return outcome;
        }

        let mut drift = DriftReport::default();
        let seen: HashSet<_> = groups.keys().cloned().collect();
        for (key, labels) in groups {
            self.observe_group(key, labels.into_iter().collect(), now, &mut drift);
        }

        let retire_after =
            TimeDelta::try_hours(policy.retire_after_hours).unwrap_or(TimeDelta::MAX);
        for record in self
            .records
            .iter_mut()
            .filter(|record| !record.retired && !seen.contains(&record.key))
        {
            drift.absent.push(record.key.clone());
            record.consecutive_upstream_misses =
                record.consecutive_upstream_misses.saturating_add(1);
            if record.consecutive_upstream_misses >= policy.min_consecutive_misses
                && record
                    .last_seen_upstream_at
                    .is_some_and(|last_seen| now - last_seen > retire_after)
            {
                record.retired = true;
                drift.retired.push(record.key.clone());
            }
        }

        if let Some(curated) = curated {
            self.apply_curated_aliases(curated);
        }
        self.reorder();
        ReconcileOutcome {
            upstream_observed: true,
            drift,
        }
    }

    fn observe_group(
        &mut self,
        key: SatKey,
        labels: Vec<String>,
        now: DateTime<Utc>,
        drift: &mut DriftReport,
    ) {
        let spellings: HashSet<_> = labels
            .iter()
            .map(|label| naming::normalize(label))
            .collect();
        if spellings.len() > 1 {
            drift.collisions.push(KeyCollision {
                key: key.clone(),
                labels: labels.clone(),
            });
        }

        let record = match self.get_mut(&key) {
            Some(record) => {
                let label = if labels.contains(&record.primary_label) {
                    &record.primary_label
                } else {
                    drift.relabelled.push((
                        key.clone(),
                        record.primary_label.clone(),
                        labels[0].clone(),
                    ));
                    &labels[0]
                };
                let parsed = naming::parse_label(label);
                record.observe_labels(&parsed, &labels);
                if record.retired {
                    drift.reactivated.push(key);
                }
                record
            }
            None => {
                let parsed = naming::parse_label(&labels[0]);
                let mut record = SatRecord::from_parsed(key.clone(), &parsed);
                record.observe_labels(&parsed, &labels);
                drift.added.push(key.clone());
                let index = self.records.len();
                self.index.insert(key, index);
                self.records.push(record);
                &mut self.records[index]
            }
        };
        record.retired = false;
        record.consecutive_upstream_misses = 0;
        record.last_seen_upstream_at = Some(now);
    }

    /// Load configured targets into an empty registry and update curated aliases.
    /// Observation timestamps, miss counts, and retirement remain unchanged.
    pub fn apply_curated_only(&mut self, curated: &SatelliteList) {
        if self.is_empty() {
            let mut initial: BTreeMap<SatKey, Vec<String>> = BTreeMap::new();
            for entry in &curated.satellites {
                let parsed = naming::parse_label(&entry.api_name);
                let key = entry.key(&parsed);
                if !key.base().is_empty() && !naming::normalize(&parsed.base).is_empty() {
                    initial.entry(key).or_default().push(parsed.raw);
                }
            }
            let records = initial
                .into_iter()
                .map(|(key, mut labels)| {
                    labels.sort();
                    labels.dedup();
                    let parsed = naming::parse_label(&labels[0]);
                    let mut record = SatRecord::from_parsed(key, &parsed);
                    record.observe_labels(&parsed, &labels);
                    record
                })
                .collect();
            *self = Self::from_records(records);
        }
        self.apply_curated_aliases(curated);
    }

    fn apply_curated_aliases(&mut self, curated: &SatelliteList) {
        let mut aliases_by_key = HashMap::<SatKey, BTreeSet<String>>::new();
        for entry in &curated.satellites {
            let parsed = naming::parse_label(&entry.api_name);
            let key = entry.key(&parsed);
            aliases_by_key.entry(key).or_default().extend(
                entry
                    .aliases
                    .iter()
                    .map(|alias| naming::normalize(alias))
                    .filter(|alias| !alias.is_empty()),
            );
        }
        for record in &mut self.records {
            record.manual_aliases = aliases_by_key
                .remove(&record.key)
                .unwrap_or_default()
                .into_iter()
                .collect();
        }
    }

    /// Replace the complete AMSAT window, including corrections that move the
    /// observation time. Keep identities, aliases and provider overlays intact.
    pub fn replace_report_window(
        &mut self,
        reports: BTreeMap<String, Vec<AmsatReport>>,
        curated: Option<&SatelliteList>,
        now: DateTime<Utc>,
        hours: i64,
    ) -> Result<()> {
        let overrides: HashMap<_, _> = curated
            .into_iter()
            .flat_map(|list| &list.satellites)
            .filter_map(|entry| Some((entry.api_name.trim(), entry.identity_key()?)))
            .collect();
        let mapped_key = |name: &str| -> SatKey {
            let label = name.trim();
            overrides
                .get(label)
                .cloned()
                .unwrap_or_else(|| SatKey::from_label(label))
        };

        // A changed or removed curated identity override would remap an active
        // satellite's labels to another (possibly active) key. Reject the whole
        // window before mutating anything so stale mappings cannot clear reports.
        for record in self.active_records() {
            let mapped = mapped_key(&record.primary_label);
            if mapped != record.key {
                anyhow::bail!(
                    "curated identity mapping changed for active label {:?}: stored key {}, mapped key {}",
                    record.primary_label,
                    record.key,
                    mapped
                );
            }
        }

        let mut grouped = HashMap::<SatKey, Vec<AmsatReport>>::new();
        anyhow::ensure!((1..=720).contains(&hours), "invalid AMSAT window length");
        let cutoff = now - TimeDelta::hours(hours);
        let mut ignored_labels = 0usize;
        let mut ignored_rows = 0usize;
        for (name, mut rows) in reports {
            let key = mapped_key(&name);
            if !self.get(&key).is_some_and(|r| !r.retired) {
                ignored_labels += 1;
                ignored_rows += rows.len();
                continue;
            }
            rows.retain(|row| row.reported_at > cutoff && row.reported_at <= now);
            if !rows.is_empty() {
                grouped.entry(key).or_default().append(&mut rows);
            }
        }
        if ignored_labels > 0 {
            tracing::warn!(
                ignored_labels,
                ignored_rows,
                "Ignored AMSAT reports outside active catalogue"
            );
        }
        anyhow::ensure!(!grouped.is_empty(), "empty or unmappable AMSAT window");
        for record in self.records.iter_mut().filter(|record| !record.retired) {
            let rows = grouped.remove(&record.key).unwrap_or_default();
            record.reports.clear();
            Self::merge_reports(record, rows, true, now);
        }
        self.prune_reports(now, hours);
        Ok(())
    }

    /// Merge a successful fetch by its original target key. A later report from
    /// the same station at the same instant replaces the status and any supplied
    /// grid. A failure only updates the fetch status and time.
    pub fn merge_reports_for_key(
        &mut self,
        key: &SatKey,
        reports: Vec<AmsatReport>,
        fetch_ok: bool,
        now: DateTime<Utc>,
    ) {
        let Some(record) = self.get_mut(key) else {
            return;
        };
        Self::merge_reports(record, reports, fetch_ok, now);
    }

    fn merge_reports(
        record: &mut SatRecord,
        reports: Vec<AmsatReport>,
        fetch_ok: bool,
        now: DateTime<Utc>,
    ) {
        if fetch_ok {
            let stored = std::mem::take(&mut record.reports);
            let mut merged: Vec<AmsatReport> = Vec::with_capacity(stored.len() + reports.len());
            let mut indices = HashMap::<_, usize>::new();
            for mut report in stored.into_iter().chain(reports) {
                report.normalize_fields();
                let identity = (report.callsign.clone(), report.reported_at);
                let index = *indices.entry(identity).or_insert(merged.len());
                if let Some(previous) = merged.get_mut(index) {
                    previous.status = report.status;
                    if !report.grid_square.is_empty() {
                        previous.grid_square = report.grid_square;
                    }
                } else {
                    merged.push(report);
                }
            }
            merged.sort_by_key(|report| std::cmp::Reverse(report.reported_at));
            record.reports = merged;
        }
        record.last_fetch_ok = fetch_ok;
        record.last_fetch_at = Some(now);
    }

    /// Replace the fact from the same source for an existing satellite.
    pub fn set_overlay(&mut self, key: &SatKey, entry: OverlayEntry) {
        if let Some(record) = self.get_mut(key) {
            match record
                .overlays
                .iter_mut()
                .find(|overlay| overlay.source == entry.source)
            {
                Some(previous) => *previous = entry,
                None => record.overlays.push(entry),
            }
        }
    }

    pub fn prune_reports(&mut self, now: DateTime<Utc>, retention_hours: i64) {
        let retention = TimeDelta::try_hours(retention_hours).unwrap_or(TimeDelta::MAX);
        for record in &mut self.records {
            record
                .reports
                .retain(|report| now - report.reported_at <= retention);
        }
    }

    pub fn lookup(&self, query: &str) -> Outcome<'_> {
        QueryEngine::new(self.active_records()).search(query)
    }

    /// Resolve a provider's target. Class targets must identify one active payload.
    pub fn resolve_target(&self, target: &SatTarget) -> Result<SatKey, TargetError> {
        if let Some(key) = target.explicit_key() {
            return self
                .index
                .contains_key(&key)
                .then_some(key)
                .ok_or(TargetError::NotFound);
        }
        let SatTarget::BaseAndClass {
            base,
            class: Some(class),
        } = target
        else {
            return Err(TargetError::NotFound);
        };
        let base = naming::normalize(base);
        let mut matches: Vec<_> = self
            .active_records()
            .iter()
            .filter(|record| record.key.base() == base && record.mode_class == *class)
            .map(|record| record.key.clone())
            .collect();
        match matches.len() {
            0 => Err(TargetError::NotFound),
            1 => Ok(matches.remove(0)),
            _ => Err(TargetError::Ambiguous(matches)),
        }
    }

    fn reorder(&mut self) {
        self.records
            .sort_by(|a, b| a.retired.cmp(&b.retired).then_with(|| a.key.cmp(&b.key)));
        self.index.clear();
        self.index.extend(
            self.records
                .iter()
                .enumerate()
                .map(|(index, record)| (record.key.clone(), index)),
        );
    }
}

/// One independently publishable read model.
#[derive(Debug, Clone)]
pub struct SatSnapshot {
    pub generation: u64,
    pub updated_at: Option<DateTime<Utc>>,
    pub registry: SatRegistry,
}

impl SatSnapshot {
    pub fn empty() -> Self {
        Self {
            generation: 0,
            updated_at: None,
            registry: SatRegistry::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.registry.is_empty()
    }

    pub fn lookup(&self, query: &str) -> Outcome<'_> {
        self.registry.lookup(query)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::{ModeClass, OverlayPayload, OverlaySource, ReportStatus};

    const FM: &str = "AO-91_[FM]";
    const OTHER: &str = "RS-44";

    fn start() -> DateTime<Utc> {
        "2026-11-20T00:00:00Z".parse().unwrap()
    }

    fn reconcile(
        registry: &mut SatRegistry,
        labels: &[&str],
        curated: Option<&SatelliteList>,
        now: DateTime<Utc>,
    ) -> ReconcileOutcome {
        registry.reconcile_upstream(
            &labels
                .iter()
                .map(|label| label.to_string())
                .collect::<Vec<_>>(),
            curated,
            RetirePolicy::default(),
            now,
        )
    }

    fn report(at: DateTime<Utc>, status: ReportStatus) -> AmsatReport {
        AmsatReport {
            callsign: "W1AW".into(),
            reported_at: at,
            status,
            grid_square: "FN31".into(),
        }
    }

    #[test]
    fn complete_window_replaces_moved_corrections_and_clears_absent_targets() {
        let mut registry = SatRegistry::new();
        let now = start();
        let mut curated = SatelliteList::default();
        curated.satellites.push(SatelliteConfigEntry {
            api_name: FM.into(),
            aliases: vec![],
            identity: Some("assigned#fm".into()),
        });
        reconcile(&mut registry, &[FM, OTHER], Some(&curated), now);
        let old = vec![report(now - TimeDelta::minutes(2), ReportStatus::Red)];
        let initial = BTreeMap::from([(FM.into(), old.clone()), (OTHER.into(), old)]);
        registry
            .replace_report_window(initial, Some(&curated), now, 48)
            .unwrap();
        let before = registry.records().to_vec();
        assert!(
            registry
                .replace_report_window(BTreeMap::new(), Some(&curated), now, 48)
                .is_err()
        );
        assert_eq!(registry.records(), before);
        let corrected = report(now, ReportStatus::Blue);
        let next = BTreeMap::from([(FM.into(), vec![corrected.clone()])]);
        registry
            .replace_report_window(next, Some(&curated), now, 48)
            .unwrap();
        assert_eq!(
            registry
                .get(&SatKey::parse_encoded("assigned#fm"))
                .unwrap()
                .reports,
            [corrected]
        );
        assert_eq!(
            registry
                .records()
                .iter()
                .map(|r| r.reports.len())
                .sum::<usize>(),
            1
        );
    }

    #[test]
    fn changed_or_removed_identity_overrides_reject_report_windows_before_mutation() {
        let mut registry = SatRegistry::new();
        let now = start();
        let assigned = SatKey::parse_encoded("assigned#fm");
        let curated = SatelliteList {
            satellites: vec![SatelliteConfigEntry {
                api_name: FM.into(),
                aliases: vec![],
                identity: Some(assigned.encode()),
            }],
        };
        reconcile(&mut registry, &[FM, OTHER], Some(&curated), now);
        let stored = report(now - TimeDelta::minutes(1), ReportStatus::Blue);
        registry
            .replace_report_window(
                BTreeMap::from([
                    (FM.into(), vec![stored.clone()]),
                    (OTHER.into(), vec![stored.clone()]),
                ]),
                Some(&curated),
                now,
                48,
            )
            .unwrap();
        let before = registry.records().to_vec();

        let changed = SatelliteList {
            satellites: vec![SatelliteConfigEntry {
                api_name: FM.into(),
                aliases: vec![],
                identity: Some("other#fm".into()),
            }],
        };
        for window in [
            BTreeMap::from([(FM.into(), vec![report(now, ReportStatus::Red)])]),
            // The stale mapping is rejected even when the affected label is absent.
            BTreeMap::from([(OTHER.into(), vec![report(now, ReportStatus::Red)])]),
        ] {
            let err = registry
                .replace_report_window(window, Some(&changed), now, 48)
                .unwrap_err();
            assert!(err.to_string().contains("identity mapping changed"));
            assert_eq!(registry.records(), before);
        }

        let removed = registry
            .replace_report_window(
                BTreeMap::from([(FM.into(), vec![report(now, ReportStatus::Red)])]),
                Some(&SatelliteList::default()),
                now,
                48,
            )
            .unwrap_err();
        assert!(removed.to_string().contains("identity mapping changed"));
        assert_eq!(registry.records(), before);
        assert_eq!(registry.get(&assigned).unwrap().reports, [stored]);
    }

    #[test]
    fn active_primary_label_mapped_to_another_active_key_is_rejected() {
        let mut registry = SatRegistry::new();
        let now = start();
        let curated = SatelliteList {
            satellites: vec![
                SatelliteConfigEntry {
                    api_name: FM.into(),
                    aliases: vec![],
                    identity: Some("assigned#fm".into()),
                },
                SatelliteConfigEntry {
                    api_name: OTHER.into(),
                    aliases: vec![],
                    identity: Some("assigned#other".into()),
                },
            ],
        };
        reconcile(&mut registry, &[FM, OTHER], Some(&curated), now);
        let stored = report(now, ReportStatus::Blue);
        registry
            .replace_report_window(
                BTreeMap::from([(FM.into(), vec![stored.clone()])]),
                Some(&curated),
                now,
                48,
            )
            .unwrap();
        let before = registry.records().to_vec();

        // Changing FM's override to the other active key would silently route
        // its reports to the wrong payload and clear FM's stored reports.
        let remapped = SatelliteList {
            satellites: vec![
                SatelliteConfigEntry {
                    api_name: FM.into(),
                    aliases: vec![],
                    identity: Some("assigned#other".into()),
                },
                SatelliteConfigEntry {
                    api_name: OTHER.into(),
                    aliases: vec![],
                    identity: Some("assigned#other".into()),
                },
            ],
        };
        let err = registry
            .replace_report_window(
                BTreeMap::from([(FM.into(), vec![report(now, ReportStatus::Red)])]),
                Some(&remapped),
                now,
                48,
            )
            .unwrap_err();
        assert!(err.to_string().contains("identity mapping changed"));
        assert_eq!(registry.records(), before);
        assert_eq!(
            registry
                .get(&SatKey::parse_encoded("assigned#fm"))
                .unwrap()
                .reports,
            [stored]
        );
    }

    #[test]
    fn report_window_clears_truly_absent_targets_and_ignores_new_unknown_labels() {
        let mut registry = SatRegistry::new();
        let now = start();
        reconcile(&mut registry, &[FM, OTHER], None, now);
        let old = report(now - TimeDelta::minutes(1), ReportStatus::Red);
        registry
            .replace_report_window(
                BTreeMap::from([(FM.into(), vec![old.clone()]), (OTHER.into(), vec![old])]),
                None,
                now,
                48,
            )
            .unwrap();

        let fresh = report(now, ReportStatus::Yellow);
        registry
            .replace_report_window(
                BTreeMap::from([
                    (OTHER.into(), vec![fresh.clone()]),
                    (
                        "NEWSAT-9_[FM]".into(),
                        vec![report(now, ReportStatus::Blue)],
                    ),
                ]),
                None,
                now,
                48,
            )
            .unwrap();
        assert!(
            registry
                .get(&SatKey::from_label(FM))
                .unwrap()
                .reports
                .is_empty()
        );
        assert_eq!(
            registry.get(&SatKey::from_label(OTHER)).unwrap().reports,
            [fresh]
        );
        assert!(registry.get(&SatKey::from_label("NEWSAT-9_[FM]")).is_none());
        assert_eq!(registry.len(), 2);
    }

    #[test]
    fn historical_labels_are_ignored_without_rejecting_the_current_primary() {
        let mut registry = SatRegistry::new();
        let now = start();
        let assigned = SatKey::parse_encoded("assigned#fm");
        let initial = SatelliteList {
            satellites: vec![SatelliteConfigEntry {
                api_name: FM.into(),
                aliases: vec![],
                identity: Some(assigned.encode()),
            }],
        };
        reconcile(&mut registry, &[FM, OTHER], Some(&initial), now);
        let renamed_label = "AO-91 FM";
        let renamed = SatelliteList {
            satellites: vec![SatelliteConfigEntry {
                api_name: renamed_label.into(),
                aliases: vec![],
                identity: Some(assigned.encode()),
            }],
        };
        reconcile(&mut registry, &[renamed_label, OTHER], Some(&renamed), now);
        let record = registry.get(&assigned).unwrap();
        assert_eq!(record.primary_label, renamed_label);
        assert_eq!(record.historical_labels, [FM]);

        let fresh = report(now, ReportStatus::Blue);
        registry
            .replace_report_window(
                BTreeMap::from([
                    (renamed_label.into(), vec![fresh.clone()]),
                    // The old label is no longer current upstream and derives a
                    // non-active inferred key; it must be ignored, not treated as
                    // a stale identity mismatch that blocks the whole window.
                    (FM.into(), vec![report(now, ReportStatus::Red)]),
                ]),
                Some(&renamed),
                now,
                48,
            )
            .unwrap();
        assert_eq!(registry.get(&assigned).unwrap().reports, [fresh]);
    }

    #[test]
    fn toml_fallback_updates_aliases_without_observing_or_retiring() {
        let mut curated: SatelliteList = toml::from_str(
            r#"
            [[satellites]]
            api_name = "AO-91_[FM]"
            aliases = ["First Alias"]
            identity = "assigned#fm"

            [[satellites]]
            api_name = "AO-91 FM"
            aliases = ["Second Alias"]
            identity = "assigned#fm"
        "#,
        )
        .unwrap();
        let key = SatKey::parse_encoded("assigned#fm");
        let policy = RetirePolicy::default();
        let now = start();
        let mut registry = SatRegistry::new();

        assert!(!reconcile(&mut registry, &[], Some(&curated), now).upstream_observed);
        assert_eq!(registry.len(), 1);
        let cold = registry.get(&key).unwrap();
        assert_eq!(cold.manual_aliases, ["firstalias", "secondalias"]);
        assert_eq!(cold.last_seen_upstream_at, None);
        assert_eq!(cold.consecutive_upstream_misses, 0);

        assert!(reconcile(&mut registry, &[FM, OTHER], Some(&curated), now).upstream_observed);
        let late = now + TimeDelta::hours(policy.retire_after_hours + 1);
        reconcile(&mut registry, &[OTHER], Some(&curated), late);
        reconcile(&mut registry, &[OTHER], Some(&curated), late);
        curated.satellites.truncate(1);
        curated.satellites[0].aliases = vec!["Replacement Alias".into()];

        registry.apply_curated_only(&curated);
        assert!(!reconcile(&mut registry, &[], Some(&curated), late).upstream_observed);
        assert!(!reconcile(&mut registry, &["  ", "___"], None, late).upstream_observed);
        let before = registry.get(&key).unwrap();
        assert_eq!(before.manual_aliases, ["replacementalias"]);
        assert_eq!(before.consecutive_upstream_misses, 2);
        assert_eq!(before.last_seen_upstream_at, Some(now));
        assert!(!before.retired);

        let outcome = reconcile(&mut registry, &[OTHER], Some(&curated), late);
        assert_eq!(outcome.drift.retired, std::slice::from_ref(&key));
        assert!(registry.get(&key).unwrap().retired);

        registry.apply_curated_only(&SatelliteList::default());
        let retired = registry.get(&key).unwrap();
        assert!(retired.manual_aliases.is_empty());
        assert!(retired.retired);
        assert_eq!(retired.last_seen_upstream_at, Some(now));
    }

    #[test]
    fn retirement_requires_elapsed_window_and_consecutive_trusted_misses() {
        let mut registry = SatRegistry::new();
        let now = start();
        let hours = TimeDelta::hours;
        let key = SatKey::from_label(FM);

        reconcile(&mut registry, &[FM, OTHER], None, now);
        reconcile(&mut registry, &[OTHER], None, now + hours(1));
        reconcile(&mut registry, &[OTHER], None, now + hours(2));
        let present = now + hours(3);
        reconcile(&mut registry, &[FM, OTHER], None, present);
        let record = registry.get(&key).unwrap();
        assert_eq!(record.consecutive_upstream_misses, 0);
        assert_eq!(record.last_seen_upstream_at, Some(present));
        registry.merge_reports_for_key(
            &key,
            vec![report(present, ReportStatus::Blue)],
            true,
            present,
        );

        for h in [70, 71, 72] {
            let outcome = reconcile(&mut registry, &[OTHER], None, present + hours(h));
            assert!(outcome.drift.retired.is_empty(), "at {h} hours");
        }
        assert_eq!(registry.get(&key).unwrap().consecutive_upstream_misses, 3);
        let retired_at = present + hours(72) + TimeDelta::seconds(1);
        let outcome = reconcile(&mut registry, &[OTHER], None, retired_at);
        assert_eq!(outcome.drift.retired, std::slice::from_ref(&key));
        assert_eq!(registry.active().len(), 1);
        assert!(matches!(registry.lookup(FM), Outcome::Miss(_)));
        assert!(
            registry
                .fetch_targets()
                .iter()
                .all(|(target, _)| target != &key)
        );

        // Reloading a retired row preserves its state; a real observation revives it.
        let mut registry = SatRegistry::from_records(registry.records().to_vec());
        let reappeared = retired_at + hours(1);
        let outcome = reconcile(&mut registry, &[FM, OTHER], None, reappeared);
        assert_eq!(outcome.drift.reactivated, std::slice::from_ref(&key));
        assert!(outcome.drift.added.is_empty());
        let record = registry.get(&key).unwrap();
        assert!(!record.retired);
        assert_eq!(record.last_seen_upstream_at, Some(reappeared));
        assert_eq!(record.consecutive_upstream_misses, 0);
        assert_eq!(record.reports, [report(present, ReportStatus::Blue)]);
        assert_eq!(registry.lookup(FM).entries(), [record]);
    }

    #[test]
    fn reports_and_failed_fetches_stay_on_the_original_overridden_key() {
        let mut registry = SatRegistry::new();
        let now = start();
        let old_label = "AO-91 FM";
        let inferred = SatKey::from_label(FM);
        let assigned = SatKey::parse_encoded("assigned#fm");
        let curated = SatelliteList {
            satellites: vec![SatelliteConfigEntry {
                api_name: FM.into(),
                aliases: vec!["Renamed".into()],
                identity: Some(assigned.encode()),
            }],
        };
        reconcile(&mut registry, &[old_label], None, now);
        reconcile(&mut registry, &[old_label, FM], Some(&curated), now);
        assert_eq!(
            registry.fetch_targets(),
            [
                (inferred.clone(), old_label.into()),
                (assigned.clone(), FM.into()),
            ]
        );
        assert_eq!(SatKey::from_label(FM), inferred);

        let raw = report(now, ReportStatus::Blue);
        let mut duplicate = raw.clone();
        duplicate.grid_square = "AA00".into();
        let other_status = report(now, ReportStatus::Red);
        registry.merge_reports_for_key(
            &assigned,
            vec![raw, duplicate, other_status.clone()],
            true,
            now,
        );
        assert_eq!(registry.get(&assigned).unwrap().reports, [other_status]);
        assert!(registry.get(&assigned).unwrap().last_fetch_ok);
        let failed_at = now + TimeDelta::hours(2);
        registry.merge_reports_for_key(&assigned, Vec::new(), false, failed_at);
        let failed = registry.get(&assigned).unwrap();
        assert!(!failed.last_fetch_ok);
        assert_eq!(failed.last_fetch_at, Some(failed_at));
        assert_eq!(failed.reports.len(), 1);
        assert!(registry.get(&inferred).unwrap().reports.is_empty());
        assert_eq!(registry.get(&inferred).unwrap().last_fetch_at, None);
    }

    #[test]
    fn report_corrections_normalize_stored_rows_and_keep_the_latest_nonempty_grid() {
        let now = start();
        let mut record = SatRecord::from_label(FM);
        let key = record.key.clone();
        let mut older = report(now, ReportStatus::Blue);
        older.callsign = " w1aw ".into();
        older.grid_square = " FN31 ".into();
        let mut previous = report(now, ReportStatus::Red);
        previous.grid_square = " NULL ".into();
        record.reports = vec![older, previous];
        let mut registry = SatRegistry::from_records(vec![record]);

        registry.merge_reports_for_key(&key, Vec::new(), true, now);
        assert_eq!(
            registry.get(&key).unwrap().reports,
            [report(now, ReportStatus::Red)]
        );

        let later = now + TimeDelta::hours(1);
        let new_time = report(later, ReportStatus::Blue);
        let mut other_station = report(now, ReportStatus::Yellow);
        other_station.callsign = "W2AW".into();
        let mut corrected = report(now, ReportStatus::Orange);
        corrected.callsign = " w1Aw".into();
        corrected.grid_square = " AA00 ".into();
        let mut without_grid = report(now, ReportStatus::Blue);
        without_grid.grid_square = " N/A ".into();

        let batch = vec![
            other_station.clone(),
            corrected,
            new_time.clone(),
            without_grid,
        ];
        let mut expected = report(now, ReportStatus::Blue);
        expected.grid_square = "AA00".into();
        for _ in 0..2 {
            registry.merge_reports_for_key(&key, batch.clone(), true, later);
            assert_eq!(
                registry.get(&key).unwrap().reports,
                [new_time.clone(), expected.clone(), other_station.clone()]
            );
        }
    }

    #[test]
    fn reports_expire_by_instant_and_fresh_overlays_replace_the_same_source() {
        let mut registry = SatRegistry::new();
        let now = start();
        reconcile(&mut registry, &[FM], None, now);
        let key = SatKey::from_label(FM);
        let cutoff = now - TimeDelta::hours(RETENTION_HOURS);
        let kept = report(cutoff, ReportStatus::Blue);
        let stale = report(cutoff - TimeDelta::seconds(1), ReportStatus::Red);
        registry.merge_reports_for_key(&key, vec![stale, kept.clone()], true, now);
        registry.prune_reports(now, RETENTION_HOURS);
        assert_eq!(registry.get(&key).unwrap().reports, [kept]);

        let overlay = |source: OverlaySource, text: &str| {
            OverlayEntry::new(
                source,
                &OverlayPayload::Announcement { text: text.into() },
                now,
                None,
            )
            .unwrap()
        };
        let different = overlay(OverlaySource::Ariss, "separate source");
        let replacement = overlay(OverlaySource::Asrtu, "new state");
        registry.set_overlay(&key, overlay(OverlaySource::Asrtu, "old state"));
        registry.set_overlay(&key, different.clone());
        registry.set_overlay(&key, replacement.clone());
        assert_eq!(
            registry.get(&key).unwrap().overlays,
            [replacement, different]
        );
    }

    #[test]
    fn sqlite_record_round_trip_preserves_all_reconstructed_fields() {
        // Match the storage boundary: callers reconstruct the public record from
        // scalar columns and related rows before handing it to the registry.
        let now = start();
        let active = SatRecord {
            key: SatKey::parse_encoded("custom#sstv"),
            primary_label: "AO-123_[SSTV]".into(),
            base_name: "AO-123".into(),
            mode_token: Some("SSTV".into()),
            mode_class: ModeClass::from_str_lossy("imaging"),
            retired: false,
            consecutive_upstream_misses: 2,
            last_seen_upstream_at: Some(now),
            last_fetch_ok: true,
            last_fetch_at: Some(now + TimeDelta::minutes(3)),
            historical_labels: vec!["Earlier SSTV".into(), "Another label".into()],
            auto_aliases: vec!["SSTV retained verbatim".into()],
            manual_aliases: vec!["handpicked".into()],
            reports: vec![report(now, ReportStatus::from_str_lossy("purple"))],
            overlays: vec![OverlayEntry {
                source: "other-provider".into(),
                payload_json: r#"{ "opaque": true }"#.into(),
                observed_at: now,
                expires_at: Some(now + TimeDelta::hours(1)),
            }],
        };
        let retired = SatRecord {
            retired: true,
            consecutive_upstream_misses: 4,
            ..SatRecord::from_label("AO-7_[U/v]")
        };
        let fallback = SatRecord::from_label(OTHER);

        let expected = [active.clone(), fallback.clone(), retired.clone()];
        let restored = SatRegistry::from_records(vec![retired, fallback, active]);
        assert_eq!(restored.records(), expected);
        let round_trip = SatRegistry::from_records(restored.records().to_vec());
        assert_eq!(round_trip.records(), expected);
        for record in &expected {
            assert_eq!(round_trip.get(&record.key), Some(record));
        }
    }

    #[test]
    fn loads_toml_identity_overrides_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path: PathBuf = dir.path().join("satellites.toml");
        std::fs::write(
            &path,
            r#"
            [[satellites]]
            api_name = "AO-91_[FM]"
            identity = "example#fm"
        "#,
        )
        .unwrap();
        let list = SatelliteList::load_from_path(&path).unwrap();
        assert_eq!(list.satellites[0].identity.as_deref(), Some("example#fm"));
        assert!(list.satellites[0].aliases.is_empty());

        std::fs::write(&path, "[[invalid").unwrap();
        assert!(SatelliteList::load_from_path(&path).is_err());
    }
}
