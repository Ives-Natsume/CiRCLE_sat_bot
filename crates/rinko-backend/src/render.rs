//! V2.4 AMSAT Status Sheet renderer.
//!
//! Preloads fonts once at startup, generates the light editorial SVG sheet from
//! the V2.4 specification (shared grid, IBM AMSAT status palette, 24h hourly
//! activity ruler, report logbook, and dual-mode Dispatch / Quote bottom strip),
//! measures text runs with the loaded `usvg` font database, and rasterizes to
//! 2x PNG via `resvg`.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Datelike, Duration, Timelike, Utc};
use resvg::tiny_skia;
use resvg::usvg::{self, fontdb};
use rinko_amsat::{AmsatReport, ModeClass, OverlayEntry, OverlayPayload, ReportStatus, SatRecord};
use serde::Deserialize;

const RENDER_CACHE_REVISION: &str = "v2.4-status-sheet-4";

pub(crate) const AMSAT_STATUS_CREDIT: &str =
    "Satellite status data: AMSAT, https://status.amsat.org";
pub(crate) const AMSAT_STATUS_LICENSE: &str = "CC BY 4.0";

const CANVAS_W: i32 = 880;
const LEFT: i32 = 56;
const RIGHT: i32 = 824;
const CONTENT_W: i32 = RIGHT - LEFT; // 768
const RENDER_SCALE: f32 = 2.0; // 1760px-wide PNG

const PAPER: &str = "#F8F9F5";
const INK: &str = "#19232C";
const PAYLOAD_INK: &str = "#2A6B62";
const CREDIT_INK: &str = "#00665F";
const SECONDARY: &str = "#4C5965";
const SECTION_RULE: &str = "#AEB8C0";
const ROW_RULE: &str = "#D7DDE2";
const STRIP_SURFACE: &str = "#EDF1E6";
const ACCENT: &str = "#D5EB75";
const EMPTY_BIN: &str = "#DBE1E6";

const MAX_REPORT_ROWS: usize = 5;
const ACTIVITY_HOURS: usize = 24;
const DEFAULT_HISTORY_HOURS: i64 = 48;

const NAME_MAX_WIDTH: f32 = 456.0;
const HEADLINE_MAX_WIDTH: f32 = 524.0;
const PAYLOAD_GAP_PX: i32 = 14;
const STRIP_INSET_X: i32 = 18;
const STRIP_TEXT_MAX_WIDTH: f32 = (CONTENT_W - STRIP_INSET_X * 2) as f32; // 732.0

/// Preloaded font database, quotes corpus, and renderer configuration.
pub struct DashboardRenderer {
    fontdb: Arc<fontdb::Database>,
    sans_family: String,
    mono_family: String,
    history_hours: i64,
    quotes: Vec<QuoteEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TickerEntry {
    pub source_label: String,
    pub timestamp_label: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct QuoteEntry {
    pub text: String,
    pub credit: String,
}

#[derive(Debug, Deserialize)]
struct QuotesFile {
    #[serde(default)]
    quotes: Vec<QuoteEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BottomStrip {
    News { lines: Vec<String>, credit: String },
    Quote { lines: Vec<String>, credit: String },
}

impl BottomStrip {
    fn kind_tag(&self) -> &'static str {
        match self {
            Self::News { .. } => "news",
            Self::Quote { .. } => "quote",
        }
    }

    fn mode_label(&self) -> &'static str {
        match self {
            Self::News { .. } => "Dispatch · 24h",
            Self::Quote { .. } => "Quote",
        }
    }

    fn lines(&self) -> &[String] {
        match self {
            Self::News { lines, .. } | Self::Quote { lines, .. } => lines,
        }
    }

    fn credit(&self) -> &str {
        match self {
            Self::News { credit, .. } | Self::Quote { credit, .. } => credit,
        }
    }
}

impl DashboardRenderer {
    /// Load bundled fonts from `fonts_dir` (and fall back to system fonts).
    /// Also loads optional `quotes.toml` from `fonts_dir`'s parent directory if present.
    pub fn new(fonts_dir: &Path) -> Self {
        let mut db = fontdb::Database::new();
        if fonts_dir.is_dir() {
            db.load_fonts_dir(fonts_dir);
        }
        db.load_system_fonts();

        let sans_family = build_sans_family(&db);
        let mono_family = build_mono_family(&db);

        let quotes = fonts_dir
            .parent()
            .map(|p| load_quotes_or_default(&p.join("quotes.toml")))
            .unwrap_or_else(default_quotes);

        Self {
            fontdb: Arc::new(db),
            sans_family,
            mono_family,
            history_hours: DEFAULT_HISTORY_HOURS,
            quotes,
        }
    }

    /// Construct a renderer from the backend's `assets_dir` (expects `fonts/` and optional `quotes.toml`).
    pub fn from_assets_dir(assets_dir: &Path) -> Self {
        let mut renderer = Self::new(&assets_dir.join("fonts"));
        renderer.quotes = load_quotes_or_default(&assets_dir.join("quotes.toml"));
        renderer
    }

    pub fn with_history_hours(mut self, hours: i64) -> Self {
        if hours > 0 {
            self.history_hours = hours;
        }
        self
    }

    pub fn with_quotes(mut self, quotes: Vec<QuoteEntry>) -> Self {
        if !quotes.is_empty() {
            self.quotes = quotes;
        }
        self
    }

    /// Resolve the bottom strip content (News mode if 24h dispatch exists, otherwise daily Quote mode).
    pub fn resolve_bottom_strip(&self, ticker: &[TickerEntry], now: DateTime<Utc>) -> BottomStrip {
        if let Some(first) = ticker.first() {
            let lines = self.wrap_text_lines(
                first.text.trim(),
                &self.sans_family,
                28.0,
                400,
                STRIP_TEXT_MAX_WIDTH,
                2,
            );
            let ts = first.timestamp_label.trim();
            let ts_with_utc = if ts.is_empty() {
                String::new()
            } else if ts.ends_with("UTC") {
                ts.to_string()
            } else {
                format!("{ts} UTC")
            };
            let source = first.source_label.trim();
            let base_credit = match (ts_with_utc.is_empty(), source.is_empty()) {
                (false, false) => format!("{ts_with_utc} · {source}"),
                (false, true) => ts_with_utc,
                (true, false) => source.to_string(),
                (true, true) => "AMSAT Dispatch".to_string(),
            };
            let credit = if ticker.len() > 1 {
                let with_more = format!("{base_credit} · +{} more", ticker.len() - 1);
                if self.measure_text_width(&with_more, &self.sans_family, 21.0, 400)
                    <= STRIP_TEXT_MAX_WIDTH
                {
                    with_more
                } else {
                    self.fit_single_line(
                        &base_credit,
                        &self.sans_family,
                        21.0,
                        400,
                        STRIP_TEXT_MAX_WIDTH,
                    )
                }
            } else {
                self.fit_single_line(
                    &base_credit,
                    &self.sans_family,
                    21.0,
                    400,
                    STRIP_TEXT_MAX_WIDTH,
                )
            };
            return BottomStrip::News { lines, credit };
        }

        let quote = self.daily_quote(now);
        let lines = self.wrap_text_lines(
            quote.text.trim(),
            &self.sans_family,
            28.0,
            400,
            STRIP_TEXT_MAX_WIDTH,
            2,
        );
        let credit = self.fit_single_line(
            quote.credit.trim(),
            &self.sans_family,
            21.0,
            400,
            STRIP_TEXT_MAX_WIDTH,
        );
        BottomStrip::Quote { lines, credit }
    }

