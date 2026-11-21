use std::time::Duration;

use anyhow::{Context, Result};
use chrono::Utc;
use rinko_proto::v1::reply_block::Kind;
use rinko_proto::v1::rinko_backend_client::RinkoBackendClient;
use rinko_proto::v1::{EventReply, GetMediaRequest, IncomingEvent, Platform, ReplyBlock};
use sha2::{Digest, Sha256};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tonic::metadata::{Ascii, MetadataValue};
use tonic::transport::{Channel, ClientTlsConfig, Endpoint};
use tonic::{Code, Request};

use crate::config::{MediaUploadMode, QqConfig};
use crate::inbox::{
    Block, BlockState, Delivery, Event, Inbox, Job, MediaAsset, ReplyTo, StoredBlock,
};
use crate::qq_api::{ErrorKind, QqApi};

const JOB_BUDGET: Duration = Duration::from_secs(45);
const POLL_INTERVAL: Duration = Duration::from_millis(250);
const MAX_ATTEMPTS: u32 = 5;

pub struct Worker {
    config: QqConfig,
    frontend_id: MetadataValue<Ascii>,
    inbox: Inbox,
    qq: QqApi,
    backend: RinkoBackendClient<Channel>,
}

enum Outcome {
    Complete,
    Retry(Option<Duration>),
    Stop,
}

impl Worker {
    pub fn new(config: QqConfig, inbox: Inbox, qq: QqApi) -> Result<Self> {
        config.validate()?;
        let frontend_id = config
            .frontend_id
            .parse()
            .context("invalid frontend_id metadata")?;
        let mut endpoint = Endpoint::from_shared(config.backend_grpc_url.clone())
            .context("invalid backend gRPC endpoint")?
            .connect_timeout(config.request_timeout())
            .timeout(config.request_timeout());
        if endpoint.uri().scheme_str() == Some("https") {
            endpoint = endpoint.tls_config(ClientTlsConfig::new().with_webpki_roots())?;
        }
        let backend = RinkoBackendClient::new(endpoint.connect_lazy())
            .max_decoding_message_size(config.max_media_bytes + 64 * 1024);
        Ok(Self {
            config,
            frontend_id,
            inbox,
            qq,
            backend,
        })
    }

    pub async fn run(&mut self, cancellation: CancellationToken) {
        let mut next_prune = Instant::now();
        while !cancellation.is_cancelled() {
            if Instant::now() >= next_prune {
                if self.inbox.prune(now_ms()).await.is_err() {
                    tracing::warn!("QQ inbox cleanup failed");
                }
                next_prune = Instant::now() + Duration::from_secs(60);
            }
            match self.run_once().await {
                Ok(true) => continue,
                Ok(false) => {}
                Err(_) => tracing::warn!("QQ inbox worker could not advance a job"),
            }
            tokio::select! {
                _ = cancellation.cancelled() => break,
                _ = tokio::time::sleep(POLL_INTERVAL) => {}
            }
        }
    }

    /// Claim and process one durable work item. Useful for bounded polling.
    pub async fn run_once(&mut self) -> Result<bool> {
        let now = now_ms();
        let Some(job) = self.inbox.claim(self.config.app_id.clone(), now).await? else {
            return Ok(false);
        };
        let remaining_ms = job.event.deadline_ms.saturating_sub(now).max(0) as u64;
        let outcome = if remaining_ms == 0 || job.attempts > MAX_ATTEMPTS {
            Outcome::Stop
        } else {
            let budget = JOB_BUDGET.min(Duration::from_millis(remaining_ms));
            match tokio::time::timeout(budget, self.process(&job)).await {
                Ok(result) => result?,
                Err(_) => Outcome::Retry(None),
            }
        };
        let now = now_ms();
        let retry_at = match outcome {
            Outcome::Retry(supplied_delay) if job.attempts < MAX_ATTEMPTS => {
                let delay =
                    supplied_delay.unwrap_or_else(|| Duration::from_secs(1 << (job.attempts - 1)));
                let retry =
                    now.saturating_add(i64::try_from(delay.as_millis()).unwrap_or(i64::MAX));
                (retry < job.event.deadline_ms).then_some(retry)
            }
            _ => None,
        };
        self.inbox.finish(&job, now, retry_at).await?;
        Ok(true)
    }

