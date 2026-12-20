use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use rinko_amsat::{Outcome, SatRecord};
use rinko_proto::v1::{
    CommandManifest, CommandSpec, EventReply, ImageBlock, MediaRef, ReplyBlock, TextBlock,
    reply_block,
};
use uuid::Uuid;

use crate::media::MediaStore;
use crate::render::{AMSAT_STATUS_CREDIT, AMSAT_STATUS_LICENSE, DashboardRenderer, TickerEntry};
use crate::store::RinkoStore;

pub const COMMAND_MANIFEST_VERSION: u64 = 1;

/// Single source of truth for all Rinko commands, shared across every frontend.
pub struct CommandRegistry {
    store: Arc<RinkoStore>,
    renderer: Arc<DashboardRenderer>,
    media: Arc<MediaStore>,
    stale_after_secs: u64,
}

impl CommandRegistry {
    pub fn new(
        store: Arc<RinkoStore>,
        renderer: Arc<DashboardRenderer>,
        media: Arc<MediaStore>,
    ) -> Self {
        Self {
            store,
            renderer,
            media,
            stale_after_secs: 3600,
        }
    }

    pub fn with_refresh_interval(mut self, seconds: u64) -> Self {
        self.stale_after_secs = seconds.saturating_mul(3).max(3600);
        self
    }