    fn daily_quote(&self, now: DateTime<Utc>) -> &QuoteEntry {
        let day = now.date_naive().num_days_from_ce();
        let idx = day.rem_euclid(self.quotes.len() as i32) as usize;
        &self.quotes[idx]
    }

    /// Build a deterministic cache key covering template revision, query results,
    /// snapshot generation, report history, overlay payloads, and resolved strip content.
    pub fn cache_key(
        &self,
        query: &str,
        generation: u64,
        records: &[&SatRecord],
        ticker: &[TickerEntry],
        now: DateTime<Utc>,
    ) -> String {
        // Bucket time to 5-minute granularity for relative timestamps.
        let minute_bucket = (now.minute() / 5) * 5;
        let time_bucket = format!("{}_{:02}", now.format("%Y%m%d_%H"), minute_bucket);
        let strip = self.resolve_bottom_strip(ticker, now);

        let mut parts = vec![
            RENDER_CACHE_REVISION.to_string(),
            time_bucket,
            self.history_hours.to_string(),
            generation.to_string(),
            query.to_ascii_lowercase(),
            strip.kind_tag().to_string(),
            strip.lines().join("\n"),
            strip.credit().to_string(),
        ];
        for r in records {
            parts.push(r.key.encode());
            let eligible = eligible_reports(r, self.history_hours, now);
            parts.push(eligible.len().to_string());
            for rep in eligible {
                parts.push(format!(
                    "{}:{}:{}:{}",
                    rep.callsign,
                    rep.grid_square,
                    rep.status.as_str(),
                    rep.reported_at.timestamp()
                ));
            }
            for ov in active_overlays(r, now) {
                parts.push(format!(
                    "{}={}@{}",
                    ov.source,
                    ov.payload_json,
                    ov.observed_at.timestamp()
                ));
            }
        }
        crate::media::sha256_hex(parts.join("|").as_bytes())
    }

    /// Render the satellite status sheet to PNG bytes (2x scale, 1760px wide).
    pub fn render_png(
        &self,
        query: &str,
        generation: u64,
        records: &[&SatRecord],
        ticker: &[TickerEntry],
        now: DateTime<Utc>,
    ) -> Result<Vec<u8>> {
        let svg = self.build_svg(query, generation, records, ticker, now);
        self.rasterize_svg(&svg)
    }

    /// Generate the complete V2.4 SVG markup.
    pub fn build_svg(
        &self,
        _query: &str,
        generation: u64,
        records: &[&SatRecord],
        ticker: &[TickerEntry],
        now: DateTime<Utc>,
    ) -> String {
        let strip = self.resolve_bottom_strip(ticker, now);
        self.build_svg_with_strip(generation, records, &strip, now)
    }

    /// Generate SVG markup with an explicit bottom strip (useful for previews and tests).
    pub fn build_svg_with_strip(
        &self,
        _generation: u64,
        records: &[&SatRecord],
        strip: &BottomStrip,
        now: DateTime<Utc>,
    ) -> String {
        let mut elements: Vec<String> = Vec::with_capacity(128);
        self.push_header(&mut elements, now);

        let mut y = 136;
        for (index, rec) in records.iter().enumerate() {
            if index > 0 {
                elements.push(svg_rule(y - 12, SECTION_RULE, 2));
            }
            let end = self.push_satellite(&mut elements, rec, now, y);
            y = end + 38;
        }

        let end = self.push_bottom_strip(&mut elements, strip, y);
        elements.push(self.svg_text(
            &format!("{AMSAT_STATUS_CREDIT} · {AMSAT_STATUS_LICENSE}"),
            LEFT,
            end + 42,
            19,
            CREDIT_INK,
            &self.sans_family,
            400,
            "start",
        ));
        elements.push(self.svg_text(
            "rinko bot",
            RIGHT,
            end + 42,
            19,
            SECONDARY,
            &self.sans_family,
            400,
            "end",
        ));

        let height = end + 66;
        let body = elements.join("\n  ");
        format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{w}\" height=\"{h}\" viewBox=\"0 0 {w} {h}\">\n  {bg}\n  {body}\n</svg>\n",
            w = CANVAS_W,
            h = height,
            bg = svg_rect(0.0, 0, CANVAS_W, height, PAPER),
            body = body,
        )
    }

    fn push_header(&self, out: &mut Vec<String>, now: DateTime<Utc>) {
        out.push("<g class=\"masthead\">".to_string());
        out.push(self.svg_text(
            "AMSAT status",
            LEFT,
            58,
            32,
            INK,
            &self.sans_family,
            500,
            "start",
        ));
        out.push(self.svg_text(
            &now.format("%Y-%m-%d %H:%M UTC").to_string(),
            RIGHT,
            58,
            21,
            SECONDARY,
            &self.mono_family,
            400,
            "end",
        ));
        out.push(svg_rule(80, SECTION_RULE, 2));
        out.push("</g>".to_string());

        out.push("<g class=\"activity-key\">".to_string());
        const LEGEND: [(ReportStatus, &str); 6] = [
            (ReportStatus::Blue, "Active"),
            (ReportStatus::Yellow, "TLM only"),
            (ReportStatus::Red, "Not heard"),
            (ReportStatus::Orange, "Conflict"),
            (ReportStatus::Purple, "Crew active"),
            (ReportStatus::Unknown, "Unknown"),
        ];
        for (index, (status, label)) in LEGEND.iter().enumerate() {
            let x = LEFT + (index as i32) * CONTENT_W / (LEGEND.len() as i32);
            let (_, color) = status_spec(*status);
            out.push(svg_status_tag(x, 98, 14, color));
            out.push(self.svg_text(
                label,
                x + 23,
                112,
                18,
                SECONDARY,
                &self.sans_family,
                400,
                "start",
            ));
        }
        out.push(svg_rule(127, ROW_RULE, 1));
        out.push("</g>".to_string());
    }

