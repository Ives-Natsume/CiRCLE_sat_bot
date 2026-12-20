use anyhow::{Context, Result};
use rusqlite::Connection;

pub const LATEST_SCHEMA_VERSION: u32 = 1;

const MIGRATION_V1: &str = r#"
CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

INSERT OR IGNORE INTO meta (key, value) VALUES ('sat_generation', '0');

CREATE TABLE IF NOT EXISTS satellites (
    sat_key                     TEXT PRIMARY KEY,
    primary_label               TEXT NOT NULL,
    base_name                   TEXT NOT NULL,
    mode_token                  TEXT,
    mode_class                  TEXT NOT NULL,
    retired                     INTEGER NOT NULL DEFAULT 0,
    consecutive_upstream_misses INTEGER NOT NULL DEFAULT 0,
    last_seen_upstream_at       TEXT,
    last_fetch_ok               INTEGER NOT NULL DEFAULT 0,
    last_fetch_at               TEXT,
    updated_at                  TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS satellite_labels (
    sat_key TEXT NOT NULL REFERENCES satellites(sat_key) ON DELETE CASCADE,
    kind    TEXT NOT NULL CHECK (kind IN ('history', 'auto', 'manual')),
    label   TEXT NOT NULL,
    UNIQUE(sat_key, kind, label)
);

CREATE INDEX IF NOT EXISTS idx_satellite_labels_label
    ON satellite_labels(label);

CREATE TABLE IF NOT EXISTS satellite_reports (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    sat_key     TEXT NOT NULL REFERENCES satellites(sat_key) ON DELETE CASCADE,
    bucket_hour TEXT NOT NULL,
    callsign    TEXT NOT NULL,
    reported_at TEXT NOT NULL,
    status      TEXT NOT NULL,
    grid_square TEXT NOT NULL,
    UNIQUE(sat_key, callsign, reported_at, status)
);

CREATE INDEX IF NOT EXISTS idx_satellite_reports_sat_time
    ON satellite_reports(sat_key, reported_at DESC);

CREATE INDEX IF NOT EXISTS idx_satellite_reports_time
    ON satellite_reports(reported_at);

CREATE TABLE IF NOT EXISTS satellite_overlays (
    sat_key      TEXT NOT NULL REFERENCES satellites(sat_key) ON DELETE CASCADE,
    source       TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    observed_at  TEXT NOT NULL,
    expires_at   TEXT,
    PRIMARY KEY(sat_key, source)
);

CREATE TABLE IF NOT EXISTS intel_items (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    kind         TEXT NOT NULL CHECK (kind IN ('serious', 'internal')),
    source       TEXT NOT NULL,
    dedup_key    TEXT NOT NULL,
    title        TEXT NOT NULL,
    summary      TEXT NOT NULL,
    body         TEXT NOT NULL,
    url          TEXT NOT NULL DEFAULT '',
    urgency      TEXT NOT NULL DEFAULT 'normal',
    published_at TEXT NOT NULL,
    ingested_at  TEXT NOT NULL,
    expires_at   TEXT,
    UNIQUE(source, dedup_key)
);

CREATE INDEX IF NOT EXISTS idx_intel_items_kind_pub
    ON intel_items(kind, published_at DESC);

CREATE TABLE IF NOT EXISTS intel_sat_links (
    intel_id INTEGER NOT NULL REFERENCES intel_items(id) ON DELETE CASCADE,
    sat_key  TEXT NOT NULL,
    PRIMARY KEY(intel_id, sat_key)
);

CREATE INDEX IF NOT EXISTS idx_intel_sat_links_sat
    ON intel_sat_links(sat_key, intel_id DESC);

CREATE TABLE IF NOT EXISTS sync_cursors (
    source       TEXT NOT NULL,
    consumer_id  TEXT NOT NULL,
    instance_id  TEXT NOT NULL DEFAULT '',
    cursor_value TEXT NOT NULL,
    updated_at   TEXT NOT NULL,
    PRIMARY KEY(source, consumer_id)
);
"#;

/// Run all pending SQLite migrations inside explicit transactions.
pub fn run_migrations(conn: &mut Connection) -> Result<()> {
    let current_version: u32 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .context("failed to read PRAGMA user_version")?;

    if current_version > LATEST_SCHEMA_VERSION {
        anyhow::bail!(
            "database schema version {} is newer than supported version {}",
            current_version,
            LATEST_SCHEMA_VERSION
        );
    }

    if current_version < 1 {
        let tx = conn
            .transaction()
            .context("failed to begin migration v1 transaction")?;
        tx.execute_batch(MIGRATION_V1)
            .context("failed to apply migration v1")?;
        tx.pragma_update(None, "user_version", 1u32)
            .context("failed to update user_version to 1")?;
        tx.commit().context("failed to commit migration v1")?;
    }

    Ok(())
}
