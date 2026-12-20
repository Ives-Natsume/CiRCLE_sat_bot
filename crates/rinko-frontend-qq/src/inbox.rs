use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use rinko_proto::v1::ChatScope;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

const PLATFORM: &str = "qq_official";
const RECEIPT_RETENTION_MS: i64 = 24 * 60 * 60 * 1000;
pub(crate) const LEASE_MS: i64 = 60_000;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum Target {
    Group(String),
    Direct(String),
}

impl Target {
    pub fn id(&self) -> &str {
        match self {
            Self::Group(id) | Self::Direct(id) => id,
        }
    }

    pub fn scope(&self) -> ChatScope {
        match self {
            Self::Group(_) => ChatScope::Group,
            Self::Direct(_) => ChatScope::Direct,
        }
    }

    pub(crate) fn resource(&self) -> &'static str {
        match self {
            Self::Group(_) => "groups",
            Self::Direct(_) => "users",
        }
    }

    fn max_reply_blocks(&self) -> u32 {
        match self {
            Self::Group(_) => 5,
            Self::Direct(_) => 4,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum ReplyTo {
    Message(String),
    Event(String),
}

impl ReplyTo {
    pub(crate) fn field(&self) -> &'static str {
        match self {
            Self::Message(_) => "msg_id",
            Self::Event(_) => "event_id",
        }
    }

    pub(crate) fn id(&self) -> &str {
        match self {
            Self::Message(id) | Self::Event(id) => id,
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Event {
    pub bot_id: String,
    pub envelope_id: String,
    pub business_key: String,
    pub target: Target,
    pub sender_id: String,
    pub text: String,
    pub reply_to: ReplyTo,
    pub received_at_ms: i64,
    pub deadline_ms: i64,
}

impl Event {
    pub(crate) fn idempotency_key(&self) -> String {
        // QQ envelope IDs are opaque. JSON encoding separates arbitrary components.
        format!(
            "qq_official:{}",
            serde_json::json!([self.bot_id, self.business_key])
        )
    }

    fn reply_key(&self) -> String {
        serde_json::json!([
            self.target.resource(),
            self.target.id(),
            self.reply_to.field(),
            self.reply_to.id()
        ])
        .to_string()
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) enum Block {
    Text(String),
    Image {
        media: Option<MediaAsset>,
        fallback: String,
    },
    Unsupported,
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct MediaAsset {
    pub asset_id: String,
    pub mime_type: String,
    pub byte_size: u64,
    pub public_url: String,
    pub expires_at_ms: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) enum Delivery {
    Text { content: String, degraded: bool },
    Image { file_info: String },
}

impl Delivery {
    pub(crate) fn success_state(&self) -> BlockState {
        match self {
            Self::Text { degraded: true, .. } => BlockState::Degraded,
            _ => BlockState::Sent,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockState {
    Pending,
    Sent,
    Degraded,
    Failed,
}

impl BlockState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Sent => "sent",
            Self::Degraded => "degraded",
            Self::Failed => "failed",
        }
    }
}

pub(crate) struct StoredBlock {
    pub seq: u32,
    pub content: Block,
    pub delivery: Option<Delivery>,
}

pub(crate) struct Job {
    pub id: i64,
    pub lease: String,
    pub attempts: u32,
    pub planned: bool,
    pub event: Event,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admission {
    Queued,
    Duplicate,
    Ignored,
    Full,
}

#[derive(Clone)]
pub struct Inbox {
    db: Arc<Mutex<Connection>>,
    capacity: u32,
}

impl Inbox {
    pub fn open(path: impl AsRef<Path>, capacity: u32) -> Result<Self> {
        let path = path.as_ref();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
            {
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error).context("creating private QQ inbox file"),
            }
        }
        let db = Connection::open(path).context("opening QQ inbox")?;
        db.busy_timeout(Duration::from_millis(800))?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=FULL;
             PRAGMA foreign_keys=ON;
             CREATE TABLE IF NOT EXISTS envelopes (
                platform TEXT NOT NULL, bot_id TEXT NOT NULL, envelope_id TEXT NOT NULL,
                received_at INTEGER NOT NULL, PRIMARY KEY(platform, bot_id, envelope_id)
             );
             CREATE INDEX IF NOT EXISTS envelopes_age ON envelopes(received_at);
             CREATE TABLE IF NOT EXISTS jobs (
                id INTEGER PRIMARY KEY,
                platform TEXT NOT NULL, bot_id TEXT NOT NULL, business_key TEXT NOT NULL,
                reply_key TEXT NOT NULL, payload TEXT NOT NULL,
                deadline INTEGER NOT NULL, available_at INTEGER NOT NULL,
                lease TEXT, lease_until INTEGER, attempts INTEGER NOT NULL DEFAULT 0,
                planned INTEGER NOT NULL DEFAULT 0, finished_at INTEGER,
                UNIQUE(platform, bot_id, business_key)
             );
             CREATE INDEX IF NOT EXISTS jobs_ready ON jobs(bot_id, available_at, id) WHERE finished_at IS NULL;
             CREATE INDEX IF NOT EXISTS jobs_reply ON jobs(platform, bot_id, reply_key);
             CREATE INDEX IF NOT EXISTS jobs_completed ON jobs(finished_at) WHERE finished_at IS NOT NULL;
             CREATE TABLE IF NOT EXISTS reply_blocks (
                job_id INTEGER NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
                seq INTEGER NOT NULL CHECK(seq > 0), content TEXT NOT NULL, delivery TEXT,
                state TEXT NOT NULL CHECK(state IN ('pending','sent','degraded','failed')),
                PRIMARY KEY(job_id, seq)
             );",
        )?;
        Ok(Self {
            db: Arc::new(Mutex::new(db)),
            capacity,
        })
    }

    async fn with_db<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let mut db = self.db.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || operation(&mut db))
            .await
            .context("QQ inbox task failed")?
    }

    pub async fn accept(&self, event: Event) -> Result<Admission> {
        let capacity = self.capacity;
        self.with_db(move |db| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let is_new = insert_envelope(&tx, &event.bot_id, &event.envelope_id, event.received_at_ms)?;
            if !is_new {
                return Ok(Admission::Duplicate);
            }

            if tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM jobs WHERE platform=? AND bot_id=? AND business_key=?)",
                params![PLATFORM, event.bot_id, event.business_key],
                |row| row.get::<_, bool>(0),
            )? {
                tx.commit()?;
                return Ok(Admission::Duplicate);
            }
            let queued: u32 = tx.query_row(
                "SELECT count(*) FROM jobs WHERE finished_at IS NULL AND deadline > ?",
                [event.received_at_ms],
                |row| row.get(0),
            )?;
            if queued >= capacity {
                return Ok(Admission::Full);
            }

            tx.execute(
                "INSERT INTO jobs(platform,bot_id,business_key,reply_key,payload,deadline,available_at)
                 VALUES(?,?,?,?,?,?,?)",
                params![
                    PLATFORM, event.bot_id, event.business_key, event.reply_key(),
                    serde_json::to_string(&event)?, event.deadline_ms, event.received_at_ms
                ],
            )?;
            tx.commit()?;
            Ok(Admission::Queued)
        }).await
    }

    pub async fn ignore(&self, bot_id: String, envelope_id: String, now: i64) -> Result<Admission> {
        self.with_db(move |db| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let is_new = insert_envelope(&tx, &bot_id, &envelope_id, now)?;
            tx.commit()?;
            Ok(if is_new {
                Admission::Ignored
            } else {
                Admission::Duplicate
            })
        })
        .await
    }

    pub(crate) async fn claim(&self, bot_id: String, now: i64) -> Result<Option<Job>> {
        self.with_db(move |db| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let item = tx
                .query_row(
                    "SELECT id, attempts, planned, payload FROM jobs
                 WHERE platform=? AND bot_id=? AND finished_at IS NULL AND available_at<=?
                   AND (lease_until IS NULL OR lease_until<=?)
                 ORDER BY available_at, id LIMIT 1",
                    params![PLATFORM, bot_id, now, now],
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, u32>(1)?,
                            r.get::<_, bool>(2)?,
                            r.get::<_, String>(3)?,
                        ))
                    },
                )
                .optional()?;
            let Some((id, attempts, planned, payload)) = item else {
                return Ok(None);
            };
            let event = serde_json::from_str(&payload)?;
            let lease = uuid::Uuid::now_v7().to_string();
            tx.execute(
                "UPDATE jobs SET lease=?, lease_until=?, attempts=attempts+1 WHERE id=?",
                params![lease, now.saturating_add(LEASE_MS), id],
            )?;
            tx.commit()?;
            Ok(Some(Job {
                id,
                lease,
                attempts: attempts + 1,
                planned,
                event,
            }))
        })
        .await
    }

    pub(crate) async fn install_plan(&self, job: &Job, blocks: Vec<Block>) -> Result<()> {
        let id = job.id;
        let lease = job.lease.clone();
        let max_blocks = job.event.target.max_reply_blocks();
        self.with_db(move |db| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            ensure!(
                tx.execute(
                    "UPDATE jobs SET planned=1 WHERE id=? AND lease=? AND planned=0",
                    params![id, lease],
                )? == 1,
                "QQ reply plan ownership changed"
            );
            let last_seq: u32 = tx.query_row(
                "SELECT coalesce(max(b.seq),0) FROM jobs AS j
                 JOIN jobs AS current ON current.id=? AND j.platform=current.platform
                   AND j.bot_id=current.bot_id AND j.reply_key=current.reply_key
                 JOIN reply_blocks AS b ON b.job_id=j.id",
                [id],
                |r| r.get(0),
            )?;
            for (index, block) in blocks.into_iter().enumerate() {
                let seq = last_seq
                    .checked_add(u32::try_from(index + 1)?)
                    .context("QQ reply sequence overflow")?;
                let state = if seq > max_blocks || matches!(block, Block::Unsupported) {
                    BlockState::Failed
                } else {
                    BlockState::Pending
                };
                tx.execute(
                    "INSERT INTO reply_blocks(job_id,seq,content,state) VALUES(?,?,?,?)",
                    params![id, seq, serde_json::to_string(&block)?, state.as_str()],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
        .await
    }

    pub(crate) async fn next_block(&self, job: &Job) -> Result<Option<StoredBlock>> {
        let id = job.id;
        let lease = job.lease.clone();
        self.with_db(move |db| {
            let row = db.query_row(
                "SELECT b.seq,b.content,b.delivery FROM reply_blocks AS b JOIN jobs AS j ON j.id=b.job_id
                 WHERE j.id=? AND j.lease=? AND b.state='pending' ORDER BY b.seq LIMIT 1",
                params![id, lease],
                |r| Ok((r.get::<_, u32>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?)),
            ).optional()?;
            row.map(|(seq, content, delivery)| Ok(StoredBlock {
                seq, content: serde_json::from_str(&content)?,
                delivery: delivery.map(|delivery| serde_json::from_str(&delivery)).transpose()?,
            })).transpose()
        }).await
    }

    pub(crate) async fn prepare(&self, job: &Job, seq: u32, delivery: &Delivery) -> Result<()> {
        let id = job.id;
        let lease = job.lease.clone();
        let delivery = serde_json::to_string(delivery)?;
        self.with_db(move |db| {
            ensure!(db.execute(
                "UPDATE reply_blocks SET delivery=? WHERE job_id=? AND seq=? AND state='pending'
                   AND delivery IS NULL AND EXISTS(SELECT 1 FROM jobs WHERE id=? AND lease=?)",
                params![delivery, id, seq, id, lease],
            )? == 1, "QQ reply block ownership changed");
            Ok(())
        })
        .await
    }

    pub(crate) async fn complete_block(
        &self,
        job: &Job,
        seq: u32,
        state: BlockState,
    ) -> Result<()> {
        ensure!(
            state != BlockState::Pending,
            "expected terminal block state"
        );
        let id = job.id;
        let lease = job.lease.clone();
        self.with_db(move |db| {
            ensure!(db.execute(
                "UPDATE reply_blocks SET state=?, delivery=NULL WHERE job_id=? AND seq=? AND state='pending'
                   AND EXISTS(SELECT 1 FROM jobs WHERE id=? AND lease=?)",
                params![state.as_str(), id, seq, id, lease],
            )? == 1, "QQ reply block ownership changed");
            Ok(())
        }).await
    }

    pub(crate) async fn finish(&self, job: &Job, now: i64, retry_at: Option<i64>) -> Result<()> {
        let id = job.id;
        let lease = job.lease.clone();
        self.with_db(move |db| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if let Some(retry_at) = retry_at {
                ensure!(tx.execute(
                    "UPDATE jobs SET available_at=?, lease=NULL, lease_until=NULL WHERE id=? AND lease=?",
                    params![retry_at, id, lease],
                )? == 1, "QQ inbox lease lost");
            } else {
                ensure!(tx.execute(
                    "UPDATE jobs SET finished_at=?, lease=NULL, lease_until=NULL WHERE id=? AND lease=?",
                    params![now, id, lease],
                )? == 1, "QQ inbox lease lost");
                tx.execute(
                    "UPDATE reply_blocks SET state='failed', delivery=NULL WHERE job_id=? AND state='pending'",
                    [id],
                )?;
            }
            tx.commit()?;
            Ok(())
        }).await
    }

    pub(crate) async fn prune(&self, now: i64) -> Result<()> {
        self.with_db(move |db| {
            let cutoff = now.saturating_sub(RECEIPT_RETENTION_MS);
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute("DELETE FROM envelopes WHERE received_at < ?", [cutoff])?;
            tx.execute("DELETE FROM jobs WHERE finished_at < ?", [cutoff])?;
            tx.commit()?;
            Ok(())
        })
        .await
    }
}

fn insert_envelope(
    tx: &Transaction<'_>,
    bot_id: &str,
    envelope_id: &str,
    now: i64,
) -> Result<bool> {
    Ok(tx.execute(
        "INSERT INTO envelopes(platform,bot_id,envelope_id,received_at) VALUES(?,?,?,?)
         ON CONFLICT(platform,bot_id,envelope_id) DO NOTHING",
        params![PLATFORM, bot_id, envelope_id, now],
    )? == 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(envelope: &str, business: &str, bot: &str) -> Event {
        Event {
            bot_id: bot.into(),
            envelope_id: envelope.into(),
            business_key: business.into(),
            target: Target::Group("room".into()),
            sender_id: "sender".into(),
            text: "/q ISS".into(),
            reply_to: ReplyTo::Message("reply-credential".into()),
            received_at_ms: 1000,
            deadline_ms: 500_000,
        }
    }

    #[tokio::test]
    async fn admissions_are_atomic_and_scope_envelope_and_business_dedup_to_bot() {
        let dir = tempfile::tempdir().unwrap();
        let inbox = Inbox::open(dir.path().join("inbox.db"), 2).unwrap();
        assert_eq!(
            inbox.accept(event("e1", "m1", "a")).await.unwrap(),
            Admission::Queued
        );
        assert_eq!(
            inbox.accept(event("e1", "different", "a")).await.unwrap(),
            Admission::Duplicate
        );
        assert_eq!(
            inbox.accept(event("e2", "m1", "a")).await.unwrap(),
            Admission::Duplicate
        );
        assert_eq!(
            inbox.accept(event("e1", "m1", "b")).await.unwrap(),
            Admission::Queued
        );

        let pending = event("e3", "m3", "a");
        assert_eq!(
            inbox.accept(pending.clone()).await.unwrap(),
            Admission::Full
        );
        let first = inbox.claim("a".into(), 1000).await.unwrap().unwrap();
        assert_eq!(
            first.event.reply_to,
            ReplyTo::Message("reply-credential".into())
        );
        inbox.finish(&first, 1000, None).await.unwrap();
        assert_eq!(inbox.accept(pending).await.unwrap(), Admission::Queued);
    }

    #[tokio::test]
    async fn restart_recovers_a_leased_plan_and_keeps_sequence_across_jobs_for_one_message() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("inbox.db");
        let inbox = Inbox::open(&path, 10).unwrap();
        inbox.accept(event("e1", "m1", "a")).await.unwrap();
        let first = inbox.claim("a".into(), 1000).await.unwrap().unwrap();
        inbox
            .install_plan(&first, vec![Block::Text("original".into())])
            .await
            .unwrap();
        let delivery = Delivery::Text {
            content: "original".into(),
            degraded: false,
        };
        inbox.prepare(&first, 1, &delivery).await.unwrap();
        drop(inbox);

        let inbox = Inbox::open(&path, 10).unwrap();
        assert!(inbox.claim("a".into(), 1001).await.unwrap().is_none());
        let resumed = inbox
            .claim("a".into(), 1000 + LEASE_MS)
            .await
            .unwrap()
            .unwrap();
        assert!(resumed.planned);
        assert!(
            inbox
                .complete_block(&first, 1, BlockState::Sent)
                .await
                .is_err()
        );
        let block = inbox.next_block(&resumed).await.unwrap().unwrap();
        assert_eq!((block.seq, block.delivery), (1, Some(delivery)));
        inbox
            .complete_block(&resumed, 1, BlockState::Sent)
            .await
            .unwrap();
        inbox.finish(&resumed, 1000 + LEASE_MS, None).await.unwrap();

        inbox.accept(event("e2", "m2", "a")).await.unwrap();
        let second = inbox
            .claim("a".into(), 1000 + LEASE_MS)
            .await
            .unwrap()
            .unwrap();
        inbox
            .install_plan(&second, vec![Block::Text("next".into())])
            .await
            .unwrap();
        assert_eq!(inbox.next_block(&second).await.unwrap().unwrap().seq, 2);
    }
}