    fn push_satellite(
        &self,
        out: &mut Vec<String>,
        rec: &SatRecord,
        now: DateTime<Utc>,
        start_y: i32,
    ) -> i32 {
        let reports = eligible_reports(rec, self.history_hours, now);
        out.push("<g class=\"satellite\">".to_string());

        let display_name = satellite_display_name(rec);
        let payload_badge = format_payload_badge(rec);
        let name_lines = self.wrap_text_lines(
            &display_name,
            &self.sans_family,
            44.0,
            500,
            NAME_MAX_WIDTH,
            2,
        );
        for (index, line) in name_lines.iter().enumerate() {
            out.push(self.svg_text(
                line,
                LEFT,
                start_y + 50 + (index as i32) * 48,
                44,
                INK,
                &self.sans_family,
                500,
                "start",
            ));
        }

        let mut extra_headline_y = ((name_lines.len().saturating_sub(1)) as i32) * 48;
        if let Some(payload) = payload_badge.as_deref() {
            let last_line = name_lines.last().map(String::as_str).unwrap_or("");
            let last_line_w = self.measure_text_width(last_line, &self.sans_family, 44.0, 500);
            let payload_w = self.measure_text_width(payload, &self.sans_family, 30.0, 500);
            if last_line_w + (PAYLOAD_GAP_PX as f32) + payload_w <= HEADLINE_MAX_WIDTH {
                let payload_x = LEFT + last_line_w.ceil() as i32 + PAYLOAD_GAP_PX;
                let payload_y = start_y + 50 + extra_headline_y;
                out.push(self.svg_text(
                    payload,
                    payload_x,
                    payload_y,
                    30,
                    PAYLOAD_INK,
                    &self.sans_family,
                    500,
                    "start",
                ));
            } else {
                let fitted =
                    self.fit_single_line(payload, &self.sans_family, 30.0, 500, HEADLINE_MAX_WIDTH);
                extra_headline_y += 38;
                out.push(self.svg_text(
                    &fitted,
                    LEFT,
                    start_y + 50 + extra_headline_y,
                    30,
                    PAYLOAD_INK,
                    &self.sans_family,
                    500,
                    "start",
                ));
            }
        }

        if let Some(latest) = reports.first() {
            let (label, color) = status_spec(latest.status);
            let age = format_relative_age(latest.reported_at, now);
            out.push(self.svg_text(
                label,
                RIGHT - 32,
                start_y + 46,
                30,
                INK,
                &self.sans_family,
                500,
                "end",
            ));
            out.push(svg_status_tag(RIGHT - 20, start_y + 25, 20, color));
            out.push(self.svg_text(
                &format!("Latest report · {age}"),
                RIGHT,
                start_y + 79,
                22,
                SECONDARY,
                &self.sans_family,
                400,
                "end",
            ));
        } else {
            out.push(self.svg_text(
                "No reports",
                RIGHT,
                start_y + 46,
                30,
                SECONDARY,
                &self.sans_family,
                500,
                "end",
            ));
        }

        let mut y = start_y + extra_headline_y;
        let subline = format_history_subline(rec, payload_badge.as_deref(), self.history_hours);
        out.push(self.svg_text(
            &subline,
            LEFT,
            y + 83,
            23,
            SECONDARY,
            &self.sans_family,
            400,
            "start",
        ));
        y += 108;

        let overlays = active_overlays(rec, now);
        if !overlays.is_empty() {
            out.push(svg_rule(y - 4, ROW_RULE, 1));
            let mut line_y = y + 24;
            for (ov_idx, ov) in overlays.iter().enumerate() {
                let summary = format!("Telemetry · {}", format_overlay_summary(ov, now));
                let lines = self.wrap_text_lines(
                    &summary,
                    &self.sans_family,
                    22.0,
                    400,
                    CONTENT_W as f32,
                    2,
                );
                for (l_idx, line) in lines.iter().enumerate() {
                    if ov_idx > 0 || l_idx > 0 {
                        line_y += 30;
                    }
                    out.push(self.svg_text(
                        line,
                        LEFT,
                        line_y,
                        22,
                        SECONDARY,
                        &self.sans_family,
                        400,
                        "start",
                    ));
                }
            }
            y = line_y + 25;
        }

        self.push_activity(out, &reports, now, y);
        let end = self.push_reports(out, &reports, y + 96);
        out.push("</g>".to_string());
        end
    }

    fn push_activity(
        &self,
        out: &mut Vec<String>,
        reports: &[&AmsatReport],
        now: DateTime<Utc>,
        y: i32,
    ) {
        let (count, statuses) = activity_summary(reports, now);
        let count_label = if count == 1 {
            "1 report".to_string()
        } else {
            format!("{count} reports")
        };
        let pitch = CONTENT_W / (ACTIVITY_HOURS as i32); // 32
        let cell_width = 27;

        out.push("<g class=\"activity\">".to_string());
        out.push(self.svg_text(
            "24h activity",
            LEFT,
            y + 22,
            23,
            INK,
            &self.sans_family,
            500,
            "start",
        ));
        out.push(self.svg_text(
            &count_label,
            RIGHT,
            y + 22,
            21,
            SECONDARY,
            &self.sans_family,
            400,
            "end",
        ));

        for (index, status) in statuses.iter().enumerate() {
            let x = LEFT as f32 + (pitch - cell_width) as f32 / 2.0 + (index as i32 * pitch) as f32;
            let fill = match status {
                Some(st) => status_spec(*st).1,
                None => EMPTY_BIN,
            };
            out.push(svg_rect(x, y + 34, cell_width, 16, fill));
            if *status == Some(ReportStatus::Orange) {
                out.push(svg_rect(
                    x + (cell_width - 9) as f32 / 2.0,
                    y + 41,
                    9,
                    2,
                    INK,
                ));
            }
        }

        const TICKS: [(&str, &str); 5] = [
            ("\u{2212}24h", "start"),
            ("\u{2212}18h", "middle"),
            ("\u{2212}12h", "middle"),
            ("\u{2212}6h", "middle"),
            ("Now", "end"),
        ];
        for (index, (label, anchor)) in TICKS.iter().enumerate() {
            let x = LEFT + (index as i32) * 6 * pitch;
            let tick_x = if *anchor == "end" { x - 1 } else { x };
            out.push(svg_rect(tick_x as f32, y + 54, 1, 5, SECTION_RULE));
            out.push(self.svg_text(
                label,
                x,
                y + 77,
                19,
                SECONDARY,
                &self.mono_family,
                400,
                anchor,
            ));
        }
        out.push("</g>".to_string());
    }

