use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{post, put};
use axum::{Json, Router};
use chrono::Utc;
use ed25519_dalek::{Signature, Signer, SigningKey};
use reqwest::Client;
use rinko_frontend_qq::config::{AckMode, MediaUploadMode, QqConfig};
use rinko_frontend_qq::inbox::Inbox;
use rinko_frontend_qq::qq_api::QqApi;
use rinko_frontend_qq::{webhook, worker::Worker};
use rinko_proto::v1::reply_block::Kind;
use rinko_proto::v1::rinko_backend_server::{RinkoBackend, RinkoBackendServer};
use rinko_proto::v1::{
    CommandManifest, EventReply, GetMediaRequest, GetMediaResponse, HealthRequest, HealthResponse,
    ImageBlock, IncomingEvent, ManifestRequest, MediaRef, ReplyBlock, TextBlock,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::task::{JoinHandle, JoinSet};
use tokio_stream::wrappers::TcpListenerStream;
use tonic::{Request, Status};

const SECRET: &str = "mock-qq-client-secret";
const IMAGE: &[u8] = b"PNG bytes from the mock backend";

struct RunningServer {
    origin: String,
    task: JoinHandle<()>,
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn http_server(router: Router) -> RunningServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    RunningServer { origin, task }
}

#[derive(Clone, Copy)]
enum UploadBehavior {
    Succeed,
    Reject,
}

struct QqMock {
    tokens: AtomicUsize,
    token_ttl: u64,
    uploads: Mutex<Vec<Value>>,
    messages: Mutex<Vec<Value>>,
    chunks: Mutex<Vec<Vec<u8>>>,
    completed: Mutex<Vec<Value>>,
    upload: UploadBehavior,
    first_send_429: bool,
    expired: bool,
    origin: String,
}

async fn qq_mock(
    upload: UploadBehavior,
    token_ttl: u64,
    first_send_429: bool,
    expired: bool,
) -> (RunningServer, Arc<QqMock>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let mock = Arc::new(QqMock {
        tokens: AtomicUsize::new(0),
        token_ttl,
        uploads: Mutex::new(Vec::new()),
        messages: Mutex::new(Vec::new()),
        chunks: Mutex::new(Vec::new()),
        completed: Mutex::new(Vec::new()),
        upload,
        first_send_429,
        expired,
        origin: origin.clone(),
    });
    let routes = Router::new()
        .route("/token", post(token))
        .route("/v2/groups/group/messages", post(message))
        .route("/v2/groups/group/files", post(upload_file))
        .route("/v2/users/user/messages", post(message))
        .route("/v2/users/user/files", post(upload_file))
        .route("/v2/groups/group/upload_prepare", post(prepare))
        .route("/v2/groups/group/upload_part_finish", post(part_finish))
        .route("/object/{index}", put(chunk))
        .with_state(mock.clone());
    let task = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    (RunningServer { origin, task }, mock)
}

async fn token(State(mock): State<Arc<QqMock>>, Json(body): Json<Value>) -> Json<Value> {
    assert_eq!(body, json!({"appId":"bot","clientSecret":SECRET}));
    let number = mock.tokens.fetch_add(1, Ordering::SeqCst) + 1;
    tokio::time::sleep(Duration::from_millis(25)).await;
    Json(json!({"access_token":format!("token-{number}"),"expires_in":mock.token_ttl.to_string()}))
}

fn assert_token(headers: &HeaderMap) {
    assert!(
        headers["authorization"]
            .to_str()
            .unwrap()
            .starts_with("QQBot token-")
    );
}

async fn message(
    State(mock): State<Arc<QqMock>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    assert_token(&headers);
    let mut messages = mock.messages.lock().unwrap();
    messages.push(body);
    if mock.first_send_429 && messages.len() == 1 {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [("retry-after", "0")],
            Json(json!({"code":22009})),
        )
            .into_response();
    }
    if mock.expired {
        return (StatusCode::BAD_REQUEST, Json(json!({"code":304103}))).into_response();
    }
    Json(json!({"id":"sent"})).into_response()
}

