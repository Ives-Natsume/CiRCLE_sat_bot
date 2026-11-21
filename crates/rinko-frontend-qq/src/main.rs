use anyhow::{Context, Result};
use rinko_frontend_qq::config::FileConfig;
use rinko_frontend_qq::inbox::Inbox;
use rinko_frontend_qq::qq_api::QqApi;
use rinko_frontend_qq::{webhook, worker::Worker};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<()> {
    let config = FileConfig::load("config/rinko.toml")?;
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::new(format!(
            "warn,rinko_frontend_qq={}",
            config.logging.level
        )))
        .init();
    let qq_config = config.frontends.qq;
    std::fs::create_dir_all(&qq_config.state_dir).context("creating QQ state directory")?;
    let inbox = Inbox::open(
        qq_config.state_dir.join("qq-inbox.sqlite3"),
        qq_config.inbox_capacity,
    )?;
    let router = webhook::router(&qq_config, inbox.clone())?;
    let qq_api = QqApi::new(&qq_config)?;
    let mut worker = Worker::new(qq_config.clone(), inbox, qq_api)?;

    let listener = TcpListener::bind(qq_config.listen_addr())
        .await
        .context("binding QQ webhook listener")?;
    tracing::info!(addr = %listener.local_addr()?, frontend_id = %qq_config.frontend_id, "QQ webhook listening");

    let stopped = CancellationToken::new();
    let worker_stop = stopped.clone();
    let worker_task = tokio::spawn(async move { worker.run(worker_stop).await });
    let stop_signal = stopped.clone();
    let server = axum::serve(listener, router).with_graceful_shutdown(async move {
        shutdown_signal().await;
        stop_signal.cancel();
    });

    let result = server.await;
    stopped.cancel();
    worker_task.await.context("QQ worker task failed")?;
    result.context("QQ webhook server failed")
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut terminate) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => (),
                _ = terminate.recv() => (),
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}