    pub(crate) fn stale_notice(
        &self,
        updated_at: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> Option<String> {
        let Some(last) = updated_at else {
            return Some("Stale AMSAT cache: last sync unknown.".into());
        };
        let age = (now - last).num_seconds().max(0) as u64;
        (age >= self.stale_after_secs).then(|| {
            format!(
                "Stale AMSAT cache: last sync {}.",
                last.format("%Y-%m-%d %H:%M UTC")
            )
        })
    }

    pub fn manifest(&self) -> CommandManifest {
        CommandManifest {
            version: COMMAND_MANIFEST_VERSION,
            commands: vec![
                CommandSpec {
                    name: "q".to_string(),
                    aliases: vec!["query".to_string()],
                    usage: "/q <satellite>".to_string(),
                    description: "Query AMSAT satellite status and recent reports.".to_string(),
                },
                CommandSpec {
                    name: "help".to_string(),
                    aliases: vec!["h".to_string()],
                    usage: "/help".to_string(),
                    description: "Show available Rinko commands.".to_string(),
                },
            ],
        }
    }

    /// Parse and execute a user text input against the single command table.
    pub async fn handle_text(&self, input: &str) -> EventReply {
        let Some((cmd, args)) = parse_command(input) else {
            return text_reply(
                false,
                "Please start your message with a command, e.g. /q ISS or /help.",
            );
        };

        match cmd.to_ascii_lowercase().as_str() {
            "q" | "query" => self.handle_query(args).await,
            "help" | "h" => self.handle_help(),
            other => text_reply(false, format!("Unknown command '/{}'. Try /help.", other)),
        }
    }

    fn handle_help(&self) -> EventReply {
        let mut lines = vec!["Rinko Bot Commands:".to_string()];
        for spec in self.manifest().commands {
            let aliases = if spec.aliases.is_empty() {
                String::new()
            } else {
                format!(" (aliases: {})", spec.aliases.join(", "))
            };
            lines.push(format!("- {}{}: {}", spec.usage, aliases, spec.description));
        }
        lines.extend([
            String::new(),
            "Data credits".to_string(),
            AMSAT_STATUS_CREDIT.to_string(),
            format!("License: {AMSAT_STATUS_LICENSE}, https://creativecommons.org/licenses/by/4.0/"),
            "Changes by Rinko: Normalized satellite labels, selected recent reports, and summarized activity by hour.".to_string(),
        ]);
        text_reply(true, lines.join("\n"))
    }

    async fn handle_query(&self, args: &str) -> EventReply {
        let query = args.trim();
        if query.is_empty() {
            return text_reply(false, "Usage: /q <satellite>. Example: /q ISS");
        }

        let snap = self.store.current_sat_snapshot();
        if snap.is_empty() {
            return text_reply(
                false,
                "AMSAT satellite data is still initializing. Please try again shortly.",
            );
        }

        match snap.lookup(query) {
            Outcome::Hits(hits) => {
                let records: Vec<&SatRecord> = hits.iter().map(|h| h.entry).collect();
                let now = Utc::now();
                let mut fallback_text = format_text_summary(&records, now);

                // Pull up to 3 recent (24h) serious intel entries linked to these satellites.
                let sat_keys: Vec<String> = records.iter().map(|r| r.key.encode()).collect();
                let mut ticker = match self
                    .store
                    .query_serious_intel(now - Duration::hours(24), sat_keys, 3)
                    .await
                {
                    Ok(items) => items
                        .into_iter()
                        .map(|item| TickerEntry {
                            source_label: item.source,
                            timestamp_label: item.published_at.format("%m-%d %H:%M").to_string(),
                            text: if item.summary.trim().is_empty() {
                                item.title
                            } else {
                                item.summary
                            },
                        })
                        .collect::<Vec<_>>(),
                    Err(e) => {
                        tracing::warn!("Failed to load serious intel ticker: {}", e);
                        Vec::new()
                    }
                };

                // The rendered strip participates in the cache key.
                if let Some(notice) = self.stale_notice(snap.updated_at, now) {
                    fallback_text = format!("{notice}\n{fallback_text}");
                    ticker = vec![TickerEntry {
                        text: notice,
                        source_label: "Rinko".into(),
                        timestamp_label: String::new(),
                    }];
                }
                let cache_key =
                    self.renderer
                        .cache_key(query, snap.generation, &records, &ticker, now);
                let renderer = Arc::clone(&self.renderer);
                let owned_records: Vec<SatRecord> = records.into_iter().cloned().collect();
                let query_owned = query.to_string();
                let generation = snap.generation;

                match self
                    .media
                    .get_or_render(&cache_key, move || {
                        let refs: Vec<&SatRecord> = owned_records.iter().collect();
                        renderer.render_png(&query_owned, generation, &refs, &ticker, now)
                    })
                    .await
                {
                    Ok(asset) => EventReply {
                        reply_id: Uuid::now_v7().to_string(),
                        success: true,
                        blocks: vec![ReplyBlock {
                            kind: Some(reply_block::Kind::Image(ImageBlock {
                                media: Some(MediaRef {
                                    asset_id: asset.asset_id,
                                    mime_type: asset.mime_type,
                                    byte_size: asset.byte_size,
                                    public_url: asset.public_url.unwrap_or_default(),
                                    expires_at_unix_ms: asset.expires_at.timestamp_millis(),
                                }),
                                fallback_text,
                            })),
                        }],
                    },
                    Err(e) => {
                        tracing::warn!("Dashboard render failed, falling back to text: {}", e);
                        text_reply(true, fallback_text)
                    }
                }
            }
            Outcome::Miss(suggestions) => {
                let msg = if suggestions.is_empty() {
                    format!("No satellite matched \"{}\".", query)
                } else {
                    format!(
                        "No satellite matched \"{}\". Did you mean: {}?",
                        query,
                        suggestions.labels.join(", ")
                    )
                };
                text_reply(false, msg)
            }
        }
    }
}

fn parse_command(input: &str) -> Option<(&str, &str)> {
    let trimmed = input.trim();
    let rest = trimmed
        .strip_prefix('/')
        .or_else(|| trimmed.strip_prefix('\\'))?;
    if rest.is_empty() {
        return None;
    }
    match rest.find(char::is_whitespace) {
        Some(idx) => Some((&rest[..idx], rest[idx..].trim())),
        None => Some((rest, "")),
    }
}

fn format_text_summary(records: &[&SatRecord], now: chrono::DateTime<Utc>) -> String {
    let mut out = Vec::new();
    for rec in records {
        let latest = rec
            .reports
            .iter()
            .find(|r| r.reported_at <= now)
            .map(|r| {
                format!(
                    "{} ({}) @ {}",
                    r.status.as_str(),
                    r.callsign,
                    r.reported_at.format("%m-%d %H:%MZ")
                )
            })
            .unwrap_or_else(|| "no recent reports".to_string());
        out.push(format!(
            "{} [{}]: {}",
            rec.primary_label,
            rec.key.encode(),
            latest
        ));
    }
    out.push(format!("{AMSAT_STATUS_CREDIT} · {AMSAT_STATUS_LICENSE}"));
    out.join("\n")
}

fn text_reply(success: bool, content: impl Into<String>) -> EventReply {
    EventReply {
        reply_id: Uuid::now_v7().to_string(),
        success,
        blocks: vec![ReplyBlock {
            kind: Some(reply_block::Kind::Text(TextBlock {
                content: content.into(),
            })),
        }],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rinko_amsat::{AmsatReport, ModeClass, ReportStatus, SatKey, SatRegistry};
    use std::path::Path;
    use tempfile::TempDir;

    #[tokio::test]
    async fn empty_snapshot_returns_initializing_notice() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(RinkoStore::open(&dir.path().join("rinko.db")).unwrap());
        let renderer = Arc::new(DashboardRenderer::new(Path::new("../../assets/fonts")));
        let media = Arc::new(MediaStore::new(dir.path().join("media"), None).unwrap());
        let reg = CommandRegistry::new(Arc::clone(&store), renderer, media);
        let now = Utc::now();
        assert!(
            reg.stale_notice(Some(now - Duration::minutes(59)), now)
                .is_none()
        );
        assert!(
            reg.stale_notice(Some(now - Duration::hours(1)), now)
                .is_some()
        );
        let reg = reg.with_refresh_interval(3600);
        assert!(
            reg.stale_notice(Some(now - Duration::hours(2)), now)
                .is_none()
        );
        assert!(
            reg.stale_notice(Some(now - Duration::hours(3)), now)
                .is_some()
        );
        assert!(reg.stale_notice(None, now).is_some());

        let reply = reg.handle_text("/q ISS").await;
        assert!(!reply.success);
        match reply.blocks[0].kind.as_ref().unwrap() {
            reply_block::Kind::Text(t) => assert!(t.content.contains("initializing")),
            _ => panic!("expected text reply"),
        }

        if let Ok(s) = Arc::try_unwrap(store) {
            s.shutdown().await;
        }
    }

    #[tokio::test]
    async fn query_renders_image_block_with_text_fallback() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(RinkoStore::open(&dir.path().join("rinko.db")).unwrap());
        let now = Utc::now();
        let rec = SatRecord {
            key: SatKey::parse_encoded("iss#fm"),
            primary_label: "ISS_[FM]".into(),
            base_name: "ISS".into(),
            mode_token: Some("fm".into()),
            mode_class: ModeClass::Voice,
            retired: false,
            consecutive_upstream_misses: 0,
            last_seen_upstream_at: Some(now),
            last_fetch_ok: true,
            last_fetch_at: Some(now),
            historical_labels: Vec::new(),
            auto_aliases: vec!["iss".into()],
            manual_aliases: Vec::new(),
            reports: vec![AmsatReport {
                callsign: "TEST01".into(),
                reported_at: now,
                status: ReportStatus::Blue,
                grid_square: "PM00".into(),
            }],
            overlays: Vec::new(),
        };
        store
            .commit_sat_registry(0, SatRegistry::from_records(vec![rec]), now)
            .await
            .unwrap();

        let renderer = Arc::new(DashboardRenderer::new(Path::new("../../assets/fonts")));
        let media = Arc::new(MediaStore::new(dir.path().join("media"), None).unwrap());
        let reg = CommandRegistry::new(Arc::clone(&store), renderer, Arc::clone(&media));

        let reply = reg.handle_text("/q ISS").await;
        assert!(reply.success);
        match reply.blocks[0].kind.as_ref().unwrap() {
            reply_block::Kind::Image(img) => {
                let m = img.media.as_ref().unwrap();
                assert!(img.fallback_text.contains("ISS_[FM]"));
                assert!(img.fallback_text.contains("TEST01"));
                let bytes = media.get_png(&m.asset_id).await.unwrap().unwrap();
                assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
            }
            _ => panic!("expected image reply"),
        }

        let help = reg.handle_text("/help").await;
        assert!(help.success);
        match help.blocks[0].kind.as_ref().unwrap() {
            reply_block::Kind::Text(t) => {
                assert!(t.content.contains(AMSAT_STATUS_CREDIT));
                assert!(
                    t.content
                        .contains("https://creativecommons.org/licenses/by/4.0/")
                );
                assert!(t.content.contains("Changes by Rinko"));
            }
            _ => panic!("expected text reply"),
        }
    }
}
