pub mod migrations;

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::thread::JoinHandle;

use anyhow::{Context, Result, anyhow, bail};
use arc_swap::ArcSwap;
use chrono::{DateTime, Utc};
use rinko_amsat::{
    AmsatReport, ModeClass, OverlayEntry, ReportStatus, SatKey, SatRecord, SatRegistry, SatSnapshot,
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use tokio::sync::{mpsc, oneshot};

const WRITER_QUEUE_CAPACITY: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncCursor {
    pub source: String,
    pub consumer_id: String,
    pub instance_id: String,
    pub cursor_value: String,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntelRecord {
    pub id: i64,
    pub kind: String,
    pub source: String,
    pub dedup_key: String,
    pub title: String,
    pub summary: String,
    pub body: String,
    pub url: String,
    pub urgency: String,
    pub published_at: DateTime<Utc>,
    pub ingested_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
    pub related_sat_keys: Vec<String>,
}

enum StoreCommand {
    CommitSatRegistry {
        expected_generation: u64,
        registry: SatRegistry,
        now: DateTime<Utc>,
        reply: oneshot::Sender<Result<u64>>,
    },
    GetCursor {
        source: String,
        consumer_id: String,
        reply: oneshot::Sender<Result<Option<SyncCursor>>>,
    },
    SetCursor {
        cursor: SyncCursor,
        reply: oneshot::Sender<Result<()>>,
    },
    UpsertIntelBatch {
        items: Vec<IntelRecord>,
        cursor: Option<SyncCursor>,
        reply: oneshot::Sender<Result<usize>>,
    },
    QuerySeriousIntel {
        since: DateTime<Utc>,
        sat_keys: Vec<String>,
        limit: usize,
        reply: oneshot::Sender<Result<Vec<IntelRecord>>>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

/// Authoritative SQLite store backed by a dedicated single writer thread
/// plus a lock-free `ArcSwap<SatSnapshot>` read projection.
pub struct RinkoStore {
    tx: mpsc::Sender<StoreCommand>,
    snapshot: Arc<ArcSwap<SatSnapshot>>,
    writer_handle: Option<JoinHandle<()>>,
}

impl RinkoStore {
    /// Open (or create) the SQLite database at `db_path`, run schema migrations,
    /// load the initial committed `SatSnapshot`, and start the dedicated writer thread.
    pub fn open(db_path: &Path) -> Result<Self> {
        if let Some(parent) = db_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("failed to create state directory '{}'", parent.display())
            })?;
        }

        let mut conn = Connection::open(db_path)
            .with_context(|| format!("failed to open SQLite database '{}'", db_path.display()))?;
        configure_connection(&conn)?;
        migrations::run_migrations(&mut conn)?;

        let initial_snapshot = load_sat_snapshot(&conn)?;
        let snapshot = Arc::new(ArcSwap::from_pointee(initial_snapshot));

        let (tx, mut rx) = mpsc::channel::<StoreCommand>(WRITER_QUEUE_CAPACITY);
        let snapshot_for_writer = Arc::clone(&snapshot);

        let writer_handle = std::thread::Builder::new()
            .name("rinko-sqlite-writer".to_string())
            .spawn(move || {
                while let Some(cmd) = rx.blocking_recv() {
                    match cmd {
                        StoreCommand::CommitSatRegistry {
                            expected_generation,
                            registry,
                            now,
                            reply,
                        } => {
                            let res = commit_sat_and_publish(
                                &mut conn,
                                &snapshot_for_writer,
                                expected_generation,
                                registry,
                                now,
                            );
                            let _ = reply.send(res);
                        }
                        StoreCommand::GetCursor {
                            source,
                            consumer_id,
                            reply,
                        } => {
                            let _ = reply.send(read_cursor(&conn, &source, &consumer_id));
                        }
                        StoreCommand::SetCursor { cursor, reply } => {
                            let _ = reply.send(write_cursor(&mut conn, &cursor));
                        }
                        StoreCommand::UpsertIntelBatch {
                            items,
                            cursor,
                            reply,
                        } => {
                            let _ =
                                reply.send(upsert_intel_batch(&mut conn, &items, cursor.as_ref()));
                        }
                        StoreCommand::QuerySeriousIntel {
                            since,
                            sat_keys,
                            limit,
                            reply,
                        } => {
                            let _ =
                                reply.send(query_serious_intel(&conn, since, &sat_keys, limit));
                        }
                        StoreCommand::Shutdown { reply } => {
                            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
                            let _ = reply.send(());
                            break;
                        }
                    }
                }
            })
            .context("failed to spawn SQLite writer thread")?;

        Ok(Self {
            tx,
            snapshot,
            writer_handle: Some(writer_handle),
        })
    }

    /// Lock-free handle to the current committed AMSAT snapshot.
    pub fn sat_snapshot_handle(&self) -> Arc<ArcSwap<SatSnapshot>> {
        Arc::clone(&self.snapshot)
    }

    /// Capture the current committed AMSAT snapshot without any lock contention.
    pub fn current_sat_snapshot(&self) -> Arc<SatSnapshot> {
        self.snapshot.load_full()
    }

    /// Commit a new `SatRegistry` in a single transaction if `expected_generation`
    /// still matches SQLite, and synchronously publish the new `ArcSwap` snapshot
    /// on the writer thread immediately after `COMMIT` succeeds.
    pub async fn commit_sat_registry(
        &self,
        expected_generation: u64,
        registry: SatRegistry,
        now: DateTime<Utc>,
    ) -> Result<u64> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(StoreCommand::CommitSatRegistry {
                expected_generation,
                registry,
                now,
                reply: reply_tx,
            })
            .await
            .map_err(|_| anyhow!("SQLite writer thread is closed"))?;
        reply_rx
            .await
            .map_err(|_| anyhow!("SQLite writer thread dropped reply"))?
    }

    pub async fn get_cursor(&self, source: &str, consumer_id: &str) -> Result<Option<SyncCursor>> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(StoreCommand::GetCursor {
                source: source.to_string(),
                consumer_id: consumer_id.to_string(),
                reply: reply_tx,
            })
            .await
            .map_err(|_| anyhow!("SQLite writer thread is closed"))?;
        reply_rx
            .await
            .map_err(|_| anyhow!("SQLite writer thread dropped reply"))?
    }

    pub async fn set_cursor(&self, cursor: SyncCursor) -> Result<()> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(StoreCommand::SetCursor {
                cursor,
                reply: reply_tx,
            })
            .await
            .map_err(|_| anyhow!("SQLite writer thread is closed"))?;
        reply_rx
            .await
            .map_err(|_| anyhow!("SQLite writer thread dropped reply"))?
    }

    pub async fn upsert_intel_batch(
        &self,
        items: Vec<IntelRecord>,
        cursor: Option<SyncCursor>,
    ) -> Result<usize> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(StoreCommand::UpsertIntelBatch {
                items,
                cursor,
                reply: reply_tx,
            })
            .await
            .map_err(|_| anyhow!("SQLite writer thread is closed"))?;
        reply_rx
            .await
            .map_err(|_| anyhow!("SQLite writer thread dropped reply"))?
    }

    pub async fn query_serious_intel(
        &self,
        since: DateTime<Utc>,
        sat_keys: Vec<String>,
        limit: usize,
    ) -> Result<Vec<IntelRecord>> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(StoreCommand::QuerySeriousIntel {
                since,
                sat_keys,
                limit,
                reply: reply_tx,
            })
            .await
            .map_err(|_| anyhow!("SQLite writer thread is closed"))?;
        reply_rx
            .await
            .map_err(|_| anyhow!("SQLite writer thread dropped reply"))?
    }

    /// Gracefully flush and stop the dedicated writer thread.
    pub async fn shutdown(mut self) {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .tx
            .send(StoreCommand::Shutdown { reply: reply_tx })
            .await
            .is_ok()
        {
            let _ = reply_rx.await;
        }
        if let Some(handle) = self.writer_handle.take() {
            let _ = handle.join();
        }
    }
}

