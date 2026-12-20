use std::sync::Arc;

use rinko_proto::v1::rinko_backend_server::RinkoBackend;
use rinko_proto::v1::{
    CommandManifest, EventReply, GetMediaRequest, GetMediaResponse, HealthRequest, HealthResponse,
    IncomingEvent, ManifestRequest,
};
use tonic::{Request, Response, Status};

use crate::commands::CommandRegistry;
use crate::media::{MediaStore, is_valid_sha256_hex};
use crate::store::RinkoStore;

pub struct BackendGrpcService {
    store: Arc<RinkoStore>,
    commands: Arc<CommandRegistry>,
    media: Arc<MediaStore>,
}

impl BackendGrpcService {
    pub fn new(
        store: Arc<RinkoStore>,
        commands: Arc<CommandRegistry>,
        media: Arc<MediaStore>,
    ) -> Self {
        Self {
            store,
            commands,
            media,
        }
    }
}

#[tonic::async_trait]
impl RinkoBackend for BackendGrpcService {
    async fn handle_event(
        &self,
        request: Request<IncomingEvent>,
    ) -> Result<Response<EventReply>, Status> {
        let ev = request.into_inner();
        tracing::info!(
            idempotency_key = %ev.idempotency_key,
            platform = ev.platform,
            bot_id = %ev.bot_id,
            "Handling incoming event"
        );
        let reply = self.commands.handle_text(&ev.text).await;
        Ok(Response::new(reply))
    }

    async fn get_command_manifest(
        &self,
        _request: Request<ManifestRequest>,
    ) -> Result<Response<CommandManifest>, Status> {
        Ok(Response::new(self.commands.manifest()))
    }

    async fn get_media(
        &self,
        request: Request<GetMediaRequest>,
    ) -> Result<Response<GetMediaResponse>, Status> {
        let asset_id = request.into_inner().asset_id;
        if !is_valid_sha256_hex(&asset_id) {
            return Err(Status::invalid_argument(
                "asset_id must be a 64-char lowercase SHA-256 hex string",
            ));
        }
        match self.media.get_png(&asset_id).await {
            Ok(Some(data)) => Ok(Response::new(GetMediaResponse {
                asset_id,
                mime_type: "image/png".to_string(),
                data,
            })),
            Ok(None) => Err(Status::not_found("media asset not found")),
            Err(e) => Err(Status::internal(format!("failed to load media: {}", e))),
        }
    }

    async fn check_health(
        &self,
        _request: Request<HealthRequest>,
    ) -> Result<Response<HealthResponse>, Status> {
        let snap = self.store.current_sat_snapshot();
        let ready = !snap.is_empty();
        Ok(Response::new(HealthResponse {
            alive: true,
            ready,
            sat_generation: snap.generation,
            message: if ready {
                self.commands
                    .stale_notice(snap.updated_at, chrono::Utc::now())
                    .unwrap_or_else(|| "ready".to_string())
            } else {
                "initializing".to_string()
            },
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use rinko_amsat::{AmsatReport, ModeClass, ReportStatus, SatKey, SatRecord, SatRegistry};
    use rinko_proto::v1::rinko_backend_client::RinkoBackendClient;
    use rinko_proto::v1::rinko_backend_server::RinkoBackendServer;
    use rinko_proto::v1::{ChatScope, Platform, reply_block};
    use std::path::Path;
    use tempfile::TempDir;
    use tokio::net::TcpListener;
    use tokio_stream::wrappers::TcpListenerStream;
    use tonic::transport::Server;

    use crate::render::DashboardRenderer;

    #[tokio::test]
    async fn grpc_handle_event_and_get_media_round_trip() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(RinkoStore::open(&dir.path().join("rinko.db")).unwrap());
        let now = Utc::now() - chrono::Duration::hours(2);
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
        let commands = Arc::new(CommandRegistry::new(
            Arc::clone(&store),
            renderer,
            Arc::clone(&media),
        ));
        let svc = BackendGrpcService::new(Arc::clone(&store), commands, media);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let incoming = TcpListenerStream::new(listener);

        let server_handle = tokio::spawn(async move {
            Server::builder()
                .add_service(RinkoBackendServer::new(svc))
                .serve_with_incoming(incoming)
                .await
                .unwrap();
        });

        let mut client = RinkoBackendClient::connect(format!("http://{}", addr))
            .await
            .unwrap();

        let health = client
            .check_health(HealthRequest {})
            .await
            .unwrap()
            .into_inner();
        assert!(health.alive && health.ready);
        assert!(health.message.contains("Stale AMSAT cache"));
        assert_eq!(health.sat_generation, 1);

        let manifest = client
            .get_command_manifest(ManifestRequest {
                platform: Platform::QqOfficial as i32,
            })
            .await
            .unwrap()
            .into_inner();
        assert_eq!(manifest.commands.len(), 2);

        let reply = client
            .handle_event(IncomingEvent {
                idempotency_key: "qq_official:bot1:env1".into(),
                platform: Platform::QqOfficial as i32,
                bot_id: "bot1".into(),
                chat_scope: ChatScope::Group as i32,
                chat_id: "grp1".into(),
                sender_id: "u1".into(),
                text: "/q ISS".into(),
                received_at_unix_ms: now.timestamp_millis(),
                supports_public_media_url: false,
                supports_inline_media_fetch: true,
            })
            .await
            .unwrap()
            .into_inner();
        assert!(reply.success);
        let img = match reply.blocks[0].kind.as_ref().unwrap() {
            reply_block::Kind::Image(img) => img,
            _ => panic!("expected image block"),
        };
        let asset_id = img.media.as_ref().unwrap().asset_id.clone();
        assert!(img.fallback_text.contains(&health.message));

        let media_resp = client
            .get_media(GetMediaRequest { asset_id })
            .await
            .unwrap()
            .into_inner();
        assert_eq!(media_resp.mime_type, "image/png");
        assert_eq!(&media_resp.data[..8], b"\x89PNG\r\n\x1a\n");

        server_handle.abort();
    }
}