    async fn process(&mut self, job: &Job) -> Result<Outcome> {
        if !job.planned {
            let request = self.request(self.incoming_event(&job.event));
            match self.backend.handle_event(request).await {
                Ok(response) => {
                    self.inbox
                        .install_plan(job, blocks(response.into_inner()))
                        .await?
                }
                Err(status) => {
                    tracing::warn!(code = ?status.code(), "QQ backend request failed");
                    return Ok(match status.code() {
                        Code::Unavailable
                        | Code::DeadlineExceeded
                        | Code::ResourceExhausted
                        | Code::Aborted => Outcome::Retry(None),
                        _ => Outcome::Stop,
                    });
                }
            }
        }

        while let Some(block) = self.inbox.next_block(job).await? {
            match self.deliver_block(job, block).await? {
                Outcome::Complete => {}
                other => return Ok(other),
            }
        }
        Ok(Outcome::Complete)
    }

    async fn deliver_block(&mut self, job: &Job, block: StoredBlock) -> Result<Outcome> {
        let event = &job.event;
        let delivery = if let Some(prepared) = block.delivery {
            if matches!(event.reply_to, ReplyTo::Event(_)) {
                // The platform documents sequence deduplication for msg_id.
                // A restarted event_id send can already have reached QQ.
                self.inbox
                    .complete_block(job, block.seq, BlockState::Failed)
                    .await?;
                return Ok(Outcome::Stop);
            }
            prepared
        } else {
            let delivery = match block.content {
                Block::Text(content) => Delivery::Text {
                    content,
                    degraded: false,
                },
                Block::Image { media, fallback } => {
                    let limit = self
                        .config
                        .request_timeout()
                        .saturating_mul(2)
                        .min(Duration::from_secs(25));
                    let media_budget_ms = event
                        .deadline_ms
                        .saturating_sub(now_ms())
                        .saturating_sub(1000)
                        .max(0) as u64;
                    let media_timeout = limit.min(Duration::from_millis(media_budget_ms));
                    let started = Instant::now();
                    let result = if let Some(media) = media {
                        match tokio::time::timeout(
                            media_timeout,
                            self.image_file_info(event, &media),
                        )
                        .await
                        {
                            Ok(Ok(file_info)) => {
                                tracing::info!(
                                    job_id = job.id,
                                    asset_id = %media.asset_id,
                                    mode = ?self.config.media_upload_mode,
                                    elapsed_ms = started.elapsed().as_millis() as u64,
                                    "Uploaded media asset to QQ"
                                );
                                Ok(Some(file_info))
                            }
                            Ok(Err(kind)) => {
                                tracing::warn!(
                                    job_id = job.id,
                                    asset_id = %media.asset_id,
                                    mode = ?self.config.media_upload_mode,
                                    ?kind,
                                    elapsed_ms = started.elapsed().as_millis() as u64,
                                    "QQ media upload failed; will degrade to text if available"
                                );
                                Err(kind)
                            }
                            Err(_) => {
                                tracing::warn!(
                                    job_id = job.id,
                                    asset_id = %media.asset_id,
                                    mode = ?self.config.media_upload_mode,
                                    timeout_ms = media_timeout.as_millis() as u64,
                                    "QQ media upload timed out; will degrade to text if available"
                                );
                                Ok(None)
                            }
                        }
                    } else {
                        Ok(None)
                    };
                    match result {
                        Ok(Some(file_info)) => Delivery::Image { file_info },
                        Err(ErrorKind::Permission | ErrorKind::Expired) => {
                            return Ok(Outcome::Stop);
                        }
                        _ if !fallback.trim().is_empty() => Delivery::Text {
                            content: fallback,
                            degraded: true,
                        },
                        _ => {
                            self.inbox
                                .complete_block(job, block.seq, BlockState::Failed)
                                .await?;
                            return Ok(Outcome::Complete);
                        }
                    }
                }
                Block::Unsupported => unreachable!("unsupported blocks are terminal in the inbox"),
            };
            if matches!(&delivery, Delivery::Text { content, .. } if content.trim().is_empty()) {
                self.inbox
                    .complete_block(job, block.seq, BlockState::Failed)
                    .await?;
                return Ok(Outcome::Complete);
            }
            self.inbox.prepare(job, block.seq, &delivery).await?;
            delivery
        };

        match self
            .qq
            .send(&event.target, &event.reply_to, block.seq, &delivery)
            .await
        {
            Ok(()) => {
                tracing::info!(
                    job_id = job.id,
                    seq = block.seq,
                    state = ?delivery.success_state(),
                    "Delivered QQ reply block"
                );
                self.inbox
                    .complete_block(job, block.seq, delivery.success_state())
                    .await?
            }
            Err(error) => {
                tracing::warn!(kind = ?error.kind, status = ?error.status, code = ?error.code, "QQ reply API rejected a request");
                match error.kind {
                    ErrorKind::Duplicate if matches!(event.reply_to, ReplyTo::Message(_)) => {
                        self.inbox
                            .complete_block(job, block.seq, delivery.success_state())
                            .await?;
                    }
                    ErrorKind::Retryable if matches!(event.reply_to, ReplyTo::Message(_)) => {
                        return Ok(Outcome::Retry(error.retry_after));
                    }
                    ErrorKind::Permission | ErrorKind::Expired => return Ok(Outcome::Stop),
                    _ => {
                        self.inbox
                            .complete_block(job, block.seq, BlockState::Failed)
                            .await?
                    }
                }
            }
        }
        Ok(Outcome::Complete)
    }

