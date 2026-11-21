//! AMSAT satellite identity, state reconciliation, search, and upstream adapters.

pub mod api_client;
pub mod identity;
pub mod naming;
pub mod overlay;
pub mod providers;
pub mod query;
pub mod registry;
pub mod types;

pub use identity::SatKey;
pub use naming::{ModeClass, ParsedLabel};
pub use overlay::{OverlayEntry, OverlayPayload, OverlaySource};
pub use query::{Outcome, QueryEngine, Suggestions};
pub use registry::{
    DriftReport, ReconcileOutcome, RetirePolicy, SatRegistry, SatSnapshot, SatelliteConfigEntry,
    SatelliteList,
};
pub use types::{AmsatReport, HourlyBucket, ReportStatus, SatRecord};
