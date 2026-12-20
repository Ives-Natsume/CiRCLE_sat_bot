//! Satellite search: candidate generation, scoring and ranking.
//!
//! # Design
//!
//! Search is expressed as a **pipeline that always produces an ordered result**,
//! rather than a chain of early-returning exact-match attempts. The previous
//! implementation tried three exact comparisons in sequence and returned the first
//! non-empty set, which produced two user-visible defects:
//!
//! - A single typo yielded zero results, with no suggestion.
//! - Results came back in `satellite_list.toml` file order, so `"iss"` returned
//!   several entries with no indication of which was most relevant.
//!
//! Here every entry is scored, matches are sorted by [`MatchKind`] then score, and a
//! miss returns [`Suggestions`] instead of nothing.
//!
//! # Layers
//!
//! | Layer | Example query | Mechanism |
//! |---|---|---|
//! | Exact label / alias | `ao91`, `AO-91_[FM]` | normalised equality |
//! | Historical label | old spelling after a rename | normalised `historical_labels` |
//! | Exact mode | `sstv`, `codec2`, `u/v` | normalised payload token |
//! | Category | `fm`, `imaging`, `linear` | [`ModeClass`] keyword tables |
//! | Prefix / substring | `iss`, `tevel` | normalised `starts_with` / `contains` |
//! | Ambiguous alias | `44`, shared by several satellites | shared derived alias |
//! | Fuzzy | `ao9l`, `arcticsatt` | Jaro-Winkler over labels and aliases |
//!
//! This module is pure: it borrows a slice of entries and performs no I/O.

use super::naming::{ModeClass, is_band, is_band_qualifier, is_legacy_separator, normalize};
use super::types::SatRecord;
use std::collections::{HashMap, HashSet};
use strsim::jaro_winkler;

/// Maximum entries returned for a single query.
///
/// Category searches (`"fm"`) can legitimately match dozens of satellites; the
/// renderer cannot usefully draw that many, so results are capped after ranking.
pub const MAX_RESULTS: usize = 12;

/// Number of alternatives offered when a query finds nothing.
pub const MAX_SUGGESTIONS: usize = 3;

/// Similarity floor for fuzzy matching.
///
/// The old engine used 0.95, which tolerates roughly a single character of
/// difference and therefore almost never fired. 0.84 admits realistic typos
/// (`ao9l` → `ao91`) while [`min_similarity_for`] tightens the bar for short
/// queries, where Jaro-Winkler's prefix bonus makes unrelated strings score high.
const FUZZY_THRESHOLD: f64 = 0.84;

/// Maximum edit distance tolerated between a query and a candidate.
///
/// Jaro-Winkler alone cannot separate a genuine typo from a query that shares a
/// long prefix but degenerates afterwards — measured against the real corpus,
/// `"arcticsatt"` → `"arcticsat1"` scores 0.96 while the junk query
/// `"arcticsat9zz"` → `"arcticsat1"` still scores 0.93. Since no single threshold
/// separates them, fuzzy candidates must additionally survive a bounded edit
/// distance, which *does* penalise the extra garbage characters.
const MAX_EDIT_DISTANCE: usize = 2;

/// Similarity floor for offering a suggestion after a failed search.
///
/// Deliberately below [`FUZZY_THRESHOLD`]: a near miss is not good enough to
/// auto-select, but is still worth proposing.
const SUGGEST_THRESHOLD: f64 = 0.62;

/// How a query matched an entry. Ordering is significant — [`Ord`] is derived so
/// that stronger match kinds sort first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MatchKind {
    /// Query equals the full current label, e.g. `"AO-91_[FM]"`.
    ExactLabel,
    /// Query equals a label this record used to carry.
    HistoricalLabel,
    /// Query equals a curated alias — human-supplied knowledge outranks derived data.
    CuratedAlias,
    /// Query equals the satellite base designator, e.g. `"ao91"`.
    BaseName,
    /// Query equals a machine-derived alias, e.g. `"ao91fm"`.
    DerivedAlias,
    /// Query equals a derived alias owned by several records, e.g. `"44"`.
    AmbiguousAlias,
    /// Query equals the mode token or its band-qualified payload descriptor.
    ExactMode,
    /// Query names a mode category or one of its keywords.
    Category,
    /// Query is a leading fragment, e.g. `"arctic"`.
    Prefix,
    /// Query appears somewhere in the label.
    Substring,
    /// Approximate match within [`FUZZY_THRESHOLD`].
    Fuzzy,
}

