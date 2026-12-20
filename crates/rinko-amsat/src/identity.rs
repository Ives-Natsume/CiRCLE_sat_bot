//! Stable satellite identity, decoupled from upstream naming.
//!
//! # The problem this solves
//!
//! AMSAT labels are upstream-controlled and change without notice. The previous
//! design used the label itself as the primary key, so a rename was
//! indistinguishable from a new satellite: the old entry became an orphan that was
//! polled forever, curated aliases stayed attached to it, and the replacement
//! entry started empty. One upstream rename wiped months of curation.
//!
//! A [`SatKey`] is derived from the satellite designator plus a *canonical payload
//! token*, and never changes once assigned. Labels become mere observations
//! recorded against the key.
//!
//! # Why the canonical token and not the functional class
//!
//! The functional class is the right axis for searching (“show me the FM birds”)
//! but the wrong axis for identity: one satellite routinely carries several payloads
//! in the same class. ISS has `VHF_Digi`, `UHF_Digi` and `APRS`, all
//! [`ModeClass::Data`]; QO-100 has `NB` and `WB`, both [`ModeClass::Linear`]. Keying
//! on the class merged those distinct payloads into one record, so only one of them
//! was polled and the others' aliases disappeared.
//!
//! The canonical token keeps the payload's specific spelling while erasing only
//! formatting differences: `AO-123_[FM]` and `AO-123 FM` produce the same key,
//! `V/u Digi` and `V/u_Digi` converge, but `VHF_Digi` and `UHF_Digi` stay distinct.
//!
//! This module is pure — no I/O, no state.

use super::naming::{self, ModeClass, ParsedLabel};
use serde::{Deserialize, Serialize};

/// A stable internal identity for one satellite payload.
///
/// Rendered as `"<base>#<mode_token>"`, e.g. `"ao123#fm"`, or just `"<base>"` when the
/// satellite has no distinguishable mode (`"rs44"`).
///
/// Treat the inner string as opaque: it is a persistence format, not a display name.
/// Use [`Self::as_str`] for storage and lookups, never for user-facing output —
/// that is what [`crate::SatRecord::primary_label`] is for.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SatKey(String);

impl SatKey {
    /// Derive the key for a parsed label.
    ///
    /// Two labels yield the same key when they name the same designator *and* the
    /// same canonical payload token. Formatting-only changes therefore remain
    /// non-destructive without collapsing sibling payloads that merely share a
    /// functional class.
    pub fn from_parsed(parsed: &ParsedLabel) -> Self {
        let base = naming::normalize(&parsed.base);
        let suffix = parsed
            .mode
            .as_ref()
            .map(|tag| naming::canonical_mode_token(&tag.raw))
            .filter(|s| !s.is_empty());

        let raw = match suffix {
            Some(s) => format!("{base}#{s}"),
            None => base,
        };

        SatKey(raw)
    }

    /// Derive the key directly from an upstream label.
    pub fn from_label(label: &str) -> Self {
        Self::from_parsed(&naming::parse_label(label))
    }

    /// Compose a modeless key from an already-normalised base.
    pub fn compose_modeless(base: &str) -> Self {
        SatKey(naming::normalize(base))
    }

    /// Compose a payload key from a base and a raw or canonical mode token.
    pub fn compose_mode(base: &str, mode: &str) -> Self {
        let base = naming::normalize(base);
        let mode = naming::canonical_mode_token(mode);
        if mode.is_empty() {
            SatKey(base)
        } else {
            SatKey(format!("{base}#{mode}"))
        }
    }

    /// Parse an encoded key, normalising both halves.
    ///
    /// Used by curated identity overrides rather than by upstream labels.
    pub fn parse_encoded(encoded: &str) -> Self {
        match encoded.trim().split_once('#') {
            Some((base, mode)) => Self::compose_mode(base, mode),
            None => Self::compose_modeless(encoded),
        }
    }

    /// Opaque string form, for persistence and map lookups.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Owned key for persistence.
    pub fn encode(&self) -> String {
        self.0.clone()
    }

