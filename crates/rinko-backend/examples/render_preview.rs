use std::path::Path;

use chrono::{Duration, TimeZone, Utc};
use rinko_amsat::{
    AmsatReport, ModeClass, OverlayEntry, OverlayPayload, OverlaySource, ReportStatus, SatKey,
    SatRecord,
};
use rinko_backend::render::{DashboardRenderer, QuoteEntry, TickerEntry};

fn main() -> anyhow::Result<()> {
    let now_news = Utc.with_ymd_and_hms(2026, 11, 20, 15, 0, 0).unwrap();

    let iss = SatRecord {
        key: SatKey::parse_encoded("iss#fm"),
        primary_label: "ISS_[FM]".into(),
        base_name: "ISS".into(),
        mode_token: Some("FM".into()),
        mode_class: ModeClass::Voice,
        retired: false,
        consecutive_upstream_misses: 0,
        last_seen_upstream_at: Some(now_news),
        last_fetch_ok: true,
        last_fetch_at: Some(now_news),
        historical_labels: Vec::new(),
        auto_aliases: vec!["iss".into()],
        manual_aliases: Vec::new(),
        reports: vec![
            AmsatReport {
                callsign: "TEST01".into(),
                reported_at: now_news - Duration::minutes(12),
                status: ReportStatus::Blue,
                grid_square: "PM00".into(),
            },
            AmsatReport {
                callsign: "JH1ABC".into(),
                reported_at: now_news - Duration::minutes(55),
                status: ReportStatus::Blue,
                grid_square: "PM95".into(),
            },
            AmsatReport {
                callsign: "BI4XYZ".into(),
                reported_at: now_news - Duration::hours(3),
                status: ReportStatus::Purple,
                grid_square: "OM89".into(),
            },
            AmsatReport {
                callsign: "VK2DEF".into(),
                reported_at: now_news - Duration::hours(8),
                status: ReportStatus::Yellow,
                grid_square: "QF56".into(),
            },
        ],
        overlays: Vec::new(),
    };

    let asrtu_overlay = OverlayEntry::new(
        OverlaySource::Asrtu,
        &OverlayPayload::CommandedState {
            on: true,
            detail: "CTCSS 67.0 Hz".into(),
        },
        now_news - Duration::minutes(8),
        Some(now_news + Duration::hours(6)),
    )?;

    let ao123 = SatRecord {
        key: SatKey::parse_encoded("ao123#fm"),
        primary_label: "AO-123_[FM]".into(),
        base_name: "AO-123".into(),
        mode_token: Some("FM".into()),
        mode_class: ModeClass::Voice,
        retired: false,
        consecutive_upstream_misses: 0,
        last_seen_upstream_at: Some(now_news),
        last_fetch_ok: true,
        last_fetch_at: Some(now_news),
        historical_labels: Vec::new(),
        auto_aliases: vec!["123".into(), "ao123".into()],
        manual_aliases: vec!["asrtu-1".into()],
        reports: vec![
            AmsatReport {
                callsign: "BA7JKL".into(),
                reported_at: now_news - Duration::minutes(24),
                status: ReportStatus::Orange,
                grid_square: "OL63".into(),
            },
            AmsatReport {
                callsign: "HL2MNO".into(),
                reported_at: now_news - Duration::hours(4),
                status: ReportStatus::Blue,
                grid_square: "PM37".into(),
            },
            AmsatReport {
                callsign: "HL2NQP".into(),
                reported_at: now_news - Duration::hours(4) - Duration::minutes(22),
                status: ReportStatus::Red,
                grid_square: "PM47".into(),
            },
            AmsatReport {
                callsign: "BD1PQR".into(),
                reported_at: now_news - Duration::hours(14),
                status: ReportStatus::Red,
                grid_square: "OM89".into(),
            },
        ],
        overlays: vec![asrtu_overlay],
    };

    let ticker = vec![TickerEntry {
        source_label: "@ARISS_Intl".into(),
        timestamp_label: "11-20 13:10".into(),
        text: "ISS cross-band voice repeater active on 145.990 MHz (CTCSS 67.0 Hz) / 437.800 MHz over Asia-Pacific passes.".into(),
    }];

    let now_quote = Utc.with_ymd_and_hms(2026, 11, 20, 15, 15, 0).unwrap();
    let so50 = SatRecord {
        key: SatKey::parse_encoded("so50#fm"),
        primary_label: "SO-50_[FM]".into(),
        base_name: "SO-50".into(),
        mode_token: Some("FM".into()),
        mode_class: ModeClass::Voice,
        retired: false,
        consecutive_upstream_misses: 0,
        last_seen_upstream_at: Some(now_quote),
        last_fetch_ok: true,
        last_fetch_at: Some(now_quote),
        historical_labels: Vec::new(),
        auto_aliases: vec!["so50".into()],
        manual_aliases: Vec::new(),
        reports: vec![
            AmsatReport {
                callsign: "TEST01".into(),
                reported_at: now_quote - Duration::minutes(18),
                status: ReportStatus::Blue,
                grid_square: "PM00".into(),
            },
            AmsatReport {
                callsign: "JA1KLM".into(),
                reported_at: now_quote - Duration::minutes(175),
                status: ReportStatus::Blue,
                grid_square: "PM95".into(),
            },
            AmsatReport {
                callsign: "BV2RST".into(),
                reported_at: now_quote - Duration::minutes(575),
                status: ReportStatus::Blue,
                grid_square: "PL05".into(),
            },
        ],
        overlays: Vec::new(),
    };

    let rs44 = SatRecord {
        key: SatKey::parse_encoded("rs44#vu"),
        primary_label: "RS-44_[V/u]".into(),
        base_name: "RS-44".into(),
        mode_token: Some("V/u".into()),
        mode_class: ModeClass::Linear,
        retired: false,
        consecutive_upstream_misses: 0,
        last_seen_upstream_at: Some(now_quote),
        last_fetch_ok: true,
        last_fetch_at: Some(now_quote),
        historical_labels: Vec::new(),
        auto_aliases: vec!["rs44".into()],
        manual_aliases: Vec::new(),
        reports: vec![
            AmsatReport {
                callsign: "BA4UVW".into(),
                reported_at: now_quote - Duration::minutes(42),
                status: ReportStatus::Yellow,
                grid_square: "PM01".into(),
            },
            AmsatReport {
                callsign: "DS5XYZ".into(),
                reported_at: now_quote - Duration::hours(7),
                status: ReportStatus::Blue,
                grid_square: "PM45".into(),
            },
        ],
        overlays: Vec::new(),
    };

    let renderer =
        DashboardRenderer::from_assets_dir(Path::new("assets")).with_quotes(vec![QuoteEntry {
            text: "All observation times are shown in UTC.".into(),
            credit: "— Rinko".into(),
        }]);

    std::fs::create_dir_all("var/previews")?;
    let png_news = renderer.render_png("ISS / AO-123", 42, &[&iss, &ao123], &ticker, now_news)?;
    std::fs::write("var/previews/ui_preview_v2.png", &png_news)?;
    println!(
        "Wrote var/previews/ui_preview_v2.png ({} bytes)",
        png_news.len()
    );

    let png_quote = renderer.render_png("SO-50 / RS-44", 43, &[&so50, &rs44], &[], now_quote)?;
    std::fs::write("var/previews/ui_preview_v2_quote.png", &png_quote)?;
    println!(
        "Wrote var/previews/ui_preview_v2_quote.png ({} bytes)",
        png_quote.len()
    );
    Ok(())
}