async fn upload_file(
    State(mock): State<Arc<QqMock>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    assert_token(&headers);
    assert_eq!(body["srv_send_msg"], false);
    mock.uploads.lock().unwrap().push(body);
    match mock.upload {
        UploadBehavior::Succeed => Json(json!({"file_info":"qq-media","ttl":60})).into_response(),
        UploadBehavior::Reject => {
            (StatusCode::BAD_GATEWAY, Json(json!({"code":850026}))).into_response()
        }
    }
}

async fn prepare(
    State(mock): State<Arc<QqMock>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    assert_token(&headers);
    assert_eq!(body["file_name"], "status.png");
    assert_eq!(body["file_size"], IMAGE.len().to_string());
    assert_eq!(body["md5"].as_str().unwrap().len(), 32);
    assert_eq!(body["sha1"].as_str().unwrap().len(), 40);
    assert_eq!(body["md5"], body["md5_10m"]);
    let parts: Vec<_> = IMAGE
        .chunks(16)
        .enumerate()
        .map(|(i, _)| {
            json!({
                "index":i, "presigned_url":format!("{}/object/{i}?signature=mock", mock.origin),
            })
        })
        .collect();
    Json(json!({"upload_id":"upload-1","block_size":"16","parts":parts}))
}

async fn chunk(State(mock): State<Arc<QqMock>>, headers: HeaderMap, body: Bytes) -> StatusCode {
    assert!(!headers.contains_key("authorization"));
    mock.chunks.lock().unwrap().push(body.to_vec());
    StatusCode::OK
}

async fn part_finish(
    State(mock): State<Arc<QqMock>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> StatusCode {
    assert_token(&headers);
    assert_eq!(body["upload_id"], "upload-1");
    assert_eq!(body["md5"].as_str().unwrap().len(), 32);
    mock.completed.lock().unwrap().push(body);
    StatusCode::NO_CONTENT
}

#[derive(Clone)]
struct BackendMock {
    events: Arc<Mutex<Vec<IncomingEvent>>>,
    gets: Arc<AtomicUsize>,
    blocks: Vec<ReplyBlock>,
    media_missing: bool,
}

#[tonic::async_trait]
impl RinkoBackend for BackendMock {
    async fn handle_event(
        &self,
        request: Request<IncomingEvent>,
    ) -> Result<tonic::Response<EventReply>, Status> {
        assert_eq!(
            request.metadata().get("x-rinko-frontend-id").unwrap(),
            "qq-primary"
        );
        self.events.lock().unwrap().push(request.into_inner());
        Ok(tonic::Response::new(EventReply {
            reply_id: "reply".into(),
            success: true,
            blocks: self.blocks.clone(),
        }))
    }

    async fn get_command_manifest(
        &self,
        _: Request<ManifestRequest>,
    ) -> Result<tonic::Response<CommandManifest>, Status> {
        Ok(tonic::Response::new(CommandManifest::default()))
    }

    async fn get_media(
        &self,
        request: Request<GetMediaRequest>,
    ) -> Result<tonic::Response<GetMediaResponse>, Status> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        if self.media_missing {
            return Err(Status::not_found("mock asset absent"));
        }
        assert_eq!(request.get_ref().asset_id, asset_id());
        Ok(tonic::Response::new(GetMediaResponse {
            asset_id: asset_id(),
            mime_type: "image/png".into(),
            data: IMAGE.to_vec(),
        }))
    }

    async fn check_health(
        &self,
        _: Request<HealthRequest>,
    ) -> Result<tonic::Response<HealthResponse>, Status> {
        Ok(tonic::Response::new(HealthResponse {
            alive: true,
            ready: true,
            ..HealthResponse::default()
        }))
    }
}

async fn backend_mock(
    blocks: Vec<ReplyBlock>,
    media_missing: bool,
) -> (RunningServer, BackendMock) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let mock = BackendMock {
        events: Arc::default(),
        gets: Arc::default(),
        blocks,
        media_missing,
    };
    let service = RinkoBackendServer::new(mock.clone());
    let task = tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(service)
            .serve_with_incoming(TcpListenerStream::new(listener))
            .await
            .unwrap();
    });
    (RunningServer { origin, task }, mock)
}

