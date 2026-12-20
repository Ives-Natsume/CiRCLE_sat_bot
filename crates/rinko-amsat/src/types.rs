use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::identity::SatKey;
use crate::naming::{self, ModeClass, ParsedLabel};
use crate::overlay::OverlayEntry;

/// The normalized outcome of an AMSAT reception report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ReportStatus {
    Blue,
    Yellow,
    Orange,
    Red,
    Purple,
    Unknown,
}

impl ReportStatus {
    /// Stable lowercase value for storage.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Blue => "blue",
            Self::Yellow => "yellow",
            Self::Orange => "orange",
            Self::Red => "red",
            Self::Purple => "purple",
            Self::Unknown => "unknown",
        }
    }

    /// Accepts both persisted values and upstream report descriptions.
    pub fn from_str_lossy(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "blue" | "heard" | "transponder/repeater active" => Self::Blue,
            "yellow" | "telemetry only" | "telemetry/beacon only" => Self::Yellow,
            "orange" | "conflicting reports" => Self::Orange,
            "red" | "not heard" | "no signal" => Self::Red,
            "purple" | "crew active" | "iss crew (voice) active" => Self::Purple,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AmsatReport {
    pub callsign: String,
    pub reported_at: DateTime<Utc>,
    pub status: ReportStatus,
    pub grid_square: String,
}

impl AmsatReport {
    pub(crate) fn normalize_fields(&mut self) {
        self.callsign = self.callsign.trim().to_ascii_uppercase();
        let grid = self.grid_square.trim();
        self.grid_square = match grid.to_ascii_lowercase().as_str() {
            "" | "null" | "n/a" | "na" | "none" | "unknown" | "-" | "--" => String::new(),
            _ => grid.to_owned(),
        };
    }

    /// The UTC reporting hour in `YYYY-MM-DDTHH` format.
    pub fn bucket_hour(&self) -> String {
        self.reported_at.format("%Y-%m-%dT%H").to_string()
    }
}

/// A group of reports for the same UTC hour.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HourlyBucket {
    pub bucket_hour: String,
    pub reports: Vec<AmsatReport>,
}

/// The domain record and its complete persistence representation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SatRecord {
    pub key: SatKey,
    pub primary_label: String,
    pub base_name: String,
    pub mode_token: Option<String>,
    pub mode_class: ModeClass,
    pub retired: bool,
    pub consecutive_upstream_misses: u32,
    pub last_seen_upstream_at: Option<DateTime<Utc>>,
    pub last_fetch_ok: bool,
    pub last_fetch_at: Option<DateTime<Utc>>,
    pub historical_labels: Vec<String>,
    pub auto_aliases: Vec<String>,
    pub manual_aliases: Vec<String>,
    pub reports: Vec<AmsatReport>,
    pub overlays: Vec<OverlayEntry>,
}

impl SatRecord {
    /// Build an unobserved record from a label.
    pub fn from_label(label: &str) -> Self {
        let parsed = naming::parse_label(label);
        Self::from_parsed(SatKey::from_parsed(&parsed), &parsed)
    }

    pub(crate) fn from_parsed(key: SatKey, parsed: &ParsedLabel) -> Self {
        Self {
            key,
            primary_label: parsed.raw.clone(),
            base_name: parsed.base.clone(),
            mode_token: parsed.mode.as_ref().map(|mode| mode.raw.clone()),
            mode_class: parsed
                .mode
                .as_ref()
                .map_or(ModeClass::Unknown, |mode| mode.class),
            retired: false,
            consecutive_upstream_misses: 0,
            last_seen_upstream_at: None,
            last_fetch_ok: false,
            last_fetch_at: None,
            historical_labels: Vec::new(),
            auto_aliases: naming::derive_aliases(parsed),
            manual_aliases: Vec::new(),
            reports: Vec::new(),
            overlays: Vec::new(),
        }
    }

    /// Adopt the current spelling and keep previous and alternate labels searchable.
    pub(crate) fn observe_labels(&mut self, parsed: &ParsedLabel, labels: &[String]) {
        if self.primary_label != parsed.raw {
            let old = std::mem::replace(&mut self.primary_label, parsed.raw.clone());
            self.historical_labels.push(old);
        }
        self.historical_labels.extend(
            labels
                .iter()
                .filter(|label| **label != self.primary_label)
                .cloned(),
        );
        self.historical_labels
            .retain(|label| *label != self.primary_label);
        self.historical_labels.sort();
        self.historical_labels.dedup();

        self.base_name.clone_from(&parsed.base);
        self.mode_token = parsed.mode.as_ref().map(|mode| mode.raw.clone());
        self.mode_class = parsed
            .mode
            .as_ref()
            .map_or(ModeClass::Unknown, |mode| mode.class);

        let mut aliases: BTreeSet<_> = naming::derive_aliases(parsed).into_iter().collect();
        for label in &self.historical_labels {
            let historical = naming::parse_label(label);
            // A historical label is searchable. Only spellings of the same base
            // contribute derived shortcuts to the current record.
            if naming::normalize(&historical.base) == naming::normalize(&parsed.base) {
                aliases.extend(naming::derive_aliases(&historical));
            }
        }
        self.auto_aliases = aliases.into_iter().collect();
    }

    pub fn all_aliases(&self) -> impl Iterator<Item = &String> {
        self.manual_aliases.iter().chain(&self.auto_aliases)
    }

    /// Group stored reports by hour, newest hour first.
    pub fn hourly_buckets(&self) -> Vec<HourlyBucket> {
        let mut hours = BTreeMap::<_, Vec<_>>::new();
        for report in &self.reports {
            hours
                .entry(report.bucket_hour())
                .or_default()
                .push(report.clone());
        }
        hours
            .into_iter()
            .rev()
            .map(|(bucket_hour, reports)| HourlyBucket {
                bucket_hour,
                reports,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_round_trips_through_persisted_values() {
        for (upstream, status) in [
            (" Heard ", ReportStatus::Blue),
            ("Telemetry Only", ReportStatus::Yellow),
            ("Conflicting reports", ReportStatus::Orange),
            ("Not Heard", ReportStatus::Red),
            ("Crew Active", ReportStatus::Purple),
            ("unrecognized", ReportStatus::Unknown),
        ] {
            assert_eq!(ReportStatus::from_str_lossy(upstream), status);
            assert_eq!(ReportStatus::from_str_lossy(status.as_str()), status);
        }
    }

    #[test]
    fn reports_bucket_in_utc_across_a_date_boundary() {
        let report = AmsatReport {
            callsign: "W1AW".into(),
            reported_at: "2026-11-20T01:55:00+02:00".parse().unwrap(),
            status: ReportStatus::Blue,
            grid_square: "FN31".into(),
        };
        assert_eq!(report.bucket_hour(), "2026-11-19T23");
        let mut record = SatRecord::from_label("AO-91_[FM]");
        record.reports.push(report.clone());
        assert_eq!(
            record.hourly_buckets(),
            vec![HourlyBucket {
                bucket_hour: "2026-11-19T23".into(),
                reports: vec![report],
            }]
        );
    }
}
