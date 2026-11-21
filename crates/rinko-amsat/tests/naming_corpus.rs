//! Corpus-level guarantees for label parsing, checked against the real
//! `assets/satellites.toml` rather than hand-picked examples.
//!
//! The previous parser passed its own unit tests while mis-parsing roughly 46% of
//! production labels, because those tests only covered invented inputs. These tests
//! exist so that class of regression cannot recur: they load whatever labels are
//! actually cached and assert corpus-wide invariants.

use chrono::{DateTime, Utc};
use rinko_amsat::SatKey;
use rinko_amsat::naming::{ModeClass, derive_aliases, normalize, parse_label};
use rinko_amsat::query::search;
use rinko_amsat::{RetirePolicy, SatRecord, SatRegistry, SatelliteList};

const CORPUS_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../assets/satellites.toml");

/// Read every `api_name` from the curated satellite list.
///
/// Parsed with a light scan rather than the TOML crate so the test stays useful
/// even if the file schema drifts.
fn corpus() -> Vec<String> {
    let path = CORPUS_PATH;
    let raw = std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("cannot read satellite list at {path}: {e}"));

    raw.lines()
        .filter_map(|line| {
            let line = line.trim();
            let rest = line.strip_prefix("api_name")?.trim_start();
            let rest = rest.strip_prefix('=')?.trim();
            let inner = rest.strip_prefix('"')?;
            let end = inner.find('"')?;
            Some(inner[..end].to_string())
        })
        .collect()
}

#[test]
fn corpus_is_present_and_plausible() {
    let labels = corpus();
    assert!(
        labels.len() >= 50,
        "corpus looks truncated: {} labels",
        labels.len()
    );
}

/// The curated TOML must still deserialize after adding the optional identity
/// override field. A schema mistake here would disable all curated aliases.
#[test]
fn curated_list_deserialises_with_identity_field() {
    let list = SatelliteList::load_from_path(std::path::Path::new(CORPUS_PATH))
        .expect("load curated list");

    assert!(list.satellites.len() >= 50);
    assert!(
        list.satellites.iter().all(|entry| entry.identity.is_none()),
        "the shipped list should not need identity overrides"
    );
}

/// Every bracketed label must yield a mode. The old whitelist-gated parser failed
/// this for tokens such as `SSDV`, `MUSIC`, `UHF_DIGI` and `GFSK` — about 46% of
/// the corpus — silently collapsing them into the base name.
#[test]
fn every_bracketed_label_yields_a_mode() {
    let mut failures = Vec::new();

    for label in corpus() {
        if !label.contains('[') {
            continue;
        }
        let parsed = parse_label(&label);
        if parsed.mode.is_none() {
            failures.push(label);
        }
    }

    assert!(
        failures.is_empty(),
        "labels with bracket notation produced no mode: {failures:?}"
    );
}

/// Bases must be free of the decoration left behind by suffix removal.
///
/// A stale trailing `_` (as in `AO-123_`) was previously masked by the search
/// normaliser dropping punctuation, but it corrupts any grouping keyed on the base
/// name — exactly what identity resolution will rely on.
#[test]
fn bases_are_clean() {
    let mut dirty = Vec::new();

    for label in corpus() {
        let parsed = parse_label(&label);
        let base = &parsed.base;

        let bad = base.is_empty()
            || base.ends_with('_')
            || base.ends_with('-')
            || base.ends_with(' ')
            || base.contains('[')
            || base.contains(']')
            || base.contains('(')
            || base.contains(')');

        if bad {
            dirty.push(format!("{label:?} -> {base:?}"));
        }
    }

    assert!(dirty.is_empty(), "unclean bases: {dirty:?}");
}

/// Report classification coverage and require that the corpus is fully classified.
///
/// If AMSAT introduces a new mode token this test fails loudly with the offending
/// label, which is the intended signal to add a mapping — rather than letting search
/// quality decay unnoticed.
#[test]
fn corpus_modes_are_fully_classified() {
    let mut unknown = Vec::new();

    for label in corpus() {
        let parsed = parse_label(&label);
        if let Some(mode) = &parsed.mode
            && mode.class == ModeClass::Unknown
        {
            unknown.push(format!("{label:?} -> raw mode {:?}", mode.raw));
        }
    }

    assert!(
        unknown.is_empty(),
        "unclassified mode tokens (add them to classify_mode_token): {unknown:?}"
    );
}

/// Every label must become searchable without human curation.
///
/// 45% of the corpus shipped with an empty alias list, making those satellites
/// reachable only by typing the full decorated label.
#[test]
fn every_label_gets_usable_aliases() {
    let mut bare = Vec::new();

    for label in corpus() {
        let parsed = parse_label(&label);
        let aliases = derive_aliases(&parsed);

        // The collapsed base must always be derivable — that is the short form
        // operators actually type.
        let base_norm: String = parsed
            .base
            .to_lowercase()
            .chars()
            .filter(|c| c.is_alphanumeric())
            .collect();

        if !aliases.contains(&base_norm) {
            bare.push(format!("{label:?} -> {aliases:?} (missing {base_norm:?})"));
        }
    }

    assert!(bare.is_empty(), "labels lacking a base alias: {bare:?}");
}

