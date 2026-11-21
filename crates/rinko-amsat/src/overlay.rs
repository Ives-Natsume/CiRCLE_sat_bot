//! External telemetry and activity kept separately from AMSAT reception reports.

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::identity::{SatKey, SatTarget};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OverlaySource {
    Asrtu,
    Ariss,
}

impl OverlaySource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Asrtu => "asrtu",
            Self::Ariss => "ariss",
        }
    }

    pub fn attribution(self) -> &'static str {
        match self {
            Self::Asrtu => "ASRTU-1 Group",
            Self::Ariss => "ARISS",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum OverlayPayload {
    CommandedState {
        on: bool,
        detail: String,
    },
    ScheduledWindow {
        start: DateTime<Utc>,
        end: Option<DateTime<Utc>>,
        note: String,
    },
    Announcement {
        text: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverlayEntry {
    pub source: String,
    pub payload_json: String,
    pub observed_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
}

impl OverlayEntry {
    pub fn new(
        source: OverlaySource,
        payload: &OverlayPayload,
        observed_at: DateTime<Utc>,
        expires_at: Option<DateTime<Utc>>,
    ) -> serde_json::Result<Self> {
        Ok(Self {
            source: source.as_str().into(),
            payload_json: serde_json::to_string(payload)?,
            observed_at,
            expires_at,
        })
    }

    pub fn payload(&self) -> serde_json::Result<OverlayPayload> {
        serde_json::from_str(&self.payload_json)
    }

    pub fn is_expired_at(&self, now: DateTime<Utc>) -> bool {
        self.expires_at.is_some_and(|expires_at| now >= expires_at)
    }
}

/// An external fact awaiting resolution to a registry record.
#[derive(Debug, Clone)]
pub struct TargetedOverlay {
    pub target: SatTarget,
    pub overlay: OverlayEntry,
}

impl TargetedOverlay {
    pub fn explicit_key(&self) -> Option<SatKey> {
        self.target.explicit_key()
    }
}

pub trait OverlayProvider: Send + Sync {
    fn source(&self) -> OverlaySource;

    fn poll(&self) -> impl std::future::Future<Output = Result<Vec<TargetedOverlay>>> + Send;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_round_trips_and_expiration_is_inclusive() {
        let now = "2026-11-20T12:00:00Z".parse().unwrap();
        let payload = OverlayPayload::CommandedState {
            on: true,
            detail: "CTCSS=0x5A".into(),
        };
        let entry = OverlayEntry::new(OverlaySource::Asrtu, &payload, now, Some(now)).unwrap();

        assert_eq!(entry.source, "asrtu");
        assert_eq!(entry.payload().unwrap(), payload);
        assert!(entry.is_expired_at(now));
    }
}