    fn push_reports(&self, out: &mut Vec<String>, reports: &[&AmsatReport], start_y: i32) -> i32 {
        out.push("<g class=\"reports\">".to_string());
        out.push(svg_rule(start_y, ROW_RULE, 1));

        if reports.is_empty() {
            out.push(self.svg_text(
                &format!("No reports within the {}h window.", self.history_hours),
                LEFT,
                start_y + 34,
                24,
                SECONDARY,
                &self.sans_family,
                400,
                "start",
            ));
            out.push("</g>".to_string());
            return start_y + 50;
        }

        let grid_x = 284;
        let status_x = 444;
        out.push(self.svg_text(
            "Callsign",
            LEFT,
            start_y + 29,
            21,
            SECONDARY,
            &self.sans_family,
            500,
            "start",
        ));
        out.push(self.svg_text(
            "Grid",
            grid_x,
            start_y + 29,
            21,
            SECONDARY,
            &self.sans_family,
            500,
            "start",
        ));
        out.push(self.svg_text(
            "Status",
            status_x,
            start_y + 29,
            21,
            SECONDARY,
            &self.sans_family,
            500,
            "start",
        ));
        out.push(self.svg_text(
            "Reported (UTC)",
            RIGHT,
            start_y + 29,
            21,
            SECONDARY,
            &self.sans_family,
            500,
            "end",
        ));

        let mut y = start_y + 42;
        for report in reports.iter().take(MAX_REPORT_ROWS) {
            let (label, color) = status_spec(report.status);
            let callsign = self.fit_single_line(
                report.callsign.trim(),
                &self.mono_family,
                25.0,
                400,
                (grid_x - LEFT - 14) as f32,
            );
            let raw_grid = report.grid_square.trim();
            let grid = if raw_grid.is_empty() {
                "\u{2014}".to_string()
            } else {
                self.fit_single_line(
                    raw_grid,
                    &self.mono_family,
                    24.0,
                    400,
                    (status_x - grid_x - 14) as f32,
                )
            };
            let ts = report.reported_at.format("%m-%d %H:%M").to_string();

            out.push(svg_rule(y, ROW_RULE, 1));
            out.push(self.svg_text(
                &callsign,
                LEFT,
                y + 29,
                25,
                INK,
                &self.mono_family,
                400,
                "start",
            ));
            out.push(self.svg_text(
                &grid,
                grid_x,
                y + 29,
                24,
                SECONDARY,
                &self.mono_family,
                400,
                "start",
            ));
            out.push(svg_status_tag(status_x, y + 14, 14, color));
            out.push(self.svg_text(
                label,
                status_x + 24,
                y + 29,
                25,
                INK,
                &self.sans_family,
                400,
                "start",
            ));
            out.push(self.svg_text(
                &ts,
                RIGHT,
                y + 29,
                24,
                SECONDARY,
                &self.mono_family,
                400,
                "end",
            ));
            y += 42;
        }

        if reports.len() > MAX_REPORT_ROWS {
            out.push(self.svg_text(
                &format!("Showing {} of {} reports", MAX_REPORT_ROWS, reports.len()),
                LEFT,
                y + 20,
                20,
                SECONDARY,
                &self.sans_family,
                400,
                "start",
            ));
            y += 30;
        }

        out.push("</g>".to_string());
        y
    }

    fn push_bottom_strip(&self, out: &mut Vec<String>, strip: &BottomStrip, y: i32) -> i32 {
        let x = LEFT + STRIP_INSET_X;
        let right = RIGHT - STRIP_INSET_X;
        let lines = strip.lines();
        let line_count = lines.len().max(1) as i32;
        let body_start = y + 70;
        let leading = 34;
        let credit_y = body_start + (line_count - 1) * leading + 35;
        let end = credit_y + 22;

        out.push("<g class=\"bottom-strip\">".to_string());
        out.push(format!(
            "<path d=\"M {LEFT} {y} H {} l16 16 V {end} H {LEFT} Z\" fill=\"{STRIP_SURFACE}\"/>",
            RIGHT - 16
        ));
        out.push(format!(
            "<path d=\"M {} {y} h23 l16 16 h-23 Z\" fill=\"{ACCENT}\"/>",
            RIGHT - 39
        ));
        out.push(self.svg_text(
            strip.mode_label(),
            x,
            y + 32,
            21,
            SECONDARY,
            &self.sans_family,
            500,
            "start",
        ));
        for (index, line) in lines.iter().enumerate() {
            out.push(self.svg_text(
                line,
                x,
                body_start + (index as i32) * leading,
                28,
                INK,
                &self.sans_family,
                400,
                "start",
            ));
        }
        out.push(self.svg_text(
            strip.credit(),
            right,
            credit_y,
            21,
            SECONDARY,
            &self.sans_family,
            400,
            "end",
        ));
        out.push("</g>".to_string());
        end
    }

    #[allow(clippy::too_many_arguments)]
    fn svg_text(
        &self,
        value: &str,
        x: i32,
        y: i32,
        size: i32,
        fill: &str,
        font: &str,
        weight: u16,
        anchor: &str,
    ) -> String {
        format!(
            "<text x=\"{x}\" y=\"{y}\" fill=\"{fill}\" font-family=\"{font}\" font-size=\"{size}\" font-weight=\"{weight}\" text-anchor=\"{anchor}\">{}</text>",
            xml_escape(value)
        )
    }