impl MatchKind {
    /// Short label for logs and diagnostics.
    pub fn as_str(self) -> &'static str {
        match self {
            MatchKind::ExactLabel => "exact-label",
            MatchKind::HistoricalLabel => "historical-label",
            MatchKind::CuratedAlias => "curated-alias",
            MatchKind::BaseName => "base-name",
            MatchKind::DerivedAlias => "derived-alias",
            MatchKind::ExactMode => "exact-mode",
            MatchKind::Category => "category",
            MatchKind::Prefix => "prefix",
            MatchKind::Substring => "substring",
            MatchKind::AmbiguousAlias => "ambiguous-alias",
            MatchKind::Fuzzy => "fuzzy",
        }
    }
}

/// A scored search hit.
#[derive(Debug, Clone)]
pub struct Hit<'a> {
    /// The matched entry.
    pub entry: &'a SatRecord,
    /// How it matched.
    pub kind: MatchKind,
    /// Confidence in `0.0..=1.0`. Exact matches score `1.0`.
    pub score: f64,
}

/// Alternatives offered when a query matches nothing.
///
/// Lets the caller answer "did you mean …?" instead of an opaque failure.
#[derive(Debug, Clone, Default)]
pub struct Suggestions {
    /// Candidate labels, most similar first.
    pub labels: Vec<String>,
}

impl Suggestions {
    /// Whether any alternative was found.
    pub fn is_empty(&self) -> bool {
        self.labels.is_empty()
    }
}

/// Outcome of a search.
#[derive(Debug, Clone)]
pub enum Outcome<'a> {
    /// At least one entry matched, ranked best-first.
    Hits(Vec<Hit<'a>>),
    /// Nothing matched; `Suggestions` may offer near misses.
    Miss(Suggestions),
}

impl<'a> Outcome<'a> {
    /// Matched entries in rank order, discarding scores.
    ///
    /// Convenience for the render path, which only needs the entries.
    pub fn entries(&self) -> Vec<&'a SatRecord> {
        match self {
            Outcome::Hits(hits) => hits.iter().map(|h| h.entry).collect(),
            Outcome::Miss(_) => Vec::new(),
        }
    }
}

/// Tighten the fuzzy threshold for short queries.
///
/// Jaro-Winkler weights common prefixes heavily, so two- and three-character
/// queries score highly against many unrelated labels. Requiring near-exactness at
/// short lengths keeps `"ao"` from matching every AMSAT-OSCAR satellite.
fn min_similarity_for(query_len: usize) -> f64 {
    match query_len {
        0..=2 => 1.01, // unreachable: effectively disables fuzzy matching
        3 => 0.94,
        4 => 0.90,
        _ => FUZZY_THRESHOLD,
    }
}

/// Whether `candidate` is a plausible correction of `needle`.
///
/// Requires *both* a high similarity score and a small edit distance. The two
/// criteria fail in different directions — similarity is blind to appended
/// garbage, edit distance is blind to transpositions — so together they admit real
/// typos while rejecting queries that merely start the same way.
fn is_plausible_typo(candidate: &str, needle: &str) -> Option<f64> {
    let score = jaro_winkler(candidate, needle);
    if score < min_similarity_for(needle.chars().count()) {
        return None;
    }

    // Scale the allowance with query length: a 4-character query gets one edit,
    // longer ones get the full budget.
    let budget = if needle.chars().count() <= 4 {
        1
    } else {
        MAX_EDIT_DISTANCE
    };

    if strsim::levenshtein(candidate, needle) <= budget {
        Some(score)
    } else {
        None
    }
}

/// A borrowed view of the records to search.
#[derive(Debug, Clone, Copy)]
pub struct QueryEngine<'a> {
    entries: &'a [SatRecord],
}

impl<'a> QueryEngine<'a> {
    pub fn new(entries: &'a [SatRecord]) -> Self {
        Self { entries }
    }

    pub fn search(&self, query: &str) -> Outcome<'a> {
        search(self.entries, query)
    }
}