/// Aliases must be normalised and duplicate-free, since the search index will treat
/// them as lookup keys.
#[test]
fn aliases_are_normalised_and_unique() {
    for label in corpus() {
        let parsed = parse_label(&label);
        let aliases = derive_aliases(&parsed);

        let mut seen = std::collections::HashSet::new();
        for alias in &aliases {
            assert!(
                alias.chars().all(|c| c.is_alphanumeric()),
                "alias {alias:?} for {label:?} is not normalised"
            );
            assert!(
                seen.insert(alias.clone()),
                "duplicate alias {alias:?} for {label:?}"
            );
        }
    }
}

/// Multi-payload satellites must share a base, so that one satellite's entries can
/// be grouped. `IO-86_[APRS]`, `IO-86_[FM]` and `IO-86_[SSDV]` are the canonical case.
#[test]
fn sibling_payloads_share_a_base() {
    use std::collections::HashMap;

    let mut by_base: HashMap<String, Vec<String>> = HashMap::new();
    for label in corpus() {
        let parsed = parse_label(&label);
        by_base.entry(parsed.base).or_default().push(label);
    }

    let io86 = by_base
        .get("IO-86")
        .expect("IO-86 payloads should group under a single base");
    assert!(
        io86.len() >= 2,
        "expected multiple IO-86 payloads, found {io86:?}"
    );
}

/// Sibling payloads must not collapse into one identity just because they share a
/// functional class. These are the real labels that exposed the class-keyed bug.
#[test]
fn sibling_payloads_have_distinct_keys() {
    let pairs = [
        ("ISS_[VHF_Digi]", "ISS_[UHF_Digi]"),
        ("ISS_[UHF_Digi]", "ISS_[APRS]"),
        ("QO-100_[NB]", "QO-100_[WB]"),
        ("FO-126_[VHF_TLM]", "FO-126_[UHF_TLM]"),
        ("AO-7_[U/v]", "AO-7_[V/a]"),
        ("FO-126_[UHF_TLM]", "FO-126_[5.8G_TLM]"),
    ];

    for (left, right) in pairs {
        assert_ne!(
            SatKey::from_label(left),
            SatKey::from_label(right),
            "{left} and {right} must not share a key"
        );
    }
}

/// Only formatting variants may share a key, as with
/// `INCA-2_[V/u Digi]` and `INCA-2_[V/u_Digi]` when both appear.
#[test]
fn corpus_key_collisions_are_explained_formatting_variants() {
    use std::collections::HashMap;

    let mut by_key: HashMap<SatKey, Vec<String>> = HashMap::new();
    for label in corpus() {
        by_key
            .entry(SatKey::from_label(&label))
            .or_default()
            .push(label);
    }

    for (key, labels) in by_key.into_iter().filter(|(_, labels)| labels.len() > 1) {
        let spelling = normalize(&labels[0]);
        assert!(
            labels[1..].iter().all(|label| normalize(label) == spelling),
            "key {key} merges distinct labels: {labels:?}",
        );
    }
}

/// Aliases such as `2vhfdigi`, `1music` and `83s` must not be generated by
/// stripping an arbitrary prefix; they collided across unrelated satellites.
#[test]
fn no_cross_satellite_suffix_aliases() {
    let forbidden = ["1music", "2music", "2vhfdigi", "83s", "95s"];

    for label in corpus() {
        let parsed = parse_label(&label);
        let aliases = derive_aliases(&parsed);
        for alias in forbidden {
            assert!(
                !aliases.contains(&alias.to_string()),
                "{label:?} derived cross-satellite alias {alias:?}: {aliases:?}"
            );
        }
    }
}

/// Reconciling the whole real corpus must not create duplicate records. This is
/// the regression that produced two `ISS_[VHF_Digi]` entries in the old snapshot.
#[test]
fn registry_has_one_record_per_corpus_key() {
    use std::collections::HashSet;

    let labels = corpus();
    let mut registry = SatRegistry::new();
    let now = "2026-11-20T00:00:00Z".parse::<DateTime<Utc>>().unwrap();
    let drift = registry
        .reconcile_upstream(&labels, None, RetirePolicy::default(), now)
        .drift;

    let keys: HashSet<SatKey> = labels
        .iter()
        .map(|label| SatKey::from_label(label))
        .collect();
    assert_eq!(
        registry.len(),
        keys.len(),
        "duplicate record created while observing the corpus"
    );
    assert!(
        drift.collisions.is_empty(),
        "unexpected identity collisions: {:?}",
        drift.collisions
    );

    let targets = registry.fetch_targets();
    let unique_targets: HashSet<_> = targets.iter().map(|(key, _)| key.clone()).collect();
    assert_eq!(unique_targets, keys, "one fetch target per retained key");
}

/// End-to-end search over the real cached corpus: the exact sibling queries the
/// user reported must resolve to the right payload, not to its neighbour.
#[test]
fn iss_and_qo100_queries_resolve_to_the_right_payload() {
    let records: Vec<SatRecord> = corpus()
        .iter()
        .map(|label| SatRecord::from_label(label))
        .collect();

    for (query, expected) in [
        ("iss vhf digi", "ISS_[VHF_Digi]"),
        ("iss uhf digi", "ISS_[UHF_Digi]"),
        ("iss aprs", "ISS_[APRS]"),
        ("qo100 nb", "QO-100_[NB]"),
        ("qo100 wb", "QO-100_[WB]"),
    ] {
        let found: Vec<String> = search(&records, query)
            .entries()
            .iter()
            .map(|record| record.primary_label.clone())
            .collect();
        assert_eq!(found, vec![expected.to_string()], "query {query:?}");
    }
}
