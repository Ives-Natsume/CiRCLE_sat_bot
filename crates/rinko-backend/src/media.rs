use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, Notify};

use crate::store::RinkoStore;

pub const MAX_MEDIA_BYTES: usize = 2 * 1024 * 1024; // 2 MiB default budget
const DEFAULT_TTL_SECS: u64 = 3600;
const DEFAULT_MAX_FILES: usize = 512;
const DEFAULT_MAX_TOTAL_BYTES: u64 = 256 * 1024 * 1024;
const RECENT_LEASE_SECS: u64 = 180;

#[derive(Debug, Clone)]
pub struct StoredAsset {
    pub asset_id: String,
    pub mime_type: String,
    pub byte_size: u64,
    pub public_url: Option<String>,
    pub expires_at: DateTime<Utc>,
}

/// Content-addressed PNG cache backed by atomic writes, singleflight
/// deduplication, and bounded TTL/high-watermark eviction.
pub struct MediaStore {
    cache_dir: PathBuf,
    public_base_url: Option<String>,
    ttl: Duration,
    max_files: usize,
    max_total_bytes: u64,
    inflight: Mutex<HashMap<String, Arc<Notify>>>,
    leases: Mutex<HashMap<String, SystemTime>>,
}

impl MediaStore {
    pub fn new(cache_dir: PathBuf, public_base_url: Option<String>) -> Result<Self> {
        std::fs::create_dir_all(&cache_dir).with_context(|| {
            format!(
                "failed to create media cache directory '{}'",
                cache_dir.display()
            )
        })?;
        Ok(Self {
            cache_dir,
            public_base_url: public_base_url.map(|u| u.trim_end_matches('/').to_string()),
            ttl: Duration::from_secs(DEFAULT_TTL_SECS),
            max_files: DEFAULT_MAX_FILES,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
            inflight: Mutex::new(HashMap::new()),
            leases: Mutex::new(HashMap::new()),
        })
    }

    pub fn cache_dir(&self) -> &Path {
        &self.cache_dir
    }

    /// Atomically store PNG bytes under their SHA-256 content digest and return
    /// a `StoredAsset` metadata handle with an active lease window.
    pub async fn put_png(&self, bytes: &[u8]) -> Result<StoredAsset> {
        if bytes.is_empty() {
            bail!("cannot store empty PNG asset");
        }
        if bytes.len() > MAX_MEDIA_BYTES {
            bail!(
                "PNG asset exceeds budget ({} > {} bytes)",
                bytes.len(),
                MAX_MEDIA_BYTES
            );
        }

        let asset_id = sha256_hex(bytes);
        let final_path = self.asset_path(&asset_id);

        if !final_path.exists() {
            let tmp_name = format!(".{}.{}.tmp", asset_id, uuid::Uuid::now_v7());
            let tmp_path = self.cache_dir.join(tmp_name);
            tokio::fs::write(&tmp_path, bytes)
                .await
                .with_context(|| format!("failed to write temp asset '{}'", tmp_path.display()))?;
            tokio::fs::rename(&tmp_path, &final_path)
                .await
                .with_context(|| {
                    format!(
                        "failed to atomically publish asset '{}'",
                        final_path.display()
                    )
                })?;
        }

        self.touch_lease(&asset_id).await;
        Ok(self.describe_asset(&asset_id, bytes.len() as u64))
    }

    /// Execute `render_fn` with singleflight coalescing keyed by `render_key`.
    pub async fn get_or_render<F>(&self, render_key: &str, render_fn: F) -> Result<StoredAsset>
    where
        F: FnOnce() -> Result<Vec<u8>> + Send + 'static,
    {
        loop {
            let wait_notify = {
                let mut inflight = self.inflight.lock().await;
                if let Some(existing) = inflight.get(render_key) {
                    Some(Arc::clone(existing))
                } else {
                    inflight.insert(render_key.to_string(), Arc::new(Notify::new()));
                    None
                }
            };

            if let Some(notify) = wait_notify {
                notify.notified().await;
                // Retry or re-check once leader finishes; for simplicity fall through
                // to run/check again if leader failed.
                continue;
            }

            let res = tokio::task::spawn_blocking(render_fn)
                .await
                .context("render worker panicked")?;

            let stored = match res {
                Ok(png_bytes) => self.put_png(&png_bytes).await,
                Err(e) => Err(e),
            };

            let notify = {
                let mut inflight = self.inflight.lock().await;
                inflight.remove(render_key)
            };
            if let Some(n) = notify {
                n.notify_waiters();
            }

            return stored;
        }
    }

    /// Read PNG bytes by validated lowercase 64-char SHA-256 `asset_id`.
    pub async fn get_png(&self, asset_id: &str) -> Result<Option<Vec<u8>>> {
        if !is_valid_sha256_hex(asset_id) {
            return Ok(None);
        }
        let path = self.asset_path(asset_id);
        match tokio::fs::read(&path).await {
            Ok(bytes) => {
                if bytes.len() > MAX_MEDIA_BYTES {
                    bail!("stored asset exceeds MAX_MEDIA_BYTES");
                }
                self.touch_lease(asset_id).await;
                Ok(Some(bytes))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("failed to read asset '{}'", path.display())),
        }
    }

