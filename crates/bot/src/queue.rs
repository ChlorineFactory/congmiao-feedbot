use crate::app::App;
use feedbot_core::{FeedItemOrigin, Job, JobState, Store, StoreError, WorkEnqueue};
use std::sync::Arc;
use teloxide::prelude::*;
use teloxide::sugar::request::RequestReplyExt;
use teloxide::types::{ChatId, MessageId};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};
use url::Url;
use uuid::Uuid;

/// Persistent job queue: every job is written to the store before it is
/// handed to the worker pool, so it can be recovered after a restart.
#[derive(Clone)]
pub struct JobQueue {
    tx: mpsc::Sender<QueuedJob>,
    store: Arc<dyn Store>,
}

#[derive(Debug, Clone)]
pub struct QueuedJob {
    pub id: Uuid,
    pub chat_id: i64,
    pub user_id: i64,
    /// Message to reply to; `0` for jobs without a source message (feeds).
    pub message_id: i32,
    pub url: Url,
    pub raw_args: String,
    /// Subscription entry that produced this job, when live-enqueued by `FeedScheduler`.
    pub feed_origin: Option<FeedItemOrigin>,
}

impl QueuedJob {
    pub fn new(chat_id: i64, user_id: i64, message_id: i32, url: Url, raw_args: String) -> Self {
        Self {
            id: Uuid::new_v4(),
            chat_id,
            user_id,
            message_id,
            url,
            raw_args,
            feed_origin: None,
        }
    }

    pub fn from_feed(
        chat_id: i64,
        user_id: i64,
        url: Url,
        raw_args: String,
        origin: FeedItemOrigin,
    ) -> Self {
        Self {
            id: Uuid::new_v4(),
            chat_id,
            user_id,
            message_id: 0,
            url,
            raw_args,
            feed_origin: Some(origin),
        }
    }

    fn record(&self) -> Job {
        Job {
            id: self.id,
            chat_id: self.chat_id,
            user_id: self.user_id,
            message_id: self.message_id,
            url: self.url.clone(),
            raw_args: self.raw_args.clone(),
            state: JobState::Queued,
            attempts: 0,
            last_error: None,
            created_at: time::OffsetDateTime::now_utc(),
        }
    }
}

impl From<Job> for QueuedJob {
    fn from(job: Job) -> Self {
        Self {
            id: job.id,
            chat_id: job.chat_id,
            user_id: job.user_id,
            message_id: job.message_id,
            url: job.url,
            raw_args: job.raw_args,
            feed_origin: None,
        }
    }
}

impl JobQueue {
    pub fn channel(cap: usize, store: Arc<dyn Store>) -> (Self, mpsc::Receiver<QueuedJob>) {
        let (tx, rx) = mpsc::channel(cap);
        (Self { tx, store }, rx)
    }

    pub fn capacity(&self) -> usize {
        self.tx.max_capacity()
    }

    pub fn pending(&self) -> usize {
        self.tx.max_capacity().saturating_sub(self.tx.capacity())
    }

    /// Persist and enqueue a new job. Fails without blocking when the queue is full.
    pub async fn submit(&self, job: QueuedJob) -> Result<Uuid, StoreError> {
        let id = job.id;
        self.store
            .insert_job(&job.record())
            .await
            .inspect_err(|_| {
                error!(job_id = %id, "failed to persist queued job");
            })?;
        if let Err(e) = self.tx.try_send(job) {
            let queue_closed = matches!(&e, mpsc::error::TrySendError::Closed(_));
            warn!(job_id = %id, queue_closed, "job queue rejected submission");
            self.store
                .set_state(id, JobState::Failed, Some("queue full"))
                .await?;
            return Err(StoreError::Db(format!("任务队列已满: {e}")));
        }
        debug!(job_id = %id, "job enqueued");
        Ok(id)
    }

    /// Re-enqueue an already persisted job (restart recovery).
    async fn resume(&self, job: QueuedJob) {
        let _ = self.tx.send(job).await;
    }
}

/// Snapshot of unfinished jobs taken at startup before live producers start.
pub struct RecoveryPlan {
    to_resume: Vec<QueuedJob>,
    abandoned_uploads: Vec<(i64, i32)>,
}

/// Snapshot unfinished jobs left by a previous process and synchronously fail
/// jobs that were already uploading so they cannot race with new producers.
pub async fn prepare_recovery(app: &App) -> RecoveryPlan {
    let jobs = match app.store.unfinished().await {
        Ok(jobs) => jobs,
        Err(_) => {
            error!("failed to load unfinished jobs");
            return RecoveryPlan {
                to_resume: Vec::new(),
                abandoned_uploads: Vec::new(),
            };
        }
    };
    if !jobs.is_empty() {
        info!(jobs = jobs.len(), "recovering unfinished jobs");
    }
    let mut to_resume = Vec::new();
    let mut abandoned_uploads = Vec::new();
    for job in jobs {
        if job.state == JobState::Uploading {
            warn!(job_id = %job.id, "abandoning job interrupted during upload");
            let _ = app
                .store
                .set_state(
                    job.id,
                    JobState::Failed,
                    Some("interrupted while uploading"),
                )
                .await;
            if job.message_id != 0 {
                abandoned_uploads.push((job.chat_id, job.message_id));
            }
            continue;
        }
        to_resume.push(job.into());
    }
    RecoveryPlan {
        to_resume,
        abandoned_uploads,
    }
}

/// Notify abandoned uploads and re-enqueue remaining unfinished jobs.
pub async fn run_recovery(app: &App, plan: RecoveryPlan, cancel: CancellationToken) {
    for (chat_id, message_id) in plan.abandoned_uploads {
        if cancel.is_cancelled() {
            return;
        }
        let _ = app
            .bot
            .send_message(
                ChatId(chat_id),
                "bot 重启时任务正在上传，已中止以免重复发送。",
            )
            .reply_to(MessageId(message_id))
            .await;
    }
    for job in plan.to_resume {
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = app.jobs.resume(job) => {}
        }
    }
}

#[async_trait::async_trait]
impl WorkEnqueue for JobQueue {
    async fn enqueue_url(
        &self,
        chat_id: i64,
        user_id: i64,
        url: Url,
        raw_args: String,
        origin: FeedItemOrigin,
    ) -> Result<Uuid, StoreError> {
        self.submit(QueuedJob::from_feed(
            chat_id, user_id, url, raw_args, origin,
        ))
        .await
    }
}