/// Search for one or more targets, drawing from each ranked list in turn.
pub fn search<'a>(entries: &'a [SatRecord], query: &str) -> Outcome<'a> {
    let parts = split_targets(query);
    let Some(&first) = parts.first() else {
        return Outcome::Miss(Suggestions::default());
    };
    let alias_owners = alias_owner_counts(entries);
    let mut pending: Vec<_> = parts
        .iter()
        .map(|part| ranked_hits(entries, part, &alias_owners).into_iter())
        .collect();

    let hits = if let [only] = pending.as_mut_slice() {
        only.take(MAX_RESULTS).collect()
    } else {
        let mut merged = Vec::new();
        let mut seen = HashSet::new();
        while !pending.is_empty() {
            for ranked in &mut pending {
                if let Some(hit) = ranked.find(|hit| seen.insert(&hit.entry.key)) {
                    merged.push(hit);
                }
                if merged.len() == MAX_RESULTS {
                    return Outcome::Hits(merged);
                }
            }
            pending.retain(|ranked| ranked.len() > 0);
        }
        merged
    };

    if hits.is_empty() {
        Outcome::Miss(suggest(entries, first))
    } else {
        Outcome::Hits(hits)
    }
}

/// Split only at top-level slashes, then keep adjacent recognized band names
/// together. Byte ranges preserve the original spelling of each term.
fn split_targets(query: &str) -> Vec<&str> {
    let mut brackets = Vec::new();
    let mut segments = Vec::new();
    let mut start = 0;
    for (index, ch) in query.char_indices() {
        match ch {
            '[' => brackets.push(']'),
            '(' => brackets.push(')'),
            '{' => brackets.push('}'),
            ']' | ')' | '}' if brackets.last() == Some(&ch) => {
                brackets.pop();
            }
            '/' if brackets.is_empty() => {
                segments.push((start, index));
                start = index + 1;
            }
            _ => {}
        }
    }
    segments.push((start, query.len()));

    let mut segments = segments.into_iter().peekable();
    let mut targets = Vec::new();
    while let Some((start, end)) = segments.next() {
        let first = query[start..end].trim();
        if first.is_empty() {
            continue;
        }
        let mut target_end = end;
        if first
            .rsplit(is_legacy_separator)
            .next()
            .is_some_and(is_band)
            && let Some(&(next_start, next_end)) = segments.peek()
            && query[next_start..next_end]
                .trim()
                .split(is_legacy_separator)
                .next()
                .is_some_and(is_band)
        {
            segments.next();
            target_end = next_end;
        }
        targets.push(query[start..target_end].trim());
    }
    targets
}

/// Score every entry against a single-target query and rank the matches.
fn ranked_hits<'a>(
    entries: &'a [SatRecord],
    query: &str,
    alias_owners: &HashMap<String, usize>,
) -> Vec<Hit<'a>> {
    let needle = normalize(query);
    if needle.is_empty() {
        return Vec::new();
    }

    let category = category_for(&needle);
    let mut hits: Vec<_> = entries
        .iter()
        .filter_map(|entry| {
            let hit = score_entry(entry, &needle, category, alias_owners)?;
            let latest_report = entry.reports.iter().map(|report| report.reported_at).max();
            Some((hit, latest_report))
        })
        .collect();

    hits.sort_by(|(a, a_latest), (b, b_latest)| {
        a.kind
            .cmp(&b.kind)
            .then_with(|| b.score.total_cmp(&a.score))
            .then_with(|| b_latest.cmp(a_latest))
            .then_with(|| a.entry.primary_label.cmp(&b.entry.primary_label))
    });

    // Suppress weak matches whenever a confident one exists. Without this, an exact
    // query like "AO-91_[FM]" also drags in fuzzy neighbours such as "AO-123_[FM]",
    // which is noise the renderer would faithfully draw.
    if hits
        .first()
        .is_some_and(|(hit, _)| hit.kind <= MatchKind::Category)
    {
        hits.retain(|(hit, _)| hit.kind <= MatchKind::Category);
    }

    hits.into_iter().map(|(hit, _)| hit).collect()
}

/// Count how many records own each derived alias.
///
/// A derived alias shared by several records (`"44"` → RS-44 and NO-44) must not be
/// treated as an exact match. Curated aliases are intentionally not counted: a human
/// may deliberately attach one nickname to several payloads of the same satellite.
fn alias_owner_counts(entries: &[SatRecord]) -> HashMap<String, usize> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for entry in entries {
        let mut seen = HashSet::new();
        for alias in &entry.auto_aliases {
            let alias = normalize(alias);
            if seen.insert(alias.clone()) {
                *counts.entry(alias).or_insert(0) += 1;
            }
        }
    }
    counts
}