    /// Evict expired or over-watermark PNG files while preserving active leases.
    pub async fn cleanup(&self) -> Result<usize> {
        let now = SystemTime::now();
        let active_leases: HashMap<String, SystemTime> = {
            let mut guard = self.leases.lock().await;
            guard.retain(|_, exp| *exp > now);
            guard.clone()
        };

        let mut dir = tokio::fs::read_dir(&self.cache_dir).await?;
        let mut entries: Vec<(String, PathBuf, u64, SystemTime)> = Vec::new();
        while let Some(entry) = dir.next_entry().await? {
            let name = entry.file_name().to_string_lossy().to_string();
            let Some(stem) = name.strip_suffix(".png") else {
                continue;
            };
            if !is_valid_sha256_hex(stem) {
                continue;
            }
            if let Ok(meta) = entry.metadata().await {
                let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                entries.push((stem.to_string(), entry.path(), meta.len(), modified));
            }
        }

        // Oldest first
        entries.sort_by_key(|(_, _, _, mtime)| *mtime);

        let mut total_bytes: u64 = entries.iter().map(|(_, _, sz, _)| *sz).sum();
        let mut remaining_files = entries.len();
        let mut deleted = 0usize;

        for (asset_id, path, size, mtime) in entries {
            if active_leases.contains_key(&asset_id) {
                continue;
            }
            let expired = now
                .duration_since(mtime)
                .map(|age| age > self.ttl)
                .unwrap_or(false);
            let over_watermark =
                remaining_files > self.max_files || total_bytes > self.max_total_bytes;

            if (expired || over_watermark) && tokio::fs::remove_file(&path).await.is_ok() {
                deleted += 1;
                remaining_files = remaining_files.saturating_sub(1);
                total_bytes = total_bytes.saturating_sub(size);
            }
        }

        Ok(deleted)
    }

    fn describe_asset(&self, asset_id: &str, byte_size: u64) -> StoredAsset {
        let public_url = self
            .public_base_url
            .as_ref()
            .map(|base| format!("{}/{}.png", base, asset_id));
        let expires_at = Utc::now() + chrono::Duration::seconds(self.ttl.as_secs() as i64);
        StoredAsset {
            asset_id: asset_id.to_string(),
            mime_type: "image/png".to_string(),
            byte_size,
            public_url,
            expires_at,
        }
    }

    async fn touch_lease(&self, asset_id: &str) {
        let mut guard = self.leases.lock().await;
        guard.insert(
            asset_id.to_string(),
            SystemTime::now() + Duration::from_secs(RECENT_LEASE_SECS),
        );
    }

    fn asset_path(&self, asset_id: &str) -> PathBuf {
        self.cache_dir.join(format!("{}.png", asset_id))
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

pub fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[derive(Clone)]
pub struct MediaHttpState {
    pub media: Arc<MediaStore>,
    pub store: Arc<RinkoStore>,
}

/// Optional loopback HTTP router serving `/media/{sha256}.png`, `/healthz`, `/readyz`.
pub fn build_media_http_router(state: MediaHttpState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/media/{filename}", get(serve_media))
        .with_state(state)
}

async fn healthz() -> impl IntoResponse {
    (StatusCode::OK, Json(json!({ "alive": true })))
}

async fn readyz(State(state): State<MediaHttpState>) -> impl IntoResponse {
    let snap = state.store.current_sat_snapshot();
    let ready = !snap.is_empty();
    let code = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (
        code,
        Json(json!({
            "ready": ready,
            "sat_generation": snap.generation,
            "active_satellites": snap.registry.active().len(),
        })),
    )
}

async fn serve_media(
    State(state): State<MediaHttpState>,
    AxumPath(filename): AxumPath<String>,
) -> Response {
    let Some(asset_id) = filename.strip_suffix(".png") else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !is_valid_sha256_hex(asset_id) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    match state.media.get_png(asset_id).await {
        Ok(Some(bytes)) => {
            let mut resp = (StatusCode::OK, bytes).into_response();
            resp.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("image/png"),
            );
            resp.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=300, immutable"),
            );
            resp
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => {
            tracing::error!("Failed to serve media asset {}: {}", asset_id, e);
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[tokio::test]
    async fn put_get_and_validate_sha256_media() {
        let dir = TempDir::new().unwrap();
        let store = MediaStore::new(
            dir.path().to_path_buf(),
            Some("https://media.example.com/media/".into()),
        )
        .unwrap();

        let fake_png = b"\x89PNG\r\n\x1a\nhello-rinko";
        let asset = store.put_png(fake_png).await.unwrap();
        assert!(is_valid_sha256_hex(&asset.asset_id));
        assert_eq!(asset.byte_size, fake_png.len() as u64);
        assert_eq!(
            asset.public_url.as_deref(),
            Some(format!("https://media.example.com/media/{}.png", asset.asset_id).as_str())
        );

        let loaded = store.get_png(&asset.asset_id).await.unwrap().unwrap();
        assert_eq!(loaded, fake_png);

        // Path traversal / invalid hex rejected cleanly
        assert!(store.get_png("../etc/passwd").await.unwrap().is_none());
    }
}