    /// Measure shaped text width in source SVG pixels using the loaded `usvg` font database.
    pub(crate) fn measure_text_width(&self, text: &str, font: &str, size: f32, weight: u16) -> f32 {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return 0.0;
        }
        let svg = format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"4000\" height=\"200\"><text x=\"0\" y=\"120\" font-family=\"{font}\" font-size=\"{size}\" font-weight=\"{weight}\">{}</text></svg>",
            xml_escape(trimmed)
        );
        let opts = usvg::Options {
            fontdb: Arc::clone(&self.fontdb),
            ..Default::default()
        };
        match usvg::Tree::from_str(&svg, &opts) {
            Ok(tree) => {
                let bbox = tree.root().bounding_box();
                bbox.right().max(bbox.width())
            }
            Err(_) => trimmed.chars().count() as f32 * size * 0.62,
        }
    }

    fn fit_single_line(
        &self,
        text: &str,
        font: &str,
        size: f32,
        weight: u16,
        max_width: f32,
    ) -> String {
        let cleaned = normalize_whitespace(text);
        if cleaned.is_empty() {
            return String::new();
        }
        if self.measure_text_width(&cleaned, font, size, weight) <= max_width {
            return cleaned;
        }
        let chars: Vec<char> = cleaned.chars().collect();
        let mut lo = 0usize;
        let mut hi = chars.len();
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            let mut candidate: String = chars[..mid].iter().collect();
            candidate = candidate.trim_end().to_string();
            candidate.push('…');
            if self.measure_text_width(&candidate, font, size, weight) <= max_width {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        if lo == 0 {
            "…".to_string()
        } else {
            let mut out: String = chars[..lo].iter().collect();
            out = out.trim_end().to_string();
            out.push('…');
            out
        }
    }

    /// Wrap text across up to `max_lines` using exact font measurements, respecting
    /// Latin word breaks and CJK kinsoku punctuation rules.
    pub(crate) fn wrap_text_lines(
        &self,
        text: &str,
        font: &str,
        size: f32,
        weight: u16,
        max_width: f32,
        max_lines: usize,
    ) -> Vec<String> {
        let cleaned = normalize_whitespace(text);
        if cleaned.is_empty() || max_lines == 0 {
            return vec![String::new()];
        }
        if max_lines == 1 || self.measure_text_width(&cleaned, font, size, weight) <= max_width {
            return vec![self.fit_single_line(&cleaned, font, size, weight, max_width)];
        }

        let mut lines = Vec::with_capacity(max_lines);
        let mut remaining = cleaned.as_str();

        while !remaining.is_empty() && lines.len() + 1 < max_lines {
            let rem = remaining.trim_start();
            if rem.is_empty() {
                break;
            }
            if self.measure_text_width(rem, font, size, weight) <= max_width {
                lines.push(rem.to_string());
                remaining = "";
                break;
            }
            let break_byte = self.find_line_break(rem, font, size, weight, max_width);
            let line = rem[..break_byte].trim_end();
            if line.is_empty() {
                // Force at least one character to guarantee progress.
                let first_len = rem
                    .chars()
                    .next()
                    .map(|c| c.len_utf8())
                    .unwrap_or(rem.len());
                lines.push(rem[..first_len].to_string());
                remaining = rem[first_len..].trim_start();
            } else {
                lines.push(line.to_string());
                remaining = rem[break_byte..].trim_start();
            }
        }

        let tail = remaining.trim();
        if !tail.is_empty() {
            lines.push(self.fit_single_line(tail, font, size, weight, max_width));
        }

        if lines.is_empty() {
            lines.push(String::new());
        }
        lines
    }

    fn find_line_break(
        &self,
        text: &str,
        font: &str,
        size: f32,
        weight: u16,
        max_width: f32,
    ) -> usize {
        // Collect byte indices of candidate break positions.
        let char_indices: Vec<(usize, char)> = text.char_indices().collect();
        let mut breaks: Vec<usize> = Vec::new();
        for i in 0..char_indices.len() {
            let (idx, ch) = char_indices[i];
            let next_byte = if i + 1 < char_indices.len() {
                char_indices[i + 1].0
            } else {
                text.len()
            };
            let next_char = char_indices.get(i + 1).map(|(_, c)| *c);

            if ch.is_whitespace() {
                if idx > 0 {
                    breaks.push(idx);
                }
            } else if (matches!(ch, '-' | '/' | '·')
                || (is_cjk_breakable(ch) && !is_cjk_no_end(ch)))
                && next_byte < text.len()
                && !next_char.is_some_and(is_cjk_no_start)
            {
                breaks.push(next_byte);
            }
        }
        breaks.sort_unstable();
        breaks.dedup();

        // Binary search the furthest break point that fits within `max_width`.
        let mut best: Option<usize> = None;
        let mut lo = 0usize;
        let mut hi = breaks.len();
        while lo < hi {
            let mid = (lo + hi) / 2;
            let pos = breaks[mid];
            let slice = text[..pos].trim_end();
            if self.measure_text_width(slice, font, size, weight) <= max_width {
                best = Some(pos);
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if let Some(pos) = best {
            return pos;
        }

        // No natural break fits (e.g. very long unbroken token): fall back to char binary search.
        let mut clo = 1usize;
        let mut chi = char_indices.len();
        let mut cbest = char_indices.get(1).map(|(b, _)| *b).unwrap_or(text.len());
        while clo <= chi {
            let mid = (clo + chi) / 2;
            let pos = if mid < char_indices.len() {
                char_indices[mid].0
            } else {
                text.len()
            };
            if self.measure_text_width(&text[..pos], font, size, weight) <= max_width {
                cbest = pos;
                clo = mid + 1;
            } else {
                if mid == 0 {
                    break;
                }
                chi = mid - 1;
            }
        }
        cbest
    }

    pub fn rasterize_svg(&self, svg_content: &str) -> Result<Vec<u8>> {
        let opts = usvg::Options {
            fontdb: Arc::clone(&self.fontdb),
            ..Default::default()
        };
        let tree = usvg::Tree::from_str(svg_content, &opts)
            .context("failed to parse generated status sheet SVG")?;
        let size = tree.size();

        // Primary output is 2x (1760px wide). For very tall multi-satellite sheets
        // that would exceed MAX_MEDIA_BYTES, step down scale gracefully so the image
        // remains crisp and deliverable instead of degrading to text.
        for scale in [RENDER_SCALE, 1.5_f32, 1.0_f32] {
            let width = (size.width() * scale).ceil() as u32;
            let height = (size.height() * scale).ceil() as u32;

            let mut pixmap = tiny_skia::Pixmap::new(width, height)
                .ok_or_else(|| anyhow::anyhow!("failed to allocate {}x{} pixmap", width, height))?;
            let transform = tiny_skia::Transform::from_scale(scale, scale);
            resvg::render(&tree, transform, &mut pixmap.as_mut());

            let png = pixmap
                .encode_png()
                .context("failed to encode status sheet PNG")?;
            if png.is_empty() {
                bail!("encoded PNG is unexpectedly empty");
            }
            if png.len() <= crate::media::MAX_MEDIA_BYTES || (scale - 1.0).abs() < f32::EPSILON {
                if (scale - RENDER_SCALE).abs() > f32::EPSILON {
                    tracing::info!(
                        scale,
                        width,
                        height,
                        bytes = png.len(),
                        "Stepped down render scale to stay within media budget"
                    );
                }
                return Ok(png);
            }
        }
        unreachable!("loop returns at 1.0 scale")
    }
}

fn build_sans_family(db: &fontdb::Database) -> String {
    let mut fams: Vec<&str> = Vec::new();
    if has_family(db, "Roboto") {
        fams.push("Roboto");
    }
    if has_family(db, "Droid Sans Fallback") {
        fams.push("Droid Sans Fallback");
    }
    if has_family(db, "Noto Sans CJK SC") {
        fams.push("Noto Sans CJK SC");
    }
    if has_family(db, "Noto Sans") {
        fams.push("Noto Sans");
    }
    if has_family(db, "DejaVu Sans") {
        fams.push("DejaVu Sans");
    }
    fams.push("sans-serif");
    fams.join(", ")
}

fn build_mono_family(db: &fontdb::Database) -> String {
    let mut fams: Vec<&str> = Vec::new();
    if has_family(db, "JetBrains Mono NL") {
        fams.push("JetBrains Mono NL");
    }
    if has_family(db, "JetBrains Mono") {
        fams.push("JetBrains Mono");
    }
    if has_family(db, "DejaVu Sans Mono") {
        fams.push("DejaVu Sans Mono");
    }
    fams.push("monospace");
    fams.join(", ")
}

fn has_family(db: &fontdb::Database, name: &str) -> bool {
    db.faces().any(|face| {
        face.families
            .iter()
            .any(|(fam, _)| fam.eq_ignore_ascii_case(name))
    })
}

fn load_quotes_or_default(path: &Path) -> Vec<QuoteEntry> {
    if !path.is_file() {
        return default_quotes();
    }
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| toml::from_str::<QuotesFile>(&raw).ok())
        .map(|mut file| {
            file.quotes.retain(|q| !q.text.trim().is_empty());
            file.quotes
        })
        .filter(|quotes| !quotes.is_empty())
        .unwrap_or_else(default_quotes)
}

fn default_quotes() -> Vec<QuoteEntry> {
    vec![QuoteEntry {
        text: "All observation times are shown in UTC.".into(),
        credit: "— Rinko".into(),
    }]
}

fn status_spec(status: ReportStatus) -> (&'static str, &'static str) {
    match status {
        ReportStatus::Blue => ("Active", "#648FFF"),
        ReportStatus::Yellow => ("Telemetry", "#FFB000"),
        ReportStatus::Orange => ("Conflicted", "#FE6100"),
        ReportStatus::Red => ("Not heard", "#DC267F"),
        ReportStatus::Purple => ("Crew active", "#785EF0"),
        ReportStatus::Unknown => ("Unknown", "#6F7982"),
    }
}

fn satellite_display_name(rec: &SatRecord) -> String {
    let base = rec.base_name.trim();
    if !base.is_empty() {
        base.replace('_', " ")
    } else {
        rec.primary_label.trim().replace('_', " ")
    }
}

fn format_payload_badge(rec: &SatRecord) -> Option<String> {
    if let Some(tok) = rec.mode_token.as_deref() {
        let cleaned = tok.trim().replace('_', " ");
        if !cleaned.is_empty() {
            return Some(cleaned);
        }
    }
    match rec.mode_class {
        ModeClass::Voice => Some("FM".to_string()),
        ModeClass::Linear => Some("Linear".to_string()),
        ModeClass::Data => Some("Digital".to_string()),
        ModeClass::Imaging => Some("Imaging".to_string()),
        ModeClass::Telemetry => Some("Telemetry".to_string()),
        ModeClass::Datv => Some("DATV".to_string()),
        ModeClass::Crew => Some("Crew".to_string()),
        ModeClass::Novelty => Some("Novelty".to_string()),
        ModeClass::Unknown => None,
    }
}

fn format_history_subline(
    rec: &SatRecord,
    payload_badge: Option<&str>,
    history_hours: i64,
) -> String {
    if rec.mode_class == ModeClass::Linear
        && payload_badge.is_some_and(|p| !p.to_ascii_lowercase().contains("linear"))
    {
        return format!("Linear · {history_hours}h report history");
    }
    format!("{history_hours}h report history")
}

fn eligible_reports(rec: &SatRecord, history_hours: i64, now: DateTime<Utc>) -> Vec<&AmsatReport> {
    let window = Duration::hours(history_hours.max(1));
    let mut reports: Vec<&AmsatReport> = rec
        .reports
        .iter()
        .filter(|r| {
            let age = now - r.reported_at;
            age >= Duration::zero() && age <= window
        })
        .collect();
    reports.sort_by(|a, b| {
        b.reported_at
            .cmp(&a.reported_at)
            .then_with(|| a.callsign.cmp(&b.callsign))
            .then_with(|| a.grid_square.cmp(&b.grid_square))
            .then_with(|| a.status.as_str().cmp(b.status.as_str()))
    });
    reports
}

fn active_overlays(rec: &SatRecord, now: DateTime<Utc>) -> Vec<&OverlayEntry> {
    let mut overlays: Vec<&OverlayEntry> = rec
        .overlays
        .iter()
        .filter(|ov| !ov.is_expired_at(now))
        .collect();
    overlays.sort_by(|a, b| {
        b.observed_at
            .cmp(&a.observed_at)
            .then_with(|| a.source.cmp(&b.source))
    });
    overlays
}

fn hourly_status(counts: &HashMap<ReportStatus, usize>) -> Option<ReportStatus> {
    if counts.is_empty() {
        return None;
    }
    if counts.get(&ReportStatus::Orange).copied().unwrap_or(0) > 0 {
        return Some(ReportStatus::Orange);
    }
    let known: Vec<(ReportStatus, usize)> = counts
        .iter()
        .filter(|(st, _)| **st != ReportStatus::Unknown)
        .map(|(st, c)| (*st, *c))
        .collect();
    if known.is_empty() {
        return Some(ReportStatus::Unknown);
    }
    let most = known.iter().map(|(_, c)| *c).max().unwrap_or(0);
    let leaders: Vec<ReportStatus> = known
        .into_iter()
        .filter(|(_, c)| *c == most)
        .map(|(st, _)| st)
        .collect();
    if leaders.len() == 1 {
        Some(leaders[0])
    } else {
        Some(ReportStatus::Orange)
    }
}

fn activity_summary(
    reports: &[&AmsatReport],
    now: DateTime<Utc>,
) -> (usize, [Option<ReportStatus>; ACTIVITY_HOURS]) {
    let mut count = 0usize;
    let mut buckets: [HashMap<ReportStatus, usize>; ACTIVITY_HOURS] =
        std::array::from_fn(|_| HashMap::new());
    let window_secs = (ACTIVITY_HOURS as i64) * 3600;
    for report in reports {
        let age_secs = (now - report.reported_at).num_seconds();
        if (0..window_secs).contains(&age_secs) {
            count += 1;
            let slot = ACTIVITY_HOURS - 1 - (age_secs / 3600) as usize;
            *buckets[slot].entry(report.status).or_insert(0) += 1;
        }
    }
    let statuses = std::array::from_fn(|idx| hourly_status(&buckets[idx]));
    (count, statuses)
}

fn format_relative_age(ts: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let total_mins = (now - ts).num_seconds().max(0) / 60;
    if total_mins < 1 {
        return "Just now".to_string();
    }
    if total_mins < 60 {
        return format!("{total_mins}m ago");
    }
    let hours = total_mins / 60;
    let mins = total_mins % 60;
    if mins > 0 {
        format!("{hours}h {mins}m ago")
    } else {
        format!("{hours}h ago")
    }
}

fn format_overlay_summary(ov: &OverlayEntry, now: DateTime<Utc>) -> String {
    let source = ov.source.to_ascii_uppercase();
    let age = format_relative_age(ov.observed_at, now);
    let stale_tag = if ov.expires_at.is_none() && (now - ov.observed_at) > Duration::hours(12) {
        " (stale)"
    } else {
        ""
    };

    if let Ok(payload) = ov.payload() {
        return match payload {
            OverlayPayload::CommandedState { on, detail } => {
                let state = if on { "Repeater on" } else { "Repeater off" };
                if detail.trim().is_empty() {
                    format!("{source}{stale_tag} · {state} · {age}")
                } else {
                    format!("{source}{stale_tag} · {state} · {} · {age}", detail.trim())
                }
            }
            OverlayPayload::ScheduledWindow { start, end, note } => {
                let end_str = end
                    .map(|e| format!("–{}", e.format("%H:%MZ")))
                    .unwrap_or_default();
                let window = format!("{}{}", start.format("%m-%d %H:%MZ"), end_str);
                if note.trim().is_empty() {
                    format!("{source}{stale_tag} · {window} · {age}")
                } else {
                    format!("{source}{stale_tag} · {window} · {} · {age}", note.trim())
                }
            }
            OverlayPayload::Announcement { text } => {
                format!("{source}{stale_tag} · {} · {age}", text.trim())
            }
        };
    }

    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&ov.payload_json)
        && let Some(obj) = val.as_object()
        && let Some(status) = obj.get("status").or_else(|| obj.get("repeater"))
    {
        let status_str = status.to_string().trim_matches('"').to_string();
        let state = match status_str.to_ascii_uppercase().as_str() {
            "ON" => "Repeater on".to_string(),
            "OFF" => "Repeater off".to_string(),
            _ => status_str,
        };
        let ctcss = obj
            .get("ctcss")
            .and_then(|v| v.as_str())
            .map(|c| format!(" · CTCSS {c}"))
            .unwrap_or_default();
        return format!("{source}{stale_tag} · {state}{ctcss} · {age}");
    }

    format!("{source}{stale_tag} · {} · {age}", ov.payload_json.trim())
}