    /// The designator portion, without the payload suffix.
    pub fn base(&self) -> &str {
        self.0.split_once('#').map_or(&self.0, |(base, _)| base)
    }

    /// The canonical payload token, when the satellite has one.
    pub fn mode_token(&self) -> Option<&str> {
        self.0.split_once('#').map(|(_, mode)| mode)
    }

    /// Whether this key was built with no mode component.
    pub fn is_modeless(&self) -> bool {
        !self.0.contains('#')
    }
}

impl std::fmt::Display for SatKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// How an external data source names the payload it is reporting about.
///
/// Providers describe their target in domain terms and let the registry resolve it.
/// The previous ASRTU integration hard-coded the literal `"AO-123"` and compared it
/// against real labels like `"AO-123_[FM]"`; because those never matched it silently
/// created an orphan record on every poll. Expressing intent instead of a guessed
/// string removes that whole failure mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SatTarget {
    /// An exact key, when the provider already knows it.
    Key(SatKey),
    /// A designator plus optional functional class, e.g. “AO-123, voice”.
    ///
    /// A class is not unique enough to form a key by itself; resolution therefore
    /// happens against the registry (see
    /// [`crate::SatRegistry::resolve_target`]).
    BaseAndClass {
        /// Satellite designator; normalised during resolution.
        base: String,
        /// Functional class, or [`None`] to match a modeless payload.
        class: Option<ModeClass>,
    },
    /// A designator plus a specific payload token, e.g. “ISS, VHF_Digi”.
    BaseAndMode {
        /// Satellite designator; normalised during resolution.
        base: String,
        /// Raw or canonical mode token.
        mode: String,
    },
}

impl SatTarget {
    /// Convenience constructor for the common designator-plus-class case.
    pub fn base_class(base: impl Into<String>, class: Option<ModeClass>) -> Self {
        SatTarget::BaseAndClass {
            base: base.into(),
            class,
        }
    }

    /// Convenience constructor for a designator-plus-payload-token case.
    pub fn base_mode(base: impl Into<String>, mode: impl Into<String>) -> Self {
        SatTarget::BaseAndMode {
            base: base.into(),
            mode: mode.into(),
        }
    }

    /// The key this target denotes when no registry lookup is required.
    ///
    /// A modeless target and an explicit token are fully determined by the target
    /// itself. A class-only target is not: several payloads may share a class, so it
    /// must be resolved against the registry.
    pub fn explicit_key(&self) -> Option<SatKey> {
        match self {
            SatTarget::Key(k) => Some(k.clone()),
            SatTarget::BaseAndMode { base, mode } => Some(SatKey::compose_mode(base, mode)),
            SatTarget::BaseAndClass { base, class: None } => Some(SatKey::compose_modeless(base)),
            SatTarget::BaseAndClass { class: Some(_), .. } => None,
        }
    }
}

/// Why a [`SatTarget`] could not be turned into a single registry key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetError {
    /// No record matches the target.
    NotFound,
    /// Several records match a class-only target.
    Ambiguous(Vec<SatKey>),
}

impl std::fmt::Display for TargetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TargetError::NotFound => f.write_str("no matching satellite"),
            TargetError::Ambiguous(keys) => {
                let keys: Vec<&str> = keys.iter().map(SatKey::as_str).collect();
                write!(f, "ambiguous target; matches {}", keys.join(", "))
            }
        }
    }
}

impl std::error::Error for TargetError {}