    async fn image_file_info(
        &mut self,
        event: &Event,
        media: &MediaAsset,
    ) -> std::result::Result<String, ErrorKind> {
        if (media.expires_at_ms != 0 && media.expires_at_ms <= now_ms())
            || media.byte_size > self.config.max_media_bytes as u64
        {
            return Err(ErrorKind::Rejected);
        }
        match self.config.media_upload_mode {
            MediaUploadMode::Url => self
                .qq
                .upload_url(&event.target, &media.public_url)
                .await
                .map_err(|error| error.kind),
            MediaUploadMode::GetMediaMultipart => {
                if media.asset_id.len() != 64
                    || !media.asset_id.bytes().all(|byte| byte.is_ascii_hexdigit())
                {
                    return Err(ErrorKind::Rejected);
                }
                let request = self.request(GetMediaRequest {
                    asset_id: media.asset_id.clone(),
                });
                let response = self
                    .backend
                    .get_media(request)
                    .await
                    .map_err(|_| ErrorKind::Rejected)?
                    .into_inner();
                if response.asset_id != media.asset_id
                    || response.data.is_empty()
                    || response.data.len() > self.config.max_media_bytes
                    || (media.byte_size != 0 && media.byte_size != response.data.len() as u64)
                    || (!media.mime_type.is_empty() && media.mime_type != response.mime_type)
                    || hex::encode(Sha256::digest(&response.data)) != media.asset_id
                {
                    return Err(ErrorKind::Rejected);
                }
                self.qq
                    .upload_parts(&event.target, &response.data, &response.mime_type)
                    .await
                    .map_err(|error| error.kind)
            }
        }
    }

    fn incoming_event(&self, event: &Event) -> IncomingEvent {
        IncomingEvent {
            idempotency_key: event.idempotency_key(),
            platform: Platform::QqOfficial as i32,
            bot_id: event.bot_id.clone(),
            chat_scope: event.target.scope() as i32,
            chat_id: event.target.id().to_owned(),
            sender_id: event.sender_id.clone(),
            text: event.text.clone(),
            received_at_unix_ms: event.received_at_ms,
            supports_public_media_url: self.config.media_upload_mode == MediaUploadMode::Url,
            supports_inline_media_fetch: self.config.media_upload_mode
                == MediaUploadMode::GetMediaMultipart,
        }
    }

    fn request<T>(&self, body: T) -> Request<T> {
        let mut request = Request::new(body);
        request
            .metadata_mut()
            .insert("x-rinko-frontend-id", self.frontend_id.clone());
        request.set_timeout(self.config.request_timeout());
        request
    }
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

fn blocks(reply: EventReply) -> Vec<Block> {
    reply
        .blocks
        .into_iter()
        .map(|ReplyBlock { kind }| match kind {
            Some(Kind::Text(block)) => Block::Text(block.content),
            Some(Kind::Image(block)) => Block::Image {
                media: block.media.map(|media| MediaAsset {
                    asset_id: media.asset_id,
                    mime_type: media.mime_type,
                    byte_size: media.byte_size,
                    public_url: media.public_url,
                    expires_at_ms: media.expires_at_unix_ms,
                }),
                fallback: block.fallback_text,
            },
            None => Block::Unsupported,
        })
        .collect()
}