fn asset_id() -> String {
    hex::encode(Sha256::digest(IMAGE))
}

fn image() -> ReplyBlock {
    ReplyBlock {
        kind: Some(Kind::Image(ImageBlock {
            media: Some(MediaRef {
                asset_id: asset_id(),
                mime_type: "image/png".into(),
                byte_size: IMAGE.len() as u64,
                public_url: "https://assets.example.invalid/status.png".into(),
                expires_at_unix_ms: 0,
            }),
            fallback_text: "AO-7 is active".into(),
        })),
    }
}

fn text(value: &str) -> ReplyBlock {
    ReplyBlock {
        kind: Some(Kind::Text(TextBlock {
            content: value.into(),
        })),
    }
}

struct Rig {
    config: QqConfig,
    _temp: TempDir,
    _qq_server: RunningServer,
    _backend_server: RunningServer,
    qq: Arc<QqMock>,
    backend: BackendMock,
}

impl Rig {
    async fn start(
        ack_mode: AckMode,
        media_upload_mode: MediaUploadMode,
        blocks: Vec<ReplyBlock>,
        upload: UploadBehavior,
        media_missing: bool,
        first_send_429: bool,
        expired: bool,
    ) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let (qq_server, qq) = qq_mock(upload, 1800, first_send_429, expired).await;
        let (backend_server, backend) = backend_mock(blocks, media_missing).await;
        let config = QqConfig {
            app_id: "bot".into(),
            client_secret: SECRET.into(),
            api_base_url: qq_server.origin.clone(),
            token_url: format!("{}/token", qq_server.origin),
            backend_grpc_url: backend_server.origin.clone(),
            state_dir: temp.path().into(),
            ack_mode,
            media_upload_mode,
            ..QqConfig::default()
        };
        Self {
            config,
            _temp: temp,
            _qq_server: qq_server,
            _backend_server: backend_server,
            qq,
            backend,
        }
    }

    fn db_path(&self) -> PathBuf {
        self.config.state_dir.join("queue.sqlite3")
    }

    async fn ingress(&self) -> RunningServer {
        let inbox = Inbox::open(self.db_path(), self.config.inbox_capacity).unwrap();
        http_server(webhook::router(&self.config, inbox).unwrap()).await
    }

    fn worker(&self) -> Worker {
        let inbox = Inbox::open(self.db_path(), self.config.inbox_capacity).unwrap();
        Worker::new(
            self.config.clone(),
            inbox,
            QqApi::new(&self.config).unwrap(),
        )
        .unwrap()
    }

    fn block_states(&self) -> Vec<(u32, String)> {
        let db = rusqlite::Connection::open(self.db_path()).unwrap();
        let mut stmt = db
            .prepare("SELECT seq,state FROM reply_blocks ORDER BY seq")
            .unwrap();
        stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }
}

fn test_key() -> SigningKey {
    let seed: Vec<_> = SECRET.bytes().cycle().take(32).collect();
    SigningKey::from_bytes(&seed.try_into().unwrap())
}

fn group_event(envelope: &str) -> String {
    json!({
        "op": 0, "t":"GROUP_AT_MESSAGE_CREATE", "id":envelope, "s":99,
        "d":{"id":"reply-msg","group_openid":"group","content":" <@!123456> /q AO-7_[U/v] ",
             "author":{"member_openid":"sender"}}
    })
    .to_string()
}

async fn dispatch(
    server: &RunningServer,
    body: &str,
    signed_body: &str,
    timestamp: i64,
) -> reqwest::Response {
    let input = format!("{timestamp}{signed_body}");
    Client::new()
        .post(format!("{}/webhook", server.origin))
        .header("x-bot-appid", "bot")
        .header("x-signature-timestamp", timestamp.to_string())
        .header(
            "x-signature-ed25519",
            hex::encode(test_key().sign(input.as_bytes()).to_bytes()),
        )
        .body(body.to_string())
        .send()
        .await
        .unwrap()
}

async fn send_event(server: &RunningServer, envelope: &str) -> reqwest::Response {
    let body = group_event(envelope);
    dispatch(server, &body, &body, Utc::now().timestamp()).await
}