// ─── Tests ──────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn key(label: &str) -> String {
        SatKey::from_label(label).as_str().to_string()
    }

    #[test]
    fn derives_stable_keys() {
        assert_eq!(key("AO-123_[FM]"), "ao123#fm");
        assert_eq!(key("AO-91_[FM]"), "ao91#fm");
        assert_eq!(key("RS-44"), "rs44");
        assert_eq!(key("TEVEL2-1"), "tevel21");
    }

    /// Formatting-only changes must not change the key. Payload-level token changes
    /// are intentionally *not* inferred here; those need an explicit identity map.
    #[test]
    fn survives_formatting_changes() {
        assert_eq!(key("AO-7_[V/a]"), key("AO-7 V/a"));
        assert_eq!(key("FO-118[H/u]"), key("FO-118_[H/u]"));
        assert_eq!(key("AO-123_[FM]"), key("AO-123 FM"));
        assert_eq!(key("INCA-2_[V/u Digi]"), key("INCA-2_[V/u_Digi]"));
        // Decoration and case are irrelevant.
        assert_eq!(key("ao-123_[fm]"), key("AO-123_[FM]"));
    }

    /// A shared functional class is not a shared payload.
    #[test]
    fn sibling_payloads_in_one_class_stay_distinct() {
        assert_ne!(key("ISS_[VHF_Digi]"), key("ISS_[UHF_Digi]"));
        assert_ne!(key("ISS_[UHF_Digi]"), key("ISS_[APRS]"));
        assert_ne!(key("QO-100_[NB]"), key("QO-100_[WB]"));
        assert_ne!(key("FO-126_[VHF_TLM]"), key("FO-126_[UHF_TLM]"));
        assert_ne!(key("AO-7_[U/v]"), key("AO-7_[V/a]"));
        assert_ne!(key("Foo_[SSTV]"), key("Foo_[SSDV]"));
    }

    /// Distinct payloads on one satellite must stay distinct.
    #[test]
    fn sibling_payloads_get_distinct_keys() {
        let fm = key("IO-86_[FM]");
        let aprs = key("IO-86_[APRS]");
        let ssdv = key("IO-86_[SSDV]");
        assert_ne!(fm, aprs);
        assert_ne!(fm, ssdv);
        assert_ne!(aprs, ssdv);
        // …while still sharing a base.
        for k in [&fm, &aprs, &ssdv] {
            assert_eq!(SatKey(k.clone()).base(), "io86");
        }
    }

    /// Unknown tokens fall back to their raw spelling so distinct unknown payloads
    /// are not merged into a single bucket.
    #[test]
    fn unknown_modes_do_not_collide() {
        let a = key("NewSat_[QQQ]");
        let b = key("NewSat_[ZZZ]");
        assert_ne!(a, b, "distinct unknown payloads must not merge");
        assert_eq!(a, "newsat#qqq");
    }

    #[test]
    fn exposes_base_and_modelessness() {
        let k = SatKey::from_label("AO-123_[FM]");
        assert_eq!(k.base(), "ao123");
        assert!(!k.is_modeless());

        let k = SatKey::from_label("RS-44");
        assert_eq!(k.base(), "rs44");
        assert!(k.is_modeless());
    }

    /// A provider expressing a specific payload must land on the same key as the
    /// label. This is precisely what the old hard-coded `"AO-123"` failed to do.
    #[test]
    fn payload_target_resolves_to_label_key() {
        let from_label = SatKey::from_label("AO-123_[FM]");
        let from_target = SatTarget::base_mode("AO-123", "FM")
            .explicit_key()
            .expect("payload target is explicit");
        assert_eq!(from_label, from_target);
    }

    #[test]
    fn modeless_target_resolves() {
        let from_label = SatKey::from_label("RS-44");
        let from_target = SatTarget::base_class("RS-44", None)
            .explicit_key()
            .expect("modeless target is explicit");
        assert_eq!(from_label, from_target);
    }

    /// A class-only target cannot be turned into a key without the registry.
    #[test]
    fn class_target_requires_registry() {
        assert!(
            SatTarget::base_class("AO-123", Some(ModeClass::Voice))
                .explicit_key()
                .is_none()
        );
    }

    #[test]
    fn key_target_passes_through() {
        let k = SatKey::from_label("AO-91_[FM]");
        assert_eq!(SatTarget::Key(k.clone()).explicit_key(), Some(k));
    }

    #[test]
    fn encoded_keys_round_trip() {
        let k = SatKey::from_label("ISS_[VHF_Digi]");
        assert_eq!(SatKey::parse_encoded(k.as_str()), k);
        assert_eq!(
            SatKey::parse_encoded("AO-123"),
            SatKey::from_label("AO-123")
        );
    }

    #[test]
    fn empty_label_yields_empty_key() {
        assert_eq!(key(""), "");
        assert_eq!(key("   "), "");
    }
}