/// Determine the best match for one entry, or [`None`] if it does not match.
///
/// Checks run strongest-first and return immediately, so each entry is classified
/// by its most significant match.
fn score_entry<'a>(
    entry: &'a SatRecord,
    needle: &str,
    category: Option<ModeClass>,
    alias_owners: &HashMap<String, usize>,
) -> Option<Hit<'a>> {
    let label_norm = normalize(&entry.primary_label);
    let base_norm = normalize(&entry.base_name);

    let hit = |kind: MatchKind, score: f64| Some(Hit { entry, kind, score });

    if label_norm == needle {
        return hit(MatchKind::ExactLabel, 1.0);
    }

    if entry
        .historical_labels
        .iter()
        .any(|label| normalize(label) == needle)
    {
        return hit(MatchKind::HistoricalLabel, 1.0);
    }

    // Curated aliases carry human intent and outrank derived ones.
    if entry.manual_aliases.iter().any(|a| normalize(a) == needle) {
        return hit(MatchKind::CuratedAlias, 1.0);
    }

    if base_norm == needle {
        return hit(MatchKind::BaseName, 1.0);
    }

    if entry.auto_aliases.iter().any(|a| normalize(a) == needle) {
        let owners = alias_owners.get(needle).copied().unwrap_or(1);
        return if owners > 1 {
            hit(MatchKind::AmbiguousAlias, 0.55)
        } else {
            hit(MatchKind::DerivedAlias, 1.0)
        };
    }

    if entry.mode_token.as_deref().is_some_and(|mode| {
        normalize(mode) == needle
            || mode
                .rsplit_once(is_legacy_separator)
                .is_some_and(|(band, payload)| {
                    is_band_qualifier(band.trim_end_matches(is_legacy_separator))
                        && normalize(payload) == needle
                })
    }) {
        return hit(MatchKind::ExactMode, 1.0);
    }

    // Class keywords also surface other payloads of the same class.
    if category == Some(entry.mode_class) {
        return hit(MatchKind::Category, 0.95);
    }

    if label_norm.starts_with(needle) || base_norm.starts_with(needle) {
        // Longer shared prefixes relative to the label score higher.
        let ratio = needle.len() as f64 / label_norm.len().max(1) as f64;
        return hit(MatchKind::Prefix, 0.80 + 0.15 * ratio);
    }

    if label_norm.contains(needle) {
        return hit(MatchKind::Substring, 0.70);
    }

    // Fuzzy: best plausible correction across label, base and every alias.
    let mut best: Option<f64> = None;
    let mut consider = |candidate: &str| {
        if let Some(score) = is_plausible_typo(candidate, needle) {
            best = Some(best.map_or(score, |b: f64| b.max(score)));
        }
    };

    consider(&label_norm);
    consider(&base_norm);
    for alias in entry.all_aliases() {
        consider(&normalize(alias));
    }

    if let Some(score) = best {
        return hit(MatchKind::Fuzzy, score);
    }

    None
}

/// Resolve a query to a mode category, if it names one.
fn category_for(needle: &str) -> Option<ModeClass> {
    const CLASSES: &[ModeClass] = &[
        ModeClass::Voice,
        ModeClass::Linear,
        ModeClass::Imaging,
        ModeClass::Data,
        ModeClass::Telemetry,
        ModeClass::Datv,
        ModeClass::Novelty,
        ModeClass::Crew,
    ];

    CLASSES.iter().copied().find(|class| {
        class
            .search_keywords()
            .iter()
            .any(|kw| normalize(kw) == needle)
    })
}

/// Collect near misses to offer as "did you mean …?".
fn suggest(entries: &[SatRecord], query: &str) -> Suggestions {
    let needle = normalize(query);
    if needle.len() < 2 {
        return Suggestions::default();
    }

    let mut scored: Vec<(f64, &str)> = entries
        .iter()
        .map(|entry| {
            let mut best = jaro_winkler(&normalize(&entry.primary_label), &needle)
                .max(jaro_winkler(&normalize(&entry.base_name), &needle));
            for alias in entry.all_aliases() {
                best = best.max(jaro_winkler(&normalize(alias), &needle));
            }
            (best, entry.primary_label.as_str())
        })
        .filter(|(score, _)| *score >= SUGGEST_THRESHOLD)
        .collect();

    scored.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.1.cmp(b.1))
    });
    scored.truncate(MAX_SUGGESTIONS);

    Suggestions {
        labels: scored
            .into_iter()
            .map(|(_, name)| name.to_string())
            .collect(),
    }
}