#[tokio::test]
async fn signed_ack_then_restart_deduplicates_and_degrades_failed_url_upload() {
    let rig = Rig::start(
        AckMode::Op12Json,
        MediaUploadMode::Url,
        vec![text("AMSAT"), image()],
        UploadBehavior::Reject,
        false,
        false,
        false,
    )
    .await;
    let ingress = rig.ingress().await;
    let now = Utc::now().timestamp();

    let challenge = json!({"op":13,"d":{"plain_token":"Hello_123","event_ts":now.to_string()}});
    let response = Client::new()
        .post(format!("{}/webhook", ingress.origin))
        .json(&challenge)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let challenge_ack: Value = response.json().await.unwrap();
    assert_eq!(challenge_ack["plain_token"], "Hello_123");
    let signature = hex::decode(challenge_ack["signature"].as_str().unwrap()).unwrap();
    test_key()
        .verifying_key()
        .verify_strict(
            format!("{now}Hello_123").as_bytes(),
            &Signature::from_slice(&signature).unwrap(),
        )
        .unwrap();

    let body = group_event("event-first");
    assert_eq!(
        dispatch(&ingress, &format!(" {body}"), &body, now)
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        dispatch(&ingress, &body, &body, now - 301).await.status(),
        StatusCode::UNAUTHORIZED
    );
    let response = send_event(&ingress, "event-first").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"op":12,"d":0})
    );
    assert_eq!(
        send_event(&ingress, "event-first").await.status(),
        StatusCode::OK
    );
    assert_eq!(
        send_event(&ingress, "event-other-id").await.status(),
        StatusCode::OK
    );
    assert!(rig.backend.events.lock().unwrap().is_empty());

    drop(ingress);
    let mut worker = rig.worker();
    assert!(worker.run_once().await.unwrap());
    assert!(!worker.run_once().await.unwrap());
    let events = rig.backend.events.lock().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].chat_id, "group");
    assert_eq!(events[0].text, "/q AO-7_[U/v]");
    assert!(events[0].supports_public_media_url);
    assert!(!events[0].supports_inline_media_fetch);
    assert_eq!(
        rig.qq.uploads.lock().unwrap().as_slice(),
        [json!({
            "file_type":1,"url":"https://assets.example.invalid/status.png","srv_send_msg":false
        })]
    );
    assert_eq!(
        rig.qq.messages.lock().unwrap().as_slice(),
        [
            json!({"msg_type":0,"content":"AMSAT","msg_id":"reply-msg","msg_seq":1}),
            json!({"msg_type":0,"content":"AO-7 is active","msg_id":"reply-msg","msg_seq":2}),
        ]
    );
    assert_eq!(
        rig.block_states(),
        [(1, "sent".into()), (2, "degraded".into())]
    );
}

#[tokio::test]
async fn get_media_uploads_binary_parts_then_replies_with_file_info() {
    let rig = Rig::start(
        AckMode::Http204,
        MediaUploadMode::GetMediaMultipart,
        vec![image()],
        UploadBehavior::Succeed,
        false,
        false,
        false,
    )
    .await;
    let ingress = rig.ingress().await;
    assert_eq!(
        send_event(&ingress, "binary").await.status(),
        StatusCode::NO_CONTENT
    );
    assert!(rig.worker().run_once().await.unwrap());
    assert_eq!(rig.backend.gets.load(Ordering::SeqCst), 1);
    assert!(rig.backend.events.lock().unwrap()[0].supports_inline_media_fetch);
    assert_eq!(rig.qq.chunks.lock().unwrap().concat(), IMAGE);
    assert_eq!(
        rig.qq.completed.lock().unwrap().len(),
        IMAGE.len().div_ceil(16)
    );
    assert_eq!(
        rig.qq.uploads.lock().unwrap()[0],
        json!({
            "file_type":1,"file_name":"status.png","upload_id":"upload-1","srv_send_msg":false
        })
    );
    assert_eq!(
        rig.qq.messages.lock().unwrap().as_slice(),
        [json!({"msg_type":7,"media":{"file_info":"qq-media"},"msg_id":"reply-msg","msg_seq":1}),]
    );
    assert_eq!(rig.block_states(), [(1, "sent".into())]);
}