fn configure_connection(conn: &Connection) -> Result<()> {
    conn.pragma_update(None, "foreign_keys", "ON")
        .context("failed to enable foreign_keys")?;
    conn.pragma_update(None, "busy_timeout", 5000i64)
        .context("failed to set busy_timeout")?;
    let journal_mode: String = conn
        .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
        .context("failed to enable WAL mode")?;
    if !journal_mode.eq_ignore_ascii_case("wal") {
        bail!("expected SQLite journal_mode=wal, got '{}'", journal_mode);
    }
    conn.pragma_update(None, "synchronous", "FULL")
        .context("failed to set synchronous=FULL")?;
    Ok(())
}

fn commit_sat_and_publish(
    conn: &mut Connection,
    snapshot: &ArcSwap<SatSnapshot>,
    expected_generation: u64,
    registry: SatRegistry,
    now: DateTime<Utc>,
) -> Result<u64> {
    let tx = conn
        .transaction()
        .context("failed to start satellite commit transaction")?;

    let current_gen = read_sat_generation_tx(&tx)?;
    if current_gen != expected_generation {
        bail!(
            "stale satellite batch: expected generation {}, current is {}",
            expected_generation,
            current_gen
        );
    }

    let next_gen = current_gen + 1;
    let now_str = now.to_rfc3339();
    let new_reports = report_contents(&registry);
    let latest_report_at = new_reports
        .iter()
        .map(|(_, _, reported_at, _, _)| *reported_at)
        .max();
    let reports_changed = new_reports != report_contents(&snapshot.load().registry);
    let reports_changed_at = if reports_changed {
        tx.execute(
            "INSERT INTO meta (key, value) VALUES ('sat_reports_changed_at', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![now_str],
        )?;
        Some(now_str.clone())
    } else {
        tx.query_row(
            "SELECT value FROM meta WHERE key = 'sat_reports_changed_at'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()?
    };

    // Replace satellite tables atomically within this transaction.
    tx.execute("DELETE FROM satellite_overlays", [])?;
    tx.execute("DELETE FROM satellite_reports", [])?;
    tx.execute("DELETE FROM satellite_labels", [])?;
    tx.execute("DELETE FROM satellites", [])?;

    {
        let mut insert_sat = tx.prepare(
            "INSERT INTO satellites (
                sat_key, primary_label, base_name, mode_token, mode_class,
                retired, consecutive_upstream_misses, last_seen_upstream_at,
                last_fetch_ok, last_fetch_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        )?;
        let mut insert_label = tx.prepare(
            "INSERT OR IGNORE INTO satellite_labels (sat_key, kind, label)
             VALUES (?1, ?2, ?3)",
        )?;
        let mut insert_report = tx.prepare(
            "INSERT OR IGNORE INTO satellite_reports (
                sat_key, bucket_hour, callsign, reported_at, status, grid_square
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?;
        let mut insert_overlay = tx.prepare(
            "INSERT INTO satellite_overlays (
                sat_key, source, payload_json, observed_at, expires_at
             ) VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;

        for rec in registry.records() {
            let key_str = rec.key.encode();
            insert_sat.execute(params![
                key_str,
                rec.primary_label,
                rec.base_name,
                rec.mode_token,
                rec.mode_class.as_str(),
                if rec.retired { 1i64 } else { 0i64 },
                rec.consecutive_upstream_misses as i64,
                rec.last_seen_upstream_at.map(|t| t.to_rfc3339()),
                if rec.last_fetch_ok { 1i64 } else { 0i64 },
                rec.last_fetch_at.map(|t| t.to_rfc3339()),
                now_str,
            ])?;

            for label in &rec.historical_labels {
                insert_label.execute(params![key_str, "history", label])?;
            }
            for label in &rec.auto_aliases {
                insert_label.execute(params![key_str, "auto", label])?;
            }
            for label in &rec.manual_aliases {
                insert_label.execute(params![key_str, "manual", label])?;
            }
            for rep in &rec.reports {
                insert_report.execute(params![
                    key_str,
                    rep.bucket_hour(),
                    rep.callsign,
                    rep.reported_at.to_rfc3339(),
                    rep.status.as_str(),
                    rep.grid_square,
                ])?;
            }
            for ov in &rec.overlays {
                insert_overlay.execute(params![
                    key_str,
                    ov.source,
                    ov.payload_json,
                    ov.observed_at.to_rfc3339(),
                    ov.expires_at.map(|t| t.to_rfc3339()),
                ])?;
            }
        }
    }

    tx.execute(
        "INSERT INTO meta (key, value) VALUES ('sat_generation', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![next_gen.to_string()],
    )?;
    tx.execute(
        "INSERT INTO meta (key, value) VALUES ('sat_updated_at', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![now_str],
    )?;

    tx.commit()
        .context("failed to commit satellite snapshot transaction")?;

    // Publish only after COMMIT succeeds, synchronously on the writer thread.
    snapshot.store(Arc::new(SatSnapshot {
        generation: next_gen,
        updated_at: Some(now),
        registry,
    }));
    tracing::info!(
        generation = next_gen,
        last_successful_sync_at = %now,
        report_data_changed_at = reports_changed_at.as_deref(),
        latest_report_at = ?latest_report_at,
        "Published AMSAT report timestamps"
    );

    Ok(next_gen)
}

fn report_contents(
    registry: &SatRegistry,
) -> HashSet<(&SatKey, &str, DateTime<Utc>, ReportStatus, &str)> {
    registry
        .records()
        .iter()
        .flat_map(|record| {
            record.reports.iter().map(|report| {
                (
                    &record.key,
                    report.callsign.as_str(),
                    report.reported_at,
                    report.status,
                    report.grid_square.as_str(),
                )
            })
        })
        .collect()
}

fn read_sat_generation_tx(tx: &Transaction<'_>) -> Result<u64> {
    let val: Option<String> = tx
        .query_row(
            "SELECT value FROM meta WHERE key = 'sat_generation'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    match val {
        Some(s) => s
            .parse::<u64>()
            .context("invalid sat_generation stored in meta"),
        None => Ok(0),
    }
}

fn load_sat_snapshot(conn: &Connection) -> Result<SatSnapshot> {
    let generation: u64 = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'sat_generation'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    let updated_at: Option<DateTime<Utc>> = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'sat_updated_at'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .and_then(|s| parse_utc(&s).ok());

    let mut records_by_key: HashMap<String, SatRecord> = HashMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT sat_key, primary_label, base_name, mode_token, mode_class,
                    retired, consecutive_upstream_misses, last_seen_upstream_at,
                    last_fetch_ok, last_fetch_at
             FROM satellites",
        )?;
        let rows = stmt.query_map([], |row| {
            let key_str: String = row.get(0)?;
            let primary_label: String = row.get(1)?;
            let base_name: String = row.get(2)?;
            let mode_token: Option<String> = row.get(3)?;
            let mode_class_str: String = row.get(4)?;
            let retired: i64 = row.get(5)?;
            let misses: i64 = row.get(6)?;
            let last_seen: Option<String> = row.get(7)?;
            let fetch_ok: i64 = row.get(8)?;
            let fetch_at: Option<String> = row.get(9)?;
            Ok((
                key_str,
                primary_label,
                base_name,
                mode_token,
                mode_class_str,
                retired,
                misses,
                last_seen,
                fetch_ok,
                fetch_at,
            ))
        })?;

        for row in rows {
            let (
                key_str,
                primary_label,
                base_name,
                mode_token,
                mode_class_str,
                retired,
                misses,
                last_seen,
                fetch_ok,
                fetch_at,
            ) = row?;

            let rec = SatRecord {
                key: SatKey::parse_encoded(&key_str),
                primary_label,
                base_name,
                mode_token,
                mode_class: ModeClass::from_str_lossy(&mode_class_str),
                retired: retired != 0,
                consecutive_upstream_misses: misses.max(0) as u32,
                last_seen_upstream_at: last_seen.as_deref().map(parse_utc).transpose()?,
                last_fetch_ok: fetch_ok != 0,
                last_fetch_at: fetch_at.as_deref().map(parse_utc).transpose()?,
                historical_labels: Vec::new(),
                auto_aliases: Vec::new(),
                manual_aliases: Vec::new(),
                reports: Vec::new(),
                overlays: Vec::new(),
            };
            records_by_key.insert(key_str, rec);
        }
    }

    // Load labels
    {
        let mut stmt = conn.prepare(
            "SELECT sat_key, kind, label FROM satellite_labels ORDER BY sat_key, kind, label",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (sat_key, kind, label) = row?;
            if let Some(rec) = records_by_key.get_mut(&sat_key) {
                match kind.as_str() {
                    "history" => rec.historical_labels.push(label),
                    "auto" => rec.auto_aliases.push(label),
                    "manual" => rec.manual_aliases.push(label),
                    _ => {}
                }
            }
        }
    }

    // Load reports
    {
        let mut stmt = conn.prepare(
            "SELECT sat_key, callsign, reported_at, status, grid_square
             FROM satellite_reports
             ORDER BY sat_key, reported_at DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?;
        for row in rows {
            let (sat_key, callsign, reported_at_str, status_str, grid_square) = row?;
            if let Some(rec) = records_by_key.get_mut(&sat_key) {
                rec.reports.push(AmsatReport {
                    callsign,
                    reported_at: parse_utc(&reported_at_str)?,
                    status: ReportStatus::from_str_lossy(&status_str),
                    grid_square,
                });
            }
        }
    }

    // Load overlays
    {
        let mut stmt = conn.prepare(
            "SELECT sat_key, source, payload_json, observed_at, expires_at
             FROM satellite_overlays
             ORDER BY sat_key, source",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })?;
        for row in rows {
            let (sat_key, source, payload_json, observed_at_str, expires_at_str) = row?;
            if let Some(rec) = records_by_key.get_mut(&sat_key) {
                rec.overlays.push(OverlayEntry {
                    source,
                    payload_json,
                    observed_at: parse_utc(&observed_at_str)?,
                    expires_at: expires_at_str.as_deref().map(parse_utc).transpose()?,
                });
            }
        }
    }

    let mut records: Vec<SatRecord> = records_by_key.into_values().collect();
    for rec in &mut records {
        rec.reports.sort_by(|a, b| {
            b.reported_at
                .cmp(&a.reported_at)
                .then_with(|| a.callsign.cmp(&b.callsign))
                .then_with(|| a.grid_square.cmp(&b.grid_square))
                .then_with(|| a.status.as_str().cmp(b.status.as_str()))
        });
    }
    let registry = SatRegistry::from_records(records);
    Ok(SatSnapshot {
        generation,
        updated_at,
        registry,
    })
}

fn read_cursor(conn: &Connection, source: &str, consumer_id: &str) -> Result<Option<SyncCursor>> {
    conn.query_row(
        "SELECT source, consumer_id, instance_id, cursor_value, updated_at
         FROM sync_cursors
         WHERE source = ?1 AND consumer_id = ?2",
        params![source, consumer_id],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        },
    )
    .optional()?
    .map(|(source, consumer_id, instance_id, cursor_value, updated_at)| {
        Ok(SyncCursor {
            source,
            consumer_id,
            instance_id,
            cursor_value,
            updated_at: parse_utc(&updated_at)?,
        })
    })
    .transpose()
}

fn write_cursor_tx(tx: &Transaction<'_>, cursor: &SyncCursor) -> Result<()> {
    tx.execute(
        "INSERT INTO sync_cursors (source, consumer_id, instance_id, cursor_value, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(source, consumer_id) DO UPDATE SET
            instance_id  = excluded.instance_id,
            cursor_value = excluded.cursor_value,
            updated_at   = excluded.updated_at",
        params![
            cursor.source,
            cursor.consumer_id,
            cursor.instance_id,
            cursor.cursor_value,
            cursor.updated_at.to_rfc3339(),
        ],
    )?;
    Ok(())
}

fn write_cursor(conn: &mut Connection, cursor: &SyncCursor) -> Result<()> {
    let tx = conn.transaction()?;
    write_cursor_tx(&tx, cursor)?;
    tx.commit()?;
    Ok(())
}

fn upsert_intel_batch(
    conn: &mut Connection,
    items: &[IntelRecord],
    cursor: Option<&SyncCursor>,
) -> Result<usize> {
    let tx = conn.transaction()?;
    let mut written = 0usize;

    for item in items {
        tx.execute(
            "INSERT INTO intel_items (
                kind, source, dedup_key, title, summary, body, url,
                urgency, published_at, ingested_at, expires_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT(source, dedup_key) DO UPDATE SET
                kind         = excluded.kind,
                title        = excluded.title,
                summary      = excluded.summary,
                body         = excluded.body,
                url          = excluded.url,
                urgency      = excluded.urgency,
                published_at = excluded.published_at,
                ingested_at  = excluded.ingested_at,
                expires_at   = excluded.expires_at",
            params![
                item.kind,
                item.source,
                item.dedup_key,
                item.title,
                item.summary,
                item.body,
                item.url,
                item.urgency,
                item.published_at.to_rfc3339(),
                item.ingested_at.to_rfc3339(),
                item.expires_at.map(|t| t.to_rfc3339()),
            ],
        )?;

        let intel_id: i64 = tx.query_row(
            "SELECT id FROM intel_items WHERE source = ?1 AND dedup_key = ?2",
            params![item.source, item.dedup_key],
            |row| row.get(0),
        )?;

        tx.execute(
            "DELETE FROM intel_sat_links WHERE intel_id = ?1",
            params![intel_id],
        )?;
        for sat_key in &item.related_sat_keys {
            tx.execute(
                "INSERT OR IGNORE INTO intel_sat_links (intel_id, sat_key) VALUES (?1, ?2)",
                params![intel_id, sat_key],
            )?;
        }
        written += 1;
    }

    if let Some(c) = cursor {
        write_cursor_tx(&tx, c)?;
    }

    tx.commit()?;
    Ok(written)
}

fn query_serious_intel(
    conn: &Connection,
    since: DateTime<Utc>,
    sat_keys: &[String],
    limit: usize,
) -> Result<Vec<IntelRecord>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let since_str = since.to_rfc3339();
    let now_str = Utc::now().to_rfc3339();
    let mut results = Vec::new();
    let mut seen_ids = std::collections::HashSet::new();

    // 1. Prioritize serious intel explicitly linked to any requested sat_key,
    // ordered globally by recency across all matched satellites.
    if !sat_keys.is_empty() {
        let placeholders = vec!["?"; sat_keys.len()].join(", ");
        let sql = format!(
            "SELECT DISTINCT i.id, i.kind, i.source, i.dedup_key, i.title, i.summary, i.body,
                    i.url, i.urgency, i.published_at, i.ingested_at, i.expires_at
             FROM intel_items i
             INNER JOIN intel_sat_links l ON l.intel_id = i.id
             WHERE i.kind = 'serious'
               AND l.sat_key IN ({placeholders})
               AND i.published_at >= ?
               AND (i.expires_at IS NULL OR i.expires_at > ?)
             ORDER BY i.published_at DESC, i.id DESC
             LIMIT ?"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut bound: Vec<rusqlite::types::Value> = sat_keys
            .iter()
            .map(|k| rusqlite::types::Value::Text(k.clone()))
            .collect();
        bound.push(rusqlite::types::Value::Text(since_str.clone()));
        bound.push(rusqlite::types::Value::Text(now_str.clone()));
        bound.push(rusqlite::types::Value::Integer(limit as i64));

        let rows = stmt.query_map(rusqlite::params_from_iter(bound), map_intel_row)?;
        for row in rows {
            let item = row??;
            if seen_ids.insert(item.id) {
                results.push(item);
                if results.len() >= limit {
                    return Ok(results);
                }
            }
        }
    }

    // 2. Fill remaining slots with recent non-expired global serious intel.
    let remaining = limit.saturating_sub(results.len());
    if remaining > 0 {
        let mut stmt = conn.prepare(
            "SELECT id, kind, source, dedup_key, title, summary, body,
                    url, urgency, published_at, ingested_at, expires_at
             FROM intel_items
             WHERE kind = 'serious'
               AND published_at >= ?1
               AND (expires_at IS NULL OR expires_at > ?2)
             ORDER BY published_at DESC, id DESC
             LIMIT ?3",
        )?;
        let rows = stmt.query_map(
            params![since_str, now_str, (limit * 2) as i64],
            map_intel_row,
        )?;
        for row in rows {
            let item = row??;
            if seen_ids.insert(item.id) {
                results.push(item);
                if results.len() >= limit {
                    break;
                }
            }
        }
    }

    Ok(results)
}

fn map_intel_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<IntelRecord>> {
    let id: i64 = row.get(0)?;
    let kind: String = row.get(1)?;
    let source: String = row.get(2)?;
    let dedup_key: String = row.get(3)?;
    let title: String = row.get(4)?;
    let summary: String = row.get(5)?;
    let body: String = row.get(6)?;
    let url: String = row.get(7)?;
    let urgency: String = row.get(8)?;
    let published_at: String = row.get(9)?;
    let ingested_at: String = row.get(10)?;
    let expires_at: Option<String> = row.get(11)?;

    Ok((|| -> Result<IntelRecord> {
        Ok(IntelRecord {
            id,
            kind,
            source,
            dedup_key,
            title,
            summary,
            body,
            url,
            urgency,
            published_at: parse_utc(&published_at)?,
            ingested_at: parse_utc(&ingested_at)?,
            expires_at: expires_at.as_deref().map(parse_utc).transpose()?,
            related_sat_keys: Vec::new(),
        })
    })())
}

fn parse_utc(s: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .map(|dt| dt.with_timezone(&Utc))
        .with_context(|| format!("invalid RFC3339 timestamp '{}'", s))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use tempfile::TempDir;

    fn sample_registry(now: DateTime<Utc>) -> SatRegistry {
        let rec = SatRecord {
            key: SatKey::parse_encoded("iss#fm"),
            primary_label: "ISS_[FM]".to_string(),
            base_name: "ISS".to_string(),
            mode_token: Some("fm".to_string()),
            mode_class: ModeClass::Voice,
            retired: false,
            consecutive_upstream_misses: 0,
            last_seen_upstream_at: Some(now),
            last_fetch_ok: true,
            last_fetch_at: Some(now),
            historical_labels: vec!["ISS-FM".to_string()],
            auto_aliases: vec!["iss".to_string()],
            manual_aliases: vec!["zarya".to_string()],
            reports: vec![AmsatReport {
                callsign: "TEST01".to_string(),
                reported_at: now,
                status: ReportStatus::Blue,
                grid_square: "PM00".to_string(),
            }],
            overlays: vec![OverlayEntry {
                source: "asrtu".to_string(),
                payload_json: r#"{"repeater":"on"}"#.to_string(),
                observed_at: now,
                expires_at: None,
            }],
        };
        SatRegistry::from_records(vec![rec])
    }

    #[tokio::test]
    async fn sqlite_commit_publishes_snapshot_and_survives_restart() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("rinko.db");
        let now = Utc.with_ymd_and_hms(2026, 11, 20, 12, 0, 0).unwrap();

        {
            let store = RinkoStore::open(&db_path).unwrap();
            let snap0 = store.current_sat_snapshot();
            assert_eq!(snap0.generation, 0);
            assert!(snap0.is_empty());

            let gen1 = store
                .commit_sat_registry(0, sample_registry(now), now)
                .await
                .unwrap();
            assert_eq!(gen1, 1);

            let snap1 = store.current_sat_snapshot();
            assert_eq!(snap1.generation, 1);
            assert_eq!(snap1.registry.records().len(), 1);
            assert_eq!(snap1.registry.records()[0].reports.len(), 1);

            // Stale expected_generation must fail and leave snapshot intact.
            let stale_err = store
                .commit_sat_registry(0, SatRegistry::new(), now)
                .await;
            assert!(stale_err.is_err());
            assert_eq!(store.current_sat_snapshot().generation, 1);
            assert_eq!(store.current_sat_snapshot().registry.records().len(), 1);

            store.shutdown().await;
        }

        // Re-open after simulated restart and verify full round-trip.
        {
            let store = RinkoStore::open(&db_path).unwrap();
            let restored = store.current_sat_snapshot();
            assert_eq!(restored.generation, 1);
            assert_eq!(restored.updated_at, Some(now));
            assert_eq!(restored.registry.records().len(), 1);
            let rec = &restored.registry.records()[0];
            assert_eq!(rec.key.encode(), "iss#fm");
            assert_eq!(rec.manual_aliases, vec!["zarya"]);
            assert_eq!(rec.historical_labels, vec!["ISS-FM"]);
            assert_eq!(rec.reports.len(), 1);
            assert_eq!(rec.reports[0].callsign, "TEST01");
            assert_eq!(rec.overlays.len(), 1);
            store.shutdown().await;
        }
    }

    #[tokio::test]
    async fn report_change_time_tracks_contents_across_restarts() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("rinko.db");
        let now = Utc.with_ymd_and_hms(2026, 11, 20, 12, 0, 0).unwrap();
        let mut records = sample_registry(now).records().to_vec();
        records[0].reports.push(AmsatReport {
            callsign: "W1AW".into(),
            reported_at: now - chrono::TimeDelta::hours(1),
            status: ReportStatus::Yellow,
            grid_square: "FN31".into(),
        });

        let store = RinkoStore::open(&db_path).unwrap();
        store
            .commit_sat_registry(0, SatRegistry::from_records(records.clone()), now)
            .await
            .unwrap();
        store.shutdown().await;

        let store = RinkoStore::open(&db_path).unwrap();
        let conn = Connection::open(&db_path).unwrap();
        let reports_changed_at = || {
            let value: String = conn
                .query_row(
                    "SELECT value FROM meta WHERE key = 'sat_reports_changed_at'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            parse_utc(&value).unwrap()
        };
        assert_eq!(reports_changed_at(), now);

        let synced_at = now + chrono::TimeDelta::minutes(10);
        records[0].last_fetch_at = Some(synced_at);
        records[0].last_fetch_ok = false;
        records[0].reports.reverse();
        store
            .commit_sat_registry(1, SatRegistry::from_records(records.clone()), synced_at)
            .await
            .unwrap();
        assert_eq!(store.current_sat_snapshot().updated_at, Some(synced_at));
        assert_eq!(reports_changed_at(), now);

        let corrected_at = synced_at + chrono::TimeDelta::minutes(10);
        records[0].reports[0].grid_square = "FN32".into();
        store
            .commit_sat_registry(2, SatRegistry::from_records(records), corrected_at)
            .await
            .unwrap();
        assert_eq!(reports_changed_at(), corrected_at);

        let pruned_at = corrected_at + chrono::TimeDelta::hours(48);
        assert!(
            store
                .commit_sat_registry(2, SatRegistry::new(), pruned_at)
                .await
                .is_err()
        );
        assert_eq!(reports_changed_at(), corrected_at);
        store
            .commit_sat_registry(3, SatRegistry::new(), pruned_at)
            .await
            .unwrap();
        assert_eq!(reports_changed_at(), pruned_at);
        store.shutdown().await;
    }

    #[tokio::test]
    async fn intel_and_cursor_commit_atomically_and_filter_internal() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("rinko.db");
        let now = Utc.with_ymd_and_hms(2026, 11, 20, 12, 0, 0).unwrap();

        let store = RinkoStore::open(&db_path).unwrap();
        let items = vec![
            IntelRecord {
                id: 0,
                kind: "serious".into(),
                source: "x".into(),
                dedup_key: "tweet-1".into(),
                title: "ARISS SSTV".into(),
                summary: "ISS SSTV active this weekend".into(),
                body: "Full text".into(),
                url: "https://x.com/ARISS_Intl/status/1".into(),
                urgency: "high".into(),
                published_at: now,
                ingested_at: now,
                expires_at: None,
                related_sat_keys: vec!["iss#fm".into()],
            },
            IntelRecord {
                id: 0,
                kind: "internal".into(),
                source: "sat".into(),
                dedup_key: "err-1".into(),
                title: "Internal scrape warn".into(),
                summary: "Should never appear in user ticker".into(),
                body: "".into(),
                url: "".into(),
                urgency: "low".into(),
                published_at: now,
                ingested_at: now,
                expires_at: None,
                related_sat_keys: vec!["iss#fm".into()],
            },
        ];

        let cursor = SyncCursor {
            source: "x_posts".into(),
            consumer_id: "backend-intel".into(),
            instance_id: "inst-1".into(),
            cursor_value: "tweet-1".into(),
            updated_at: now,
        };

        let written = store
            .upsert_intel_batch(items, Some(cursor.clone()))
            .await
            .unwrap();
        assert_eq!(written, 2);

        let got_cursor = store
            .get_cursor("x_posts", "backend-intel")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got_cursor.cursor_value, "tweet-1");

        let serious = store
            .query_serious_intel(
                now - chrono::Duration::hours(24),
                vec!["iss#fm".into()],
                5,
            )
            .await
            .unwrap();
        assert_eq!(serious.len(), 1);
        assert_eq!(serious[0].dedup_key, "tweet-1");

        store.shutdown().await;
    }
}
