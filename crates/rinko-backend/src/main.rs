use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context, Result};
use rinko_backend::commands::CommandRegistry;
use rinko_backend::config::BackendFileConfig;
use rinko_backend::grpc::BackendGrpcService;
use rinko_backend::media::{MediaHttpState, MediaStore, build_media_http_router};
use rinko_backend::render::DashboardRenderer;
use rinko_backend::scheduler::AmsatScheduler;
use rinko_backend::store::RinkoStore;
use rinko_proto::v1::rinko_backend_server::RinkoBackendServer;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tonic::transport::Server;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<()> {
    let file_cfg = BackendFileConfig::load("config/rinko.toml")?;

    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| {
            EnvFilter::new(format!("{},usvg::text=error", file_cfg.logging.level))
        }))
        .init();

    let cfg = &file_cfg.backend;
    tracing::info!(
        "Starting rinko-backend V2 (db={}, grpc={})",
        cfg.db_path().display(),
        cfg.grpc_listen_addr()
    );

    let store = Arc::new(RinkoStore::open(&cfg.db_path())?);
    let media = Arc::new(MediaStore::new(
        cfg.cache_dir.clone(),
        cfg.media_http.public_base_url.clone(),
    )?);
    let renderer = Arc::new(
        DashboardRenderer::from_assets_dir(&cfg.assets_dir)
            .with_history_hours(cfg.amsat.report_retention_hours),
    );
    let commands = Arc::new(
        CommandRegistry::new(
            Arc::clone(&store),
            Arc::clone(&renderer),
            Arc::clone(&media),
        )
        .with_refresh_interval(cfg.amsat.refresh_interval_secs),
    );

    let cancel = CancellationToken::new();
    let cancel_on_signal = cancel.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        tracing::info!("Shutdown signal received");
        cancel_on_signal.cancel();
    });

    // Spawn AMSAT single-flight refresh & media cleanup scheduler.
    let scheduler = Arc::new(AmsatScheduler::new(
        Arc::clone(&store),
        Arc::clone(&media),
        cfg.amsat.clone(),
        cfg.satellites_toml_path(),
    ));
    scheduler.spawn(cancel.clone());

    // Optional loopback HTTP server for /media/{sha256}.png, /healthz, /readyz.
    if cfg.media_http.enabled {
        let http_addr: SocketAddr = format!("{}:{}", cfg.media_http.host, cfg.media_http.port)
            .parse()
            .context("invalid backend.media_http listen address")?;
        let router = build_media_http_router(MediaHttpState {
            media: Arc::clone(&media),
            store: Arc::clone(&store),
        });
        let listener = TcpListener::bind(http_addr).await?;
        tracing::info!(
            "Built-in media HTTP server listening on http://{}",
            http_addr
        );
        let http_cancel = cancel.clone();
        tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, router)
                .with_graceful_shutdown(async move { http_cancel.cancelled().await })
                .await
            {
                tracing::error!("Media HTTP server error: {}", e);
            }
        });
    }

    let grpc_addr: SocketAddr = cfg
        .grpc_listen_addr()
        .parse()
        .context("invalid backend.grpc listen address")?;
    let grpc_service = BackendGrpcService::new(
        Arc::clone(&store),
        Arc::clone(&commands),
        Arc::clone(&media),
    );
    tracing::info!("gRPC server listening on {}", grpc_addr);

    let grpc_cancel = cancel.clone();
    Server::builder()
        .add_service(RinkoBackendServer::new(grpc_service))
        .serve_with_shutdown(grpc_addr, async move { grpc_cancel.cancelled().await })
        .await
        .context("gRPC server failed")?;

    if let Ok(owned_store) = Arc::try_unwrap(store) {
        owned_store.shutdown().await;
    }
    tracing::info!("rinko-backend stopped cleanly.");
    Ok(())
}