// ─── Tests ──────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AmsatReport, ReportStatus};
    use chrono::{DateTime, Utc};

    /// Build a corpus mirroring the shapes seen in production.
    fn corpus() -> Vec<SatRecord> {
        let mut entries: Vec<SatRecord> = [
            "AO-123_[FM]",
            "AO-123_[SSTV]",
            "AO-7_[U/v]",
            "AO-91_[FM]",
            "ArcticSat-1_[SSTV]",
            "IO-86_[APRS]",
            "IO-86_[FM]",
            "IO-86_[SSDV]",
            "ISS_[Crew]",
            "ISS_[VHF_Digi]",
            "ISS_[UHF_Digi]",
            "ISS_[APRS]",
            "NO-44_[VHF_Digi]",
            "RS-44",
            "TEVEL2-1",
            "FO-126_[UHF_TLM]",
        ]
        .iter()
        .map(|l| SatRecord::from_label(l))
        .collect();

        // Mirror the curated nickname from satellite_list.toml.
        for e in entries.iter_mut() {
            if e.primary_label.starts_with("AO-123") {
                e.manual_aliases.push("asrtu".to_string());
            }
        }
        entries
    }

    fn labels_of(outcome: &Outcome<'_>) -> Vec<String> {
        outcome
            .entries()
            .iter()
            .map(|e| e.primary_label.clone())
            .collect()
    }

    #[test]
    fn exact_label_wins() {
        let c = corpus();
        let out = search(&c, "AO-91_[FM]");
        assert_eq!(labels_of(&out), vec!["AO-91_[FM]"]);
    }

    /// Derived aliases make previously unreachable entries searchable.
    #[test]
    fn finds_by_derived_alias() {
        let c = corpus();
        assert_eq!(labels_of(&search(&c, "ao91")), vec!["AO-91_[FM]"]);
        assert_eq!(
            labels_of(&search(&c, "arcticsat1")),
            vec!["ArcticSat-1_[SSTV]"]
        );
    }

    /// Curated nicknames outrank derived aliases.
    #[test]
    fn curated_alias_ranks_above_derived() {
        let c = corpus();
        let out = search(&c, "asrtu");
        let found = labels_of(&out);
        assert_eq!(found.len(), 2, "both AO-123 payloads expected: {found:?}");
        assert!(found.iter().all(|l| l.starts_with("AO-123")));
    }

    /// Numeric shorthand: operators say "123", not "AO-123_[FM]".
    #[test]
    fn finds_by_bare_number() {
        let c = corpus();
        let found = labels_of(&search(&c, "123"));
        assert!(
            found.iter().any(|l| l.starts_with("AO-123")),
            "expected AO-123 payloads, got {found:?}"
        );
    }

    /// Sibling payloads all surface for a shared base query.
    #[test]
    fn base_query_returns_all_payloads() {
        let c = corpus();
        let found = labels_of(&search(&c, "io86"));
        assert_eq!(found.len(), 3, "expected 3 IO-86 payloads, got {found:?}");

        let iss = labels_of(&search(&c, "iss"));
        for expected in [
            "ISS_[Crew]",
            "ISS_[VHF_Digi]",
            "ISS_[UHF_Digi]",
            "ISS_[APRS]",
        ] {
            assert!(
                iss.contains(&expected.to_string()),
                "missing {expected} from {iss:?}"
            );
        }
    }

    /// The regression the user reported: a query for one sibling must not fuzzy-match
    /// the other just because their aliases differ by one character.
    #[test]
    fn sibling_queries_hit_the_intended_payload() {
        let c = corpus();
        for (query, expected) in [
            ("iss vhf digi", "ISS_[VHF_Digi]"),
            ("issuhfdigi", "ISS_[UHF_Digi]"),
            ("iss uhf digi", "ISS_[UHF_Digi]"),
            ("iss aprs", "ISS_[APRS]"),
        ] {
            let found = labels_of(&search(&c, query));
            assert_eq!(found, vec![expected.to_string()], "query {query:?}");
        }
    }

    /// Old spellings remain exact matches after a payload-token rename.
    #[test]
    fn historical_label_is_an_exact_match() {
        let mut record = SatRecord::from_label("AO-123_[FM]");
        let parsed = crate::naming::parse_label("AO-123_[Phone]");
        record.observe_labels(&parsed, &[]);

        match search(std::slice::from_ref(&record), "AO-123_[FM]") {
            Outcome::Hits(hits) => {
                assert_eq!(hits.len(), 1);
                assert_eq!(hits[0].kind, MatchKind::HistoricalLabel);
            }
            Outcome::Miss(_) => panic!("historical label must remain searchable"),
        }
    }

    /// A shared numeric alias must be reported as ambiguous, not as several exact
    /// matches at full confidence.
    #[test]
    fn shared_alias_is_ambiguous() {
        let c = corpus();
        match search(&c, "44") {
            Outcome::Hits(hits) => {
                assert!(hits.len() >= 2, "expected both 44 owners: {hits:?}");
                assert!(
                    hits.iter().all(|hit| hit.kind == MatchKind::AmbiguousAlias),
                    "shared alias must not be exact: {hits:?}"
                );
                let labels: Vec<&str> = hits
                    .iter()
                    .map(|hit| hit.entry.primary_label.as_str())
                    .collect();
                assert!(labels.contains(&"RS-44"), "got {labels:?}");
                assert!(labels.contains(&"NO-44_[VHF_Digi]"), "got {labels:?}");
            }
            Outcome::Miss(_) => panic!("expected an ambiguous hit for '44'"),
        }
    }

    /// Category search — entirely absent from the previous implementation.
    #[test]
    fn category_search_lists_class_members() {
        let c = corpus();

        let fm = labels_of(&search(&c, "fm"));
        assert!(fm.contains(&"AO-91_[FM]".to_string()), "got {fm:?}");
        assert!(fm.contains(&"IO-86_[FM]".to_string()), "got {fm:?}");
        assert!(
            !fm.contains(&"RS-44".to_string()),
            "RS-44 has no mode: {fm:?}"
        );

        let sstv = labels_of(&search(&c, "sstv"));
        assert!(
            sstv.contains(&"ArcticSat-1_[SSTV]".to_string()),
            "got {sstv:?}"
        );

        let tlm = labels_of(&search(&c, "telemetry"));
        assert!(tlm.contains(&"FO-126_[UHF_TLM]".to_string()), "got {tlm:?}");
    }

    /// `"linear"` must reach band-pair transponders.
    #[test]
    fn category_search_reaches_band_pairs() {
        let c = corpus();
        let found = labels_of(&search(&c, "linear"));
        assert!(found.contains(&"AO-7_[U/v]".to_string()), "got {found:?}");
    }

    #[test]
    fn exact_modes_outrank_other_members_of_the_same_class() {
        let c: Vec<_> = [
            "A_[FM]",
            "B_[Codec2]",
            "C_[SSTV]",
            "D_[SSDV]",
            "E_[GMSK]",
            "F_[APRS]",
            "G_[DATV]",
            "CO-128_[DVB-S2]",
        ]
        .into_iter()
        .map(SatRecord::from_label)
        .collect();
        for (query, first) in [
            ("sstv", "C_[SSTV]"),
            ("ssdv", "D_[SSDV]"),
            ("aprs", "F_[APRS]"),
            ("fm", "A_[FM]"),
            ("codec2", "B_[Codec2]"),
            ("dvbs2", "CO-128_[DVB-S2]"),
            ("DVB-S2", "CO-128_[DVB-S2]"),
        ] {
            let Outcome::Hits(hits) = search(&c, query) else {
                panic!("expected hits for {query}");
            };
            assert_eq!(hits[0].entry.primary_label, first, "query {query}");
            assert_eq!(hits[0].kind, MatchKind::ExactMode, "query {query}");
        }
    }

    #[test]
    fn report_presence_and_latest_time_break_ranking_ties_before_truncation() {
        let mut c: Vec<_> = (200..220)
            .map(|number| SatRecord::from_label(&format!("AO-{number}_[FM]")))
            .collect();
        for (label, times) in [
            (
                "SO-50_[FM]",
                ["2026-11-20T00:00:00Z", "2026-11-20T03:00:00Z"],
            ),
            (
                "SO-131_[V/u FM]",
                ["2026-11-20T01:00:00Z", "2026-11-20T02:00:00Z"],
            ),
            (
                "SO-99_[FM]",
                ["2026-11-20T00:00:00Z", "2026-11-20T03:00:00Z"],
            ),
        ] {
            let mut record = SatRecord::from_label(label);
            record.reports.extend(times.map(|time| AmsatReport {
                callsign: "W1AW".into(),
                reported_at: time.parse::<DateTime<Utc>>().unwrap(),
                status: ReportStatus::Blue,
                grid_square: String::new(),
            }));
            c.push(record);
        }
        for query in ["fm", "voice"] {
            let found = labels_of(&search(&c, query));
            assert_eq!(found.len(), MAX_RESULTS);
            assert_eq!(
                found[..4],
                ["SO-50_[FM]", "SO-99_[FM]", "SO-131_[V/u FM]", "AO-200_[FM]"],
                "query {query}",
            );
        }
    }

    /// A band-pair query must not be split on its slash.
    #[test]
    fn band_pair_query_is_not_split() {
        let c = corpus();
        let found = labels_of(&search(&c, "U/v"));
        assert!(
            found.contains(&"AO-7_[U/v]".to_string()),
            "band pair query should reach AO-7: {found:?}"
        );
    }

    #[test]
    fn structured_labels_keep_their_slashes_in_multi_target_queries() {
        let c = corpus();
        let full = labels_of(&search(&c, "AO-7_[U/v]"));
        assert_eq!(full, ["AO-7_[U/v]"]);

        let combined = labels_of(&search(&c, "AO-7_[U/v]/RS-44"));
        assert_eq!(combined, ["AO-7_[U/v]", "RS-44"]);
        assert_eq!(
            split_targets("QO-100_(old [u/v])/iss"),
            ["QO-100_(old [u/v])", "iss"]
        );
    }

    #[test]
    fn band_dictionary_distinguishes_short_terms_and_mixed_queries() {
        assert_eq!(split_targets("fm/iss"), ["fm", "iss"]);
        assert_eq!(split_targets("iss/so-50"), ["iss", "so-50"]);
        assert_eq!(
            split_targets("U/V / V/u / L/S/iss"),
            ["U/V", "V/u", "L/S", "iss"]
        );

        let c = corpus();
        let combined = labels_of(&search(&c, "fm/iss"));
        assert!(combined.iter().any(|label| label == "AO-91_[FM]"));
        assert!(combined.iter().any(|label| label.starts_with("ISS_")));
    }

    #[test]
    fn unbracketed_labels_keep_the_band_pair_and_mode_qualifier() {
        assert_eq!(split_targets("AO-7 U/v"), ["AO-7 U/v"]);
        assert_eq!(
            split_targets("AO-7 U/v / SO-131 V/u FM/iss"),
            ["AO-7 U/v", "SO-131 V/u FM", "iss"],
        );
        let c = ["AO-7_[U/v]", "SO-131_[V/u FM]"].map(SatRecord::from_label);
        assert_eq!(
            labels_of(&search(&c, "AO-7 U/v/SO-131 V/u FM")),
            ["AO-7_[U/v]", "SO-131_[V/u FM]"],
        );
    }

    /// Prefix search: partial names are natural user input.
    #[test]
    fn prefix_search_works() {
        let c = corpus();
        let found = labels_of(&search(&c, "arctic"));
        assert!(
            found.contains(&"ArcticSat-1_[SSTV]".to_string()),
            "got {found:?}"
        );
    }

    /// Typo tolerance — the headline gap in the old exact-only engine.
    #[test]
    fn tolerates_typos() {
        let c = corpus();
        let found = labels_of(&search(&c, "arcticsatt"));
        assert!(
            found.contains(&"ArcticSat-1_[SSTV]".to_string()),
            "expected fuzzy recovery, got {found:?}"
        );
    }

    /// Short queries must stay strict, or the prefix bonus matches everything.
    #[test]
    fn short_queries_do_not_over_match() {
        let c = corpus();
        match search(&c, "ao") {
            Outcome::Hits(hits) => {
                assert!(
                    hits.iter().all(|h| h.entry.primary_label.starts_with("AO")),
                    "short query leaked unrelated entries: {:?}",
                    labels_of(&Outcome::Hits(hits.clone()))
                );
            }
            Outcome::Miss(_) => {}
        }
    }

    /// The discrimination case that motivated combining similarity with edit
    /// distance: both queries share the `arcticsat` prefix and score within 0.03 of
    /// each other under Jaro-Winkler alone, yet only one is a real typo.
    #[test]
    fn separates_typos_from_prefix_garbage() {
        let c = corpus();

        let typo = labels_of(&search(&c, "arcticsatt"));
        assert!(
            typo.contains(&"ArcticSat-1_[SSTV]".to_string()),
            "genuine typo should match: {typo:?}"
        );

        assert!(
            matches!(search(&c, "arcticsat9zz"), Outcome::Miss(_)),
            "prefix-sharing garbage must not match"
        );
    }

    /// A miss must propose alternatives rather than return nothing.
    #[test]
    fn miss_offers_suggestions() {
        let c = corpus();
        match search(&c, "arcticsat9zz") {
            Outcome::Miss(s) => assert!(
                !s.is_empty(),
                "expected a did-you-mean candidate for a near miss"
            ),
            Outcome::Hits(h) => panic!("expected miss, got {:?}", h.len()),
        }
    }

    /// Genuine nonsense yields a clean miss, not noise.
    #[test]
    fn unrelated_query_misses() {
        let c = corpus();
        match search(&c, "zzzqqqxxx") {
            Outcome::Miss(_) => {}
            Outcome::Hits(h) => {
                panic!(
                    "nonsense matched: {:?}",
                    h.iter().map(|x| &x.entry.primary_label).collect::<Vec<_>>()
                )
            }
        }
    }

    /// Results must be ordered by match strength, not file order.
    #[test]
    fn results_are_ranked_by_match_kind() {
        let c = corpus();
        if let Outcome::Hits(hits) = search(&c, "ao91") {
            let kinds: Vec<MatchKind> = hits.iter().map(|h| h.kind).collect();
            let mut sorted = kinds.clone();
            sorted.sort();
            assert_eq!(kinds, sorted, "hits are not ordered by match kind");
        } else {
            panic!("expected hits for 'ao91'");
        }
    }

    /// Multi-target queries union their results.
    #[test]
    fn multi_target_query_unions_results() {
        let c = corpus();
        let found = labels_of(&search(&c, "ao91/rs44"));
        assert!(found.contains(&"AO-91_[FM]".to_string()), "got {found:?}");
        assert!(found.contains(&"RS-44".to_string()), "got {found:?}");
    }

    /// Union must not duplicate an entry reached by two sub-queries.
    #[test]
    fn multi_target_query_deduplicates() {
        let c = corpus();
        let found = labels_of(&search(&c, "ao91/ao91"));
        assert_eq!(found.len(), 1, "duplicate entry in union: {found:?}");
    }

    #[test]
    fn a_full_mode_search_leaves_room_for_each_later_target() {
        let mut c: Vec<_> = (200..220)
            .map(|number| SatRecord::from_label(&format!("AO-{number}_[FM]")))
            .collect();
        c.extend(["SO-50_[FM]", "ISS_[APRS]", "ISS_[Crew]"].map(SatRecord::from_label));

        assert_eq!(labels_of(&search(&c, "fm")).len(), MAX_RESULTS);
        for (query, expected) in [("fm/iss", "ISS_[APRS]"), ("fm/so-50", "SO-50_[FM]")] {
            let found = labels_of(&search(&c, query));
            assert_eq!(found.len(), MAX_RESULTS);
            assert_eq!(&found[..2], ["AO-200_[FM]", expected]);
        }
        let found = labels_of(&search(&c, "fm/iss/so-50"));
        assert_eq!(found.len(), MAX_RESULTS);
        assert_eq!(&found[..3], ["AO-200_[FM]", "ISS_[APRS]", "SO-50_[FM]"]);
        assert!(found.iter().any(|label| label == "ISS_[Crew]"));
    }

    #[test]
    fn respects_result_cap() {
        let c = corpus();
        if let Outcome::Hits(hits) = search(&c, "fm") {
            assert!(hits.len() <= MAX_RESULTS);
        }
    }

    #[test]
    fn empty_query_misses_cleanly() {
        let c = corpus();
        assert!(matches!(search(&c, "   "), Outcome::Miss(_)));
        assert!(matches!(search(&c, ""), Outcome::Miss(_)));
    }
}