fn svg_rect(x: f32, y: i32, w: i32, h: i32, fill: &str) -> String {
    if (x.fract()).abs() < 1e-4 {
        format!(
            "<rect x=\"{}\" y=\"{y}\" width=\"{w}\" height=\"{h}\" fill=\"{fill}\"/>",
            x.round() as i32
        )
    } else {
        format!("<rect x=\"{x:.1}\" y=\"{y}\" width=\"{w}\" height=\"{h}\" fill=\"{fill}\"/>")
    }
}

fn svg_rule(y: i32, fill: &str, thickness: i32) -> String {
    svg_rect(LEFT as f32, y, CONTENT_W, thickness, fill)
}

fn svg_status_tag(x: i32, y: i32, size: i32, fill: &str) -> String {
    format!(
        "<rect class=\"status-tag\" x=\"{x}\" y=\"{y}\" width=\"{size}\" height=\"{size}\" fill=\"{fill}\"/>"
    )
}

fn normalize_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_cjk_breakable(ch: char) -> bool {
    let cp = ch as u32;
    matches!(
        cp,
        0x3000..=0x303F // CJK symbols & punctuation
        | 0x3040..=0x309F // Hiragana
        | 0x30A0..=0x30FF // Katakana
        | 0x3400..=0x4DBF // CJK Unified Ideographs Extension A
        | 0x4E00..=0x9FFF // CJK Unified Ideographs
        | 0xF900..=0xFAFF // CJK Compatibility Ideographs
        | 0xFF00..=0xFFEF // Halfwidth & Fullwidth Forms
    )
}