#[tokio::test]
async fn missing_media_degrades_and_429_retries_the_same_passive_reply() {
    let rig = Rig::start(
        AckMode::Http200,
        MediaUploadMode::GetMediaMultipart,
        vec![image()],
        UploadBehavior::Succeed,
        true,
        true,
        false,
    )
    .await;
    let ingress = rig.ingress().await;
    let ack = send_event(&ingress, "missing-asset").await;
    assert_eq!(ack.status(), StatusCode::OK);
    assert!(ack.bytes().await.unwrap().is_empty());
    assert!(rig.worker().run_once().await.unwrap());
    assert!(rig.qq.uploads.lock().unwrap().is_empty());
    assert_eq!(rig.backend.gets.load(Ordering::SeqCst), 1);
    let replies = rig.qq.messages.lock().unwrap();
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0], replies[1]);
    assert_eq!(replies[0]["msg_seq"], 1);
    assert_eq!(rig.block_states(), [(1, "degraded".into())]);
}

#[tokio::test]
async fn expired_reply_stops_before_any_following_block() {
    let rig = Rig::start(
        AckMode::Http204,
        MediaUploadMode::Url,
        vec![text("first"), text("second")],
        UploadBehavior::Succeed,
        false,
        false,
        true,
    )
    .await;
    let ingress = rig.ingress().await;
    assert_eq!(
        send_event(&ingress, "expired").await.status(),
        StatusCode::NO_CONTENT
    );
    let mut worker = rig.worker();
    assert!(worker.run_once().await.unwrap());
    assert!(!worker.run_once().await.unwrap());
    assert_eq!(rig.qq.messages.lock().unwrap().len(), 1);
    assert_eq!(
        rig.block_states(),
        [(1, "failed".into()), (2, "failed".into())]
    );
}

#[tokio::test]
async fn direct_event_reply_can_use_event_id_and_url_transfer() {
    let rig = Rig::start(
        AckMode::Http204,
        MediaUploadMode::Url,
        vec![image()],
        UploadBehavior::Succeed,
        false,
        false,
        false,
    )
    .await;
    let ingress = rig.ingress().await;
    let body = json!({
        "op":0, "id":"event-credential", "t":"C2C_MSG_RECEIVE",
        "d":{"content":"/q AO-7", "author":{"user_openid":"user"}},
    })
    .to_string();
    let ack = dispatch(&ingress, &body, &body, Utc::now().timestamp()).await;
    assert_eq!(ack.status(), StatusCode::NO_CONTENT);
    assert!(rig.worker().run_once().await.unwrap());
    assert_eq!(rig.backend.events.lock().unwrap()[0].chat_id, "user");
    assert_eq!(rig.qq.uploads.lock().unwrap().len(), 1);
    assert_eq!(
        rig.qq.messages.lock().unwrap().as_slice(),
        [json!({
            "msg_type":7, "media":{"file_info":"qq-media"}, "event_id":"event-credential"
        })]
    );
    assert_eq!(rig.block_states(), [(1, "sent".into())]);
}

#[tokio::test]
async fn concurrent_access_token_renewals_share_each_http_request() {
    let (server, mock) = qq_mock(UploadBehavior::Succeed, 1, false, false).await;
    let config = QqConfig {
        app_id: "bot".into(),
        client_secret: SECRET.into(),
        api_base_url: server.origin.clone(),
        token_url: format!("{}/token", server.origin),
        ..QqConfig::default()
    };
    let api = QqApi::new(&config).unwrap();
    for expected_calls in 1..=2 {
        let mut callers = JoinSet::new();
        for _ in 0..16 {
            let api = api.clone();
            callers.spawn(async move { api.ensure_token().await.unwrap() });
        }
        while let Some(result) = callers.join_next().await {
            result.unwrap();
        }
        assert_eq!(mock.tokens.load(Ordering::SeqCst), expected_calls);
        if expected_calls == 1 {
            tokio::time::sleep(Duration::from_millis(1050)).await;
        }
    }
}