fn is_cjk_no_start(ch: char) -> bool {
    matches!(
        ch,
        '、' | '。'
            | '，'
            | '．'
            | '！'
            | '？'
            | '：'
            | '；'
            | '）'
            | '」'
            | '』'
            | '】'
            | '》'
            | '〉'
            | '…'
            | '—'
            | '·'
            | ','
            | '.'
            | '!'
            | '?'
            | ':'
            | ';'
            | ')'
            | ']'
    )
}

fn is_cjk_no_end(ch: char) -> bool {
    matches!(ch, '（' | '「' | '『' | '【' | '《' | '〈' | '(' | '[')
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use rinko_amsat::SatKey;

    fn sample_record(now: DateTime<Utc>) -> SatRecord {
        SatRecord {
            key: SatKey::parse_encoded("iss#fm"),
            primary_label: "ISS_[FM]".into(),
            base_name: "ISS".into(),
            mode_token: Some("FM".into()),
            mode_class: ModeClass::Voice,
            retired: false,
            consecutive_upstream_misses: 0,
            last_seen_upstream_at: Some(now),
            last_fetch_ok: true,
            last_fetch_at: Some(now),
            historical_labels: Vec::new(),
            auto_aliases: vec!["iss".into()],
            manual_aliases: Vec::new(),
            reports: vec![
                AmsatReport {
                    callsign: "TEST01".into(),
                    reported_at: now - Duration::minutes(12),
                    status: ReportStatus::Blue,
                    grid_square: "PM00".into(),
                },
                AmsatReport {
                    callsign: "JH1ABC".into(),
                    reported_at: now - Duration::minutes(55),
                    status: ReportStatus::Blue,
                    grid_square: "PM95".into(),
                },
                AmsatReport {
                    callsign: "BI4XYZ".into(),
                    reported_at: now - Duration::hours(3),
                    status: ReportStatus::Purple,
                    grid_square: "OM89".into(),
                },
                AmsatReport {
                    callsign: "VK2DEF".into(),
                    reported_at: now - Duration::hours(8),
                    status: ReportStatus::Yellow,
                    grid_square: "QF56".into(),
                },
            ],
            overlays: vec![OverlayEntry {
                source: "asrtu".into(),
                payload_json: r#"{"repeater":"ON","ctcss":"67.0 Hz"}"#.into(),
                observed_at: now - Duration::minutes(8),
                expires_at: None,
            }],
        }
    }

    #[test]
    fn local_quotes_are_optional() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("quotes.toml");
        assert_eq!(load_quotes_or_default(&path), default_quotes());
        std::fs::write(&path, r#"quotes = [{ text = " ", credit = "" }]"#).unwrap();
        assert_eq!(load_quotes_or_default(&path), default_quotes());
        std::fs::write(&path, r#"quotes = [{ text = "Local", credit = "Test" }]"#).unwrap();
        assert_eq!(load_quotes_or_default(&path)[0].text, "Local");
    }

    #[test]
    fn renders_v24_news_and_quote_modes_to_png() {
        let now = Utc.with_ymd_and_hms(2026, 11, 20, 15, 0, 0).unwrap();
        let rec = sample_record(now);
        let ticker = vec![TickerEntry {
            source_label: "@ARISS_Intl".into(),
            timestamp_label: "11-20 13:10".into(),
            text: "ISS cross-band voice repeater active on 145.990 MHz (CTCSS 67.0 Hz) / 437.800 MHz over Asia-Pacific passes.".into(),
        }];

        let renderer = DashboardRenderer::new(Path::new("../../assets/fonts"));
        let footer = "Satellite status data: AMSAT, https://status.amsat.org · CC BY 4.0";

        let svg_news = renderer.build_svg("ISS", 42, &[&rec], &ticker, now);
        assert!(svg_news.contains("AMSAT status"));
        assert!(svg_news.contains("Dispatch · 24h"));
        assert!(svg_news.contains(footer));
        assert!(
            svg_news
                .lines()
                .any(|line| line.contains(footer) && line.contains(CREDIT_INK))
        );
        assert!(!svg_news.contains("#042"));
        assert!(svg_news.contains("#F8F9F5"));
        assert!(svg_news.contains("#648FFF"));
        assert!(svg_news.contains("Telemetry · ASRTU · Repeater on · CTCSS 67.0 Hz · 8m ago"));

        let png_news = renderer
            .render_png("ISS", 42, &[&rec], &ticker, now)
            .unwrap();
        assert!(png_news.len() > 4096);
        assert_eq!(&png_news[..8], b"\x89PNG\r\n\x1a\n");

        let svg_quote = renderer.build_svg("ISS", 43, &[&rec], &[], now);
        assert!(svg_quote.contains("Quote"));
        assert!(svg_quote.contains(footer));
        assert!(!svg_quote.contains("#043"));
        let png_quote = renderer.render_png("ISS", 43, &[&rec], &[], now).unwrap();
        assert!(png_quote.len() > 4096);
        assert_eq!(&png_quote[..8], b"\x89PNG\r\n\x1a\n");

        // Cache key differs between News and Quote mode.
        let key_news = renderer.cache_key("ISS", 42, &[&rec], &ticker, now);
        let key_quote = renderer.cache_key("ISS", 42, &[&rec], &[], now);
        assert_ne!(key_news, key_quote);
    }

    #[test]
    fn activity_ruler_resolves_conflicts_ties_and_old_reports() {
        let now = Utc.with_ymd_and_hms(2026, 11, 20, 15, 0, 0).unwrap();
        let r1 = AmsatReport {
            callsign: "BA7JKL".into(),
            reported_at: now - Duration::minutes(24), // slot 23 -> explicit conflict
            status: ReportStatus::Orange,
            grid_square: "OL63".into(),
        };
        let r2 = AmsatReport {
            callsign: "HL2MNO".into(),
            reported_at: now - Duration::hours(4), // slot 19 -> tie active vs not_heard
            status: ReportStatus::Blue,
            grid_square: "PM37".into(),
        };
        let r3 = AmsatReport {
            callsign: "HL2NQP".into(),
            reported_at: now - Duration::hours(4) - Duration::minutes(22), // slot 19
            status: ReportStatus::Red,
            grid_square: "PM47".into(),
        };
        let r_old = AmsatReport {
            callsign: "OLD1AA".into(),
            reported_at: now - Duration::hours(30), // outside 24h ruler, inside 48h history
            status: ReportStatus::Blue,
            grid_square: "PM00".into(),
        };
        let r_future = AmsatReport {
            callsign: "FUT1AA".into(),
            reported_at: now + Duration::minutes(5), // excluded
            status: ReportStatus::Blue,
            grid_square: "PM00".into(),
        };

        let refs = [&r1, &r2, &r3, &r_old, &r_future];
        let (count, bins) = activity_summary(&refs, now);
        assert_eq!(count, 3);
        assert_eq!(bins[23], Some(ReportStatus::Orange));
        assert_eq!(bins[19], Some(ReportStatus::Orange));
        assert_eq!(bins[0], None);
    }

    #[test]
    fn omits_expired_overlays_and_counts_overflow_reports() {
        let now = Utc.with_ymd_and_hms(2026, 11, 20, 15, 0, 0).unwrap();
        let mut rec = sample_record(now);
        rec.overlays = vec![OverlayEntry {
            source: "asrtu".into(),
            payload_json: r#"{"repeater":"ON"}"#.into(),
            observed_at: now - Duration::hours(10),
            expires_at: Some(now - Duration::minutes(1)),
        }];
        for i in 0..7 {
            rec.reports.push(AmsatReport {
                callsign: format!("BG5FN{}", i),
                reported_at: now - Duration::hours(i + 1),
                status: ReportStatus::Blue,
                grid_square: "PM00".into(),
            });
        }
        let renderer = DashboardRenderer::new(Path::new("../../assets/fonts"));
        let svg = renderer.build_svg("ISS", 1, &[&rec], &[], now);
        assert!(!svg.contains("Telemetry · ASRTU"));
        assert!(svg.contains("Showing 5 of 11 reports"));
    }

    #[test]
    fn multi_card_sheet_stays_within_media_byte_budget() {
        let now = Utc.with_ymd_and_hms(2026, 11, 20, 15, 0, 0).unwrap();
        let rec = sample_record(now);
        let cards: Vec<&SatRecord> = vec![&rec; 10];
        let renderer = DashboardRenderer::new(Path::new("../../assets/fonts"));
        let png = renderer.render_png("MULTI", 99, &cards, &[], now).unwrap();
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        assert!(
            png.len() <= crate::media::MAX_MEDIA_BYTES,
            "PNG {} bytes exceeded MAX_MEDIA_BYTES",
            png.len()
        );
    }
}
