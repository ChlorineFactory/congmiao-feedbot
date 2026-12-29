//! Subscription scheduler. Shares the extract/upload worker via [`WorkEnqueue`].
//!
//! Each tick polls due subscriptions through [`Extractor::feed`], records every
//! entry in the seen set, and enqueues only entries it has not seen before. The
//! first poll of a subscription only fills the seen set so history is not pushed.
//! The same loop also re-checks stored credentials and prunes old finished jobs.

use feedbot_core::repo::StoredCredentialMeta;
use feedbot_core::{
    AuthProvider, CredentialStatus, ExtractCtx, ExtractError, ExtractRequest, Extractor,
    ExtractorLookup, FeedItemOrigin, FeedPage, Publisher, RequesterInfo, Scope, Store, StoreError,
    Subscription, WorkEnqueue, load_subscription_options, split_option_tokens,
};
use futures_util::StreamExt;
use futures_util::stream;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use time::{Duration as TimeDuration, OffsetDateTime};
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

/// `cursor` value stored once the first poll has filled the seen set.
const CURSOR_READY: &str = "ready";
const PRUNE_EVERY: Duration = Duration::from_secs(3600);

#[derive(Debug, Clone)]
pub struct FeedSettings {
    pub tick: Duration,
    /// Base poll interval applied to subscriptions.
    pub sub_interval: Duration,
    /// Consecutive failures after which a subscription is disabled.
    pub max_fail_count: i32,
    /// New entries pushed per poll; older unseen entries are marked seen.
    pub push_limit: usize,
    /// Subscriptions polled at the same time, so one slow source does not
    /// hold up the others.
    pub poll_concurrency: usize,
    /// Upper bound for one `feed()` call.
    pub poll_timeout: Duration,
    /// Minimum time between two checks of the same credential.
    pub credential_check_interval: Duration,
    /// Finished jobs older than this are deleted.
    pub job_retention: Duration,
    /// Notified when a global credential becomes invalid.
    pub admin_ids: Vec<i64>,
}

pub struct FeedScheduler {
    store: Arc<dyn Store>,
    queue: Arc<dyn WorkEnqueue>,
    extractors: Arc<dyn ExtractorLookup>,
    publisher: Arc<dyn Publisher>,
    ctx: ExtractCtx,
    settings: FeedSettings,
}

/// Outcome of one subscription poll.
enum Poll {
    /// First poll: seen set filled, nothing pushed.
    Initialized {
        entries: usize,
        title: Option<String>,
    },
    Pushed {
        queued: usize,
        title: Option<String>,
    },
}

impl Poll {
    fn title(&self) -> Option<&str> {
        match self {
            Self::Initialized { title, .. } | Self::Pushed { title, .. } => title.as_deref(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum PollError {
    #[error("{0}")]
    Extract(#[from] ExtractError),
    #[error("{0}")]
    Store(#[from] StoreError),
    #[error("{0}")]
    Enqueue(StoreError),
    #[error("没有可订阅该来源的解析器")]
    NoExtractor,
    #[error("拉取超时")]
    Timeout,
}

impl PollError {
    // Upstream error messages can embed request URLs or response content.
    fn kind(&self) -> &'static str {
        match self {
            Self::Extract(ExtractError::NoExtractor) | Self::NoExtractor => "no_extractor",
            Self::Extract(ExtractError::AuthRequired(_)) => "auth_required",
            Self::Extract(ExtractError::Network(_)) => "network",
            Self::Extract(ExtractError::Failed(_)) => "extract_failed",
            Self::Extract(ExtractError::Options(_)) => "invalid_options",
            Self::Extract(ExtractError::Filtered(_)) => "filtered",
            Self::Extract(ExtractError::Unsupported) => "unsupported",
            Self::Store(error) => store_error_kind(error),
            Self::Enqueue(_) => "enqueue",
            Self::Timeout => "poll_timeout",
        }
    }
}

fn store_error_kind(error: &StoreError) -> &'static str {
    match error {
        StoreError::Db(_) => "database",
        StoreError::Crypto(_) => "crypto",
        StoreError::NotFound => "not_found",
    }
}

impl FeedScheduler {
    pub fn new(
        store: Arc<dyn Store>,
        queue: Arc<dyn WorkEnqueue>,
        extractors: Arc<dyn ExtractorLookup>,
        publisher: Arc<dyn Publisher>,
        ctx: ExtractCtx,
        settings: FeedSettings,
    ) -> Self {
        Self {
            store,
            queue,
            extractors,
            publisher,
            ctx,
            settings,
        }
    }

    pub async fn run(self, cancel: CancellationToken) {
        info!(
            tick_secs = self.settings.tick.as_secs(),
            poll_concurrency = self.settings.poll_concurrency,
            poll_timeout_secs = self.settings.poll_timeout.as_secs(),
            push_limit = self.settings.push_limit,
            max_fail_count = self.settings.max_fail_count,
            credential_check_secs = self.settings.credential_check_interval.as_secs(),
            "feed scheduler started"
        );
        let mut interval = tokio::time::interval(self.settings.tick);
        interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut last_prune: Option<tokio::time::Instant> = None;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = interval.tick() => {
                    if let Err(e) = self.poll_due().await {
                        warn!(error_kind = store_error_kind(&e), "failed to list due subscriptions");
                    }
                    if let Err(e) = self.check_credentials(&cancel).await {
                        warn!(error_kind = store_error_kind(&e), "credential check storage failure");
                    }
                    if last_prune.is_none_or(|t| t.elapsed() >= PRUNE_EVERY) {
                        self.prune_jobs().await;
                        last_prune = Some(tokio::time::Instant::now());
                    }
                }
            }
        }
    }

    async fn poll_due(&self) -> Result<(), StoreError> {
        let now = OffsetDateTime::now_utc();
        let due = self.store.due(now).await?;
        if !due.is_empty() {
            debug!(subscriptions = due.len(), "polling due subscriptions");
        }
        stream::iter(due)
            .for_each_concurrent(self.settings.poll_concurrency.max(1), |sub| async move {
                if let Err(e) = self.poll_and_record(&sub).await {
                    warn!(
                        sub = %sub.id,
                        extractor = %sub.extractor_id,
                        error_kind = store_error_kind(&e),
                        "failed to record subscription poll"
                    );
                }
            })
            .await;
        Ok(())
    }

    fn base_interval_secs(&self) -> i64 {
        i64::try_from(self.settings.sub_interval.as_secs()).unwrap_or(3600)
    }

    fn min_interval_secs(&self) -> i64 {
        i64::try_from(self.settings.tick.as_secs().max(1)).unwrap_or(30)
    }

    async fn poll_and_record(&self, sub: &Subscription) -> Result<(), StoreError> {
        let res = self.poll(sub).await;
        let finished_at = OffsetDateTime::now_utc();
        match res {
            Ok(outcome) => {
                let next_due_at = next_due(
                    finished_at,
                    self.base_interval_secs(),
                    self.min_interval_secs(),
                );
                self.store
                    .mark_ran(
                        sub.id,
                        Some(CURSOR_READY),
                        outcome.title(),
                        next_due_at,
                        0,
                        true,
                    )
                    .await?;
                match outcome {
                    Poll::Initialized { entries: n, .. } => {
                        info!(
                            sub = %sub.id,
                            extractor = %sub.extractor_id,
                            entries = n,
                            %next_due_at,
                            "initialized subscription"
                        );
                    }
                    Poll::Pushed { queued: 0, .. } => {
                        debug!(
                            sub = %sub.id,
                            extractor = %sub.extractor_id,
                            %next_due_at,
                            "no new subscription entries"
                        );
                    }
                    Poll::Pushed { queued: n, .. } => {
                        info!(
                            sub = %sub.id,
                            extractor = %sub.extractor_id,
                            queued = n,
                            %next_due_at,
                            "queued subscription entries"
                        );
                    }
                }
                Ok(())
            }
            Err(PollError::Extract(ExtractError::AuthRequired(_))) => {
                self.handle_auth_required(sub, finished_at).await
            }
            Err(PollError::Enqueue(e)) => {
                warn!(
                    sub = %sub.id,
                    extractor = %sub.extractor_id,
                    error_kind = store_error_kind(&e),
                    "job queue full; rescheduling subscription without counting failure"
                );
                let next_due_at = next_due(finished_at, 60, self.min_interval_secs());
                self.store
                    .mark_ran(
                        sub.id,
                        sub.cursor.as_deref(),
                        None,
                        next_due_at,
                        sub.fail_count,
                        true,
                    )
                    .await?;
                Ok(())
            }
            Err(e) => self.fail(sub, finished_at, &e).await,
        }
    }

    async fn poll(&self, sub: &Subscription) -> Result<Poll, PollError> {
        let url = url::Url::parse(&sub.source_ref)
            .map_err(|e| ExtractError::Failed(format!("订阅地址无效: {e}")))?;
        let extractor = self
            .extractors
            .by_id(&sub.extractor_id)
            .ok_or(PollError::NoExtractor)?;
        let FeedPage { title, entries } = self.fetch(extractor.as_ref(), sub, url).await?;
        let title = title
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        if !self.store.subscription_exists(sub.id).await? {
            return Ok(Poll::Pushed { queued: 0, title });
        }

        // `cursor` is only set after the first successful poll.
        let first_run = sub.cursor.is_none();
        let mut batch_keys = HashSet::new();
        let mut unseen = Vec::new();
        for entry in entries {
            if batch_keys.insert(entry.key.clone())
                && !self.store.is_seen(sub.id, &entry.key).await?
            {
                unseen.push(entry);
            }
        }
        if first_run {
            for entry in &unseen {
                self.store.insert_if_new(sub.id, &entry.key).await?;
            }
            return Ok(Poll::Initialized {
                entries: unseen.len(),
                title,
            });
        }
        // Entries arrive newest first; push the newest few, oldest of them first.
        let push_limit = self.settings.push_limit.max(1);
        let overflow = if unseen.len() > push_limit {
            debug!(
                sub = %sub.id,
                extractor = %sub.extractor_id,
                skipped = unseen.len() - push_limit,
                "subscription push limit reached"
            );
            unseen.split_off(push_limit)
        } else {
            Vec::new()
        };
        unseen.reverse();
        for entry in &unseen {
            self.queue
                .enqueue_url(
                    sub.chat_id,
                    sub.user_id,
                    entry.url.clone(),
                    sub.raw_args.clone(),
                    FeedItemOrigin {
                        subscription_id: sub.id,
                        item_key: entry.key.clone(),
                    },
                )
                .await
                .map_err(PollError::Enqueue)?;
            self.store.insert_if_new(sub.id, &entry.key).await?;
        }
        for entry in &overflow {
            self.store.insert_if_new(sub.id, &entry.key).await?;
        }
        Ok(Poll::Pushed {
            queued: unseen.len(),
            title,
        })
    }

    async fn fetch(
        &self,
        extractor: &dyn Extractor,
        sub: &Subscription,
        url: url::Url,
    ) -> Result<FeedPage, PollError> {
        let saved = load_subscription_options(
            self.store.as_ref(),
            extractor.id(),
            sub.user_id,
            sub.chat_id,
        )
        .await?;
        let (tokens, _) = split_option_tokens(&sub.raw_args);
        let options = extractor
            .resolve_options(&saved, &tokens)
            .map_err(ExtractError::from)?;
        let credential = self.store.resolve(extractor.id(), sub.user_id).await?;
        let req = ExtractRequest {
            url,
            options,
            credential,
            requester: RequesterInfo {
                user_id: sub.user_id,
                chat_id: sub.chat_id,
            },
        };
        tokio::time::timeout(
            self.settings.poll_timeout,
            extractor.feed_page(&self.ctx, &req),
        )
        .await
        .map_err(|_| PollError::Timeout)?
        .map_err(PollError::from)
    }

    /// Re-verify a stored credential after `AuthRequired` so `/accounts` stays
    /// accurate, refreshing it or falling back to a valid global credential when
    /// possible before pausing the subscription.
    async fn handle_auth_required(
        &self,
        sub: &Subscription,
        now: OffsetDateTime,
    ) -> Result<(), StoreError> {
        if let Some((meta, cred)) = self
            .store
            .resolve_entry(&sub.extractor_id, sub.user_id)
            .await?
            && let Some(extractor) = self.extractors.by_id(&sub.extractor_id)
            && let Some(auth) = extractor.auth()
            && let Ok(Ok(status)) =
                tokio::time::timeout(self.settings.poll_timeout, AuthProvider::check(auth, &cred))
                    .await
            && status.needs_login()
        {
            if let Ok(Ok(Some(fresh))) = tokio::time::timeout(
                self.settings.poll_timeout,
                AuthProvider::refresh(auth, &cred),
            )
            .await
            {
                let _ = self
                    .store
                    .update_status(
                        &meta.extractor_id,
                        meta.scope,
                        meta.scope_id,
                        Some(meta.id),
                        CredentialStatus::Valid,
                        Some(&fresh),
                    )
                    .await?;
                self.store
                    .mark_ran(
                        sub.id,
                        sub.cursor.as_deref(),
                        None,
                        now,
                        sub.fail_count,
                        true,
                    )
                    .await?;
                return Ok(());
            }
            let _ = self
                .store
                .update_status(
                    &meta.extractor_id,
                    meta.scope,
                    meta.scope_id,
                    Some(meta.id),
                    status,
                    None,
                )
                .await;
            if meta.scope == Scope::User
                && self
                    .store
                    .resolve(&sub.extractor_id, sub.user_id)
                    .await?
                    .is_some()
            {
                self.store
                    .mark_ran(
                        sub.id,
                        sub.cursor.as_deref(),
                        None,
                        now,
                        sub.fail_count,
                        true,
                    )
                    .await?;
                return Ok(());
            }
        }
        self.pause_for_login(sub).await
    }

    /// A missing or expired login is not the source's fault: pause without
    /// counting a failure, tell the chat once, and let the next saved login
    /// resume it (`SubscriptionRepo::resume_after_login`).
    async fn pause_for_login(&self, sub: &Subscription) -> Result<(), StoreError> {
        if !self.store.pause_for_login(sub.id).await? {
            return Ok(());
        }
        info!(sub = %sub.id, extractor = %sub.extractor_id, "subscription paused for login");
        let name = self
            .extractors
            .by_id(&sub.extractor_id)
            .map(|e| e.display_name().to_string())
            .unwrap_or_else(|| sub.extractor_id.clone());
        let _ = self
            .publisher
            .publish_text(
                sub.chat_id,
                &format!(
                    "订阅 {} 需要 {name} 登录，已暂停。订阅者私聊发送 /login {} 后会自动恢复。",
                    sub.source_ref, sub.extractor_id
                ),
            )
            .await;
        Ok(())
    }

    async fn fail(
        &self,
        sub: &Subscription,
        now: OffsetDateTime,
        err: &PollError,
    ) -> Result<(), StoreError> {
        let fail_count = sub.fail_count.saturating_add(1);
        let enabled = fail_count < self.settings.max_fail_count;
        let backoff = self
            .base_interval_secs()
            .saturating_mul(2i64.pow(fail_count.clamp(0, 6) as u32));
        let next_due_at = next_due(now, backoff, self.min_interval_secs());
        self.store
            .mark_ran(
                sub.id,
                sub.cursor.as_deref(),
                None,
                next_due_at,
                fail_count,
                enabled,
            )
            .await?;
        if enabled {
            warn!(
                sub = %sub.id,
                extractor = %sub.extractor_id,
                error_kind = err.kind(),
                fail_count,
                %next_due_at,
                "subscription poll failed; retry scheduled"
            );
        } else {
            warn!(
                sub = %sub.id,
                extractor = %sub.extractor_id,
                error_kind = err.kind(),
                fail_count,
                "subscription disabled after repeated failures"
            );
            let _ = self
                .publisher
                .publish_text(
                    sub.chat_id,
                    &format!(
                        "订阅 {} 连续失败 {fail_count} 次，已自动停用：{err}\n用 /unsub {} 删除后可重新订阅。",
                        sub.source_ref, sub.id
                    ),
                )
                .await;
        }
        Ok(())
    }

    async fn check_credentials(&self, cancel: &CancellationToken) -> Result<(), StoreError> {
        let before = sub_duration_clamped(
            OffsetDateTime::now_utc(),
            self.settings.credential_check_interval,
        );
        let due = self.store.due_for_check(before).await?;
        if !due.is_empty() {
            debug!(credentials = due.len(), "checking due credentials");
        }
        for (meta, cred) in due {
            if cancel.is_cancelled() {
                break;
            }
            let Some(extractor) = self.extractors.by_id(&meta.extractor_id) else {
                continue;
            };
            let Some(auth) = extractor.auth() else {
                continue;
            };
            let check_res =
                tokio::time::timeout(self.settings.poll_timeout, AuthProvider::check(auth, &cred))
                    .await;
            let (status, refreshed) = match check_res {
                Ok(Ok(status)) if status.needs_login() => {
                    match tokio::time::timeout(
                        self.settings.poll_timeout,
                        AuthProvider::refresh(auth, &cred),
                    )
                    .await
                    {
                        Ok(Ok(Some(fresh))) => (CredentialStatus::Valid, Some(fresh)),
                        _ => (status, None),
                    }
                }
                // Unknown is inconclusive (network, upstream error): keep the
                // stored status and try again after the next interval.
                Ok(Ok(CredentialStatus::Unknown)) => (meta.status, None),
                Ok(Ok(status)) => (status, None),
                Ok(Err(_)) => {
                    warn!(
                        extractor = extractor.id(),
                        "credential check failed; preserving previous status"
                    );
                    (meta.status, None)
                }
                Err(_) => {
                    warn!(
                        extractor = extractor.id(),
                        "credential check timed out; preserving previous status"
                    );
                    (meta.status, None)
                }
            };
            let updated = match self
                .store
                .update_status(
                    &meta.extractor_id,
                    meta.scope,
                    meta.scope_id,
                    Some(meta.id),
                    status,
                    refreshed.as_ref(),
                )
                .await
            {
                Ok(updated) => updated,
                Err(e) => {
                    warn!(
                        extractor = extractor.id(),
                        error_kind = store_error_kind(&e),
                        "failed to store credential check status"
                    );
                    continue;
                }
            };
            if !updated {
                debug!(
                    extractor = extractor.id(),
                    "credential changed concurrently; skipping status update"
                );
                continue;
            }
            if status != meta.status || refreshed.is_some() {
                debug!(
                    extractor = extractor.id(),
                    status = status.as_str(),
                    refreshed = refreshed.is_some(),
                    "updated credential status"
                );
            }
            if refreshed.is_some() {
                let _ = self
                    .store
                    .resume_after_login(
                        &meta.extractor_id,
                        (meta.scope == Scope::User).then_some(meta.scope_id),
                        OffsetDateTime::now_utc(),
                    )
                    .await;
            }
            if status.needs_login() {
                self.notify_invalid(&meta).await;
            }
        }
        Ok(())
    }

    async fn notify_invalid(&self, meta: &StoredCredentialMeta) {
        let name = self
            .extractors
            .by_id(&meta.extractor_id)
            .map(|e| e.display_name().to_string())
            .unwrap_or_else(|| meta.extractor_id.clone());
        let recipients = match meta.scope {
            // A user's private chat id equals their user id. `Chat` is a
            // legacy scope that is no longer created or resolved.
            Scope::User | Scope::Chat => vec![meta.scope_id],
            Scope::Global => self.settings.admin_ids.clone(),
        };
        let scope_note = if meta.scope == Scope::Global {
            "全局"
        } else {
            ""
        };
        let text = format!(
            "{name} 的{scope_note}登录凭据已失效，请私聊 /login {} 重新登录。",
            meta.extractor_id
        );
        for chat in recipients {
            if self.publisher.publish_text(chat, &text).await.is_err() {
                warn!(extractor = %meta.extractor_id, "failed to notify invalid credential");
            }
        }
    }

    async fn prune_jobs(&self) {
        let cutoff = sub_duration_clamped(OffsetDateTime::now_utc(), self.settings.job_retention);
        match self.store.prune_finished(cutoff).await {
            Ok(0) => {}
            Ok(n) => info!(deleted = n, "pruned finished jobs"),
            Err(e) => warn!(error_kind = store_error_kind(&e), "prune jobs failed"),
        }
    }
}

fn sub_duration_clamped(now: OffsetDateTime, d: Duration) -> OffsetDateTime {
    const MAX_SECS: u64 = 100 * 365 * 86_400;
    let secs = d.as_secs().min(MAX_SECS) as i64;
    now.checked_sub(TimeDuration::seconds(secs))
        .unwrap_or(OffsetDateTime::UNIX_EPOCH)
}

fn next_due(now: OffsetDateTime, secs: i64, min_secs: i64) -> OffsetDateTime {
    const MAX_INTERVAL_SECS: i64 = 30 * 86_400;
    let floor = min_secs.clamp(1, MAX_INTERVAL_SECS);
    let clamped = secs.clamp(floor, MAX_INTERVAL_SECS);
    now.checked_add(TimeDuration::seconds(clamped))
        .unwrap_or(now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use feedbot_core::{
        FeedEntry, HttpClient, HttpRequest, HttpResponse, MediaError, OptionDef, OptionKind,
        OptionSpec, OptionValue, OptionValues, PublishError, SeenRepo, SettingsRepo,
        SubscriptionRepo, Ytdlp, YtdlpSpec,
    };
    use feedbot_store::SqliteStore;
    use serde_json::Value;
    use std::path::Path;
    use std::sync::Mutex;
    use url::Url;
    use uuid::Uuid;

    const CHAT: i64 = 10;
    const USER: i64 = 20;

    const FAKE_SPEC: OptionSpec = OptionSpec {
        options: &[OptionDef {
            name: "sp",
            aliases: &[],
            kind: OptionKind::Flag,
            default: None,
            affects_output: false,
            desc: "spoiler",
        }],
    };

    /// What the fake source returns on the next poll.
    enum Source {
        Entries(Vec<u32>),
        NeedsLogin,
        Broken,
    }

    struct FakeExtractor {
        source: Mutex<Source>,
        title: Mutex<Option<String>>,
        last_options: Mutex<Option<OptionValues>>,
    }

    #[async_trait::async_trait]
    impl Extractor for FakeExtractor {
        fn meta(&self) -> feedbot_core::SiteMeta {
            feedbot_core::SiteMeta {
                id: "fake",
                name: "Fake",
                aliases: &[],
                priority: 0,
                kinds: &[],
                examples: &[],
                feed_examples: &[],
            }
        }
        fn matches(&self, _url: &Url) -> bool {
            true
        }
        fn options(&self) -> &'static OptionSpec {
            &FAKE_SPEC
        }
        async fn feed_page(
            &self,
            ctx: &ExtractCtx,
            req: &ExtractRequest,
        ) -> Result<FeedPage, ExtractError> {
            let entries = self.feed(ctx, req).await?;
            let title = self.title.lock().unwrap().clone();
            Ok(FeedPage { title, entries })
        }
        async fn feed(
            &self,
            _ctx: &ExtractCtx,
            req: &ExtractRequest,
        ) -> Result<Vec<FeedEntry>, ExtractError> {
            *self.last_options.lock().unwrap() = Some(req.options.clone());
            match &*self.source.lock().unwrap() {
                // Newest first, like real feeds.
                Source::Entries(ids) => Ok(ids
                    .iter()
                    .map(|id| FeedEntry {
                        key: id.to_string(),
                        url: Url::parse(&format!("https://example.com/{id}")).unwrap(),
                    })
                    .collect()),
                Source::NeedsLogin => Err(ExtractError::AuthRequired("fake".into())),
                Source::Broken => Err(ExtractError::Failed("broken".into())),
            }
        }
        async fn extract(
            &self,
            _ctx: &ExtractCtx,
            _req: &ExtractRequest,
        ) -> Result<feedbot_core::Extracted, ExtractError> {
            Err(ExtractError::Unsupported)
        }
    }

    struct Lookup(Arc<FakeExtractor>);

    impl ExtractorLookup for Lookup {
        fn by_id(&self, id: &str) -> Option<Arc<dyn Extractor>> {
            (id == "fake").then(|| self.0.clone() as Arc<dyn Extractor>)
        }
    }

    /// Records pushed URLs; refuses everything after `capacity` pushes.
    struct FakeQueue {
        pushed: Mutex<Vec<String>>,
        capacity: Mutex<usize>,
    }

    #[async_trait::async_trait]
    impl WorkEnqueue for FakeQueue {
        async fn enqueue_url(
            &self,
            _chat_id: i64,
            _user_id: i64,
            url: Url,
            _raw_args: String,
            _origin: FeedItemOrigin,
        ) -> Result<Uuid, StoreError> {
            let mut pushed = self.pushed.lock().unwrap();
            if pushed.len() >= *self.capacity.lock().unwrap() {
                return Err(StoreError::Db("queue full".into()));
            }
            pushed.push(url.path().trim_start_matches('/').to_string());
            Ok(Uuid::new_v4())
        }
    }

    #[derive(Default)]
    struct FakePublisher(Mutex<Vec<String>>);

    #[async_trait::async_trait]
    impl Publisher for FakePublisher {
        async fn publish_text(&self, _chat_id: i64, text: &str) -> Result<(), PublishError> {
            self.0.lock().unwrap().push(text.to_string());
            Ok(())
        }
    }

    /// The fake extractor never touches HTTP or yt-dlp.
    struct NoTools;

    #[async_trait::async_trait]
    impl HttpClient for NoTools {
        async fn fetch(&self, _req: HttpRequest) -> Result<HttpResponse, ExtractError> {
            Err(ExtractError::Unsupported)
        }
    }

    #[async_trait::async_trait]
    impl Ytdlp for NoTools {
        async fn probe_json(&self, _: &Url, _: Option<&str>) -> Result<Value, MediaError> {
            Err(MediaError::MissingYtdlp)
        }
        async fn probe_playlist(
            &self,
            _: &Url,
            _: Option<&str>,
            _: u32,
        ) -> Result<Value, MediaError> {
            Err(MediaError::MissingYtdlp)
        }
        async fn download(&self, _: &Url, _: &Path, _: &YtdlpSpec) -> Result<(), MediaError> {
            Err(MediaError::MissingYtdlp)
        }
    }

    struct Harness {
        _dir: tempfile::TempDir,
        store: Arc<SqliteStore>,
        source: Arc<FakeExtractor>,
        queue: Arc<FakeQueue>,
        publisher: Arc<FakePublisher>,
        scheduler: FeedScheduler,
        sub: Uuid,
    }

    impl Harness {
        async fn new(push_limit: usize, max_fail_count: i32) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(
                SqliteStore::connect(&dir.path().join("t.db"), &"11".repeat(32))
                    .await
                    .unwrap(),
            );
            let source = Arc::new(FakeExtractor {
                source: Mutex::new(Source::Entries(Vec::new())),
                title: Mutex::new(None),
                last_options: Mutex::new(None),
            });
            let queue = Arc::new(FakeQueue {
                pushed: Mutex::new(Vec::new()),
                capacity: Mutex::new(usize::MAX),
            });
            let publisher = Arc::new(FakePublisher::default());
            let tools = Arc::new(NoTools);
            let scheduler = FeedScheduler::new(
                store.clone(),
                queue.clone(),
                Arc::new(Lookup(source.clone())),
                publisher.clone(),
                ExtractCtx::new(tools.clone(), tools),
                FeedSettings {
                    tick: Duration::from_secs(1),
                    sub_interval: Duration::from_secs(3600),
                    max_fail_count,
                    push_limit,
                    poll_concurrency: 2,
                    poll_timeout: Duration::from_secs(5),
                    credential_check_interval: Duration::from_secs(3600),
                    job_retention: Duration::from_secs(3600),
                    admin_ids: Vec::new(),
                },
            );
            let sub = Subscription {
                id: Uuid::new_v4(),
                chat_id: CHAT,
                user_id: USER,
                extractor_id: "fake".into(),
                source_ref: "https://example.com/feed".into(),
                title: None,
                raw_args: String::new(),
                cursor: None,
                interval_secs: 3600,
                enabled: true,
                next_due_at: OffsetDateTime::now_utc(),
                fail_count: 0,
                needs_login: false,
            };
            store.insert_subscription(&sub).await.unwrap();
            Self {
                _dir: dir,
                store,
                source,
                queue,
                publisher,
                scheduler,
                sub: sub.id,
            }
        }

        fn set_source(&self, source: Source) {
            *self.source.source.lock().unwrap() = source;
        }

        async fn state(&self) -> Subscription {
            let list = self.store.list_for_chat(CHAT).await.unwrap();
            list.into_iter().find(|s| s.id == self.sub).unwrap()
        }

        /// Poll now, as if the subscription's next due time had passed.
        async fn tick(&self) {
            let s = self.state().await;
            let past = OffsetDateTime::now_utc() - TimeDuration::seconds(1);
            self.store
                .mark_ran(
                    s.id,
                    s.cursor.as_deref(),
                    None,
                    past,
                    s.fail_count,
                    s.enabled,
                )
                .await
                .unwrap();
            self.scheduler.poll_due().await.unwrap();
        }

        fn pushed(&self) -> Vec<String> {
            self.queue.pushed.lock().unwrap().clone()
        }

        fn notices(&self) -> Vec<String> {
            self.publisher.0.lock().unwrap().clone()
        }
    }

    #[tokio::test]
    async fn first_poll_only_records_then_pushes_newest_oldest_first() {
        let h = Harness::new(2, 8).await;
        h.set_source(Source::Entries(vec![3, 2, 1]));
        h.tick().await;
        assert!(h.pushed().is_empty(), "history is not pushed");
        assert_eq!(h.state().await.cursor.as_deref(), Some(CURSOR_READY));

        // Three new entries, push_limit 2: the newest two, oldest of them first.
        h.set_source(Source::Entries(vec![6, 5, 4, 3, 2, 1]));
        h.tick().await;
        assert_eq!(h.pushed(), ["5", "6"]);

        // Entry 4 was over the limit: marked seen, not pushed later.
        h.tick().await;
        assert_eq!(h.pushed(), ["5", "6"]);
    }

    #[tokio::test]
    async fn full_queue_retries_unpushed_entries() {
        let h = Harness::new(10, 8).await;
        h.set_source(Source::Entries(vec![1]));
        h.tick().await;

        h.set_source(Source::Entries(vec![3, 2, 1]));
        *h.queue.capacity.lock().unwrap() = 1;
        h.tick().await;
        assert_eq!(h.pushed(), ["2"]);
        let state = h.state().await;
        assert_eq!(state.fail_count, 0);
        assert!(state.enabled);

        *h.queue.capacity.lock().unwrap() = usize::MAX;
        h.tick().await;
        assert_eq!(h.pushed(), ["2", "3"]);
        assert_eq!(h.state().await.fail_count, 0);
    }

    #[tokio::test]
    async fn deleted_subscription_skips_push_and_seen() {
        let h = Harness::new(10, 8).await;
        let sub = h.state().await;
        assert!(h.store.delete_subscription(sub.id, CHAT).await.unwrap());
        h.set_source(Source::Entries(vec![5, 4]));
        h.scheduler.poll_and_record(&sub).await.unwrap();
        assert!(h.pushed().is_empty());
        assert!(!h.store.is_seen(sub.id, "5").await.unwrap());
    }

    #[tokio::test]
    async fn needs_login_pauses_without_failing() {
        let h = Harness::new(10, 2).await;
        h.set_source(Source::NeedsLogin);
        h.tick().await;
        let state = h.state().await;
        assert!(state.needs_login && state.enabled);
        assert_eq!(state.fail_count, 0);
        assert_eq!(h.notices().len(), 1);
        assert!(h.notices()[0].contains("/login fake"));

        // Paused: not polled again, no second notice.
        h.tick().await;
        assert_eq!(h.notices().len(), 1);

        let now = OffsetDateTime::now_utc();
        assert_eq!(
            h.store
                .resume_after_login("fake", Some(USER), now)
                .await
                .unwrap(),
            1
        );
        h.set_source(Source::Entries(vec![1]));
        h.scheduler.poll_due().await.unwrap();
        assert!(!h.state().await.needs_login);
    }

    #[tokio::test]
    async fn repeated_failures_disable_and_notify_once() {
        let h = Harness::new(10, 2).await;
        h.set_source(Source::Broken);
        h.tick().await;
        let state = h.state().await;
        assert!(state.enabled);
        assert_eq!(state.fail_count, 1);
        assert!(state.next_due_at > OffsetDateTime::now_utc() + TimeDuration::seconds(3600));
        assert!(h.notices().is_empty());

        h.tick().await;
        assert!(!h.state().await.enabled);
        assert_eq!(h.notices().len(), 1);
        assert!(h.notices()[0].contains("已自动停用"));
    }

    #[tokio::test]
    async fn full_queue_does_not_mark_overflow_seen_when_enqueue_fails() {
        let h = Harness::new(2, 8).await;
        h.set_source(Source::Entries(vec![1]));
        h.tick().await;

        h.set_source(Source::Entries(vec![5, 4, 3, 2, 1]));
        *h.queue.capacity.lock().unwrap() = 0;
        h.tick().await;
        assert!(h.pushed().is_empty());
        assert!(!h.store.is_seen(h.sub, "2").await.unwrap());
        assert!(!h.store.is_seen(h.sub, "3").await.unwrap());
        assert!(!h.store.is_seen(h.sub, "4").await.unwrap());
        assert!(!h.store.is_seen(h.sub, "5").await.unwrap());

        *h.queue.capacity.lock().unwrap() = usize::MAX;
        h.tick().await;
        assert_eq!(h.pushed(), ["4", "5"]);
        assert!(h.store.is_seen(h.sub, "2").await.unwrap());
        assert!(h.store.is_seen(h.sub, "3").await.unwrap());
    }

    #[tokio::test]
    async fn group_subscription_uses_chat_options_only_and_ignores_creator_personal_options() {
        let h = Harness::new(10, 8).await;
        let mut user_opts = OptionValues::new();
        user_opts.insert("sp", OptionValue::Flag(true));
        h.store
            .set_platform(Scope::User, USER, "fake", &user_opts)
            .await
            .unwrap();

        let mut chat_opts = OptionValues::new();
        chat_opts.insert("sp", OptionValue::Flag(false));
        h.store
            .set_platform(Scope::Chat, CHAT, "fake", &chat_opts)
            .await
            .unwrap();

        h.set_source(Source::Entries(vec![1]));
        h.tick().await;
        let seen_opts = h.source.last_options.lock().unwrap().clone().unwrap();
        assert_eq!(seen_opts.get("sp"), Some(&OptionValue::Flag(false)));
    }

    #[tokio::test]
    async fn configured_sub_interval_overrides_stored_row_interval() {
        let mut h = Harness::new(10, 8).await;
        h.scheduler.settings.sub_interval = Duration::from_secs(45);
        h.scheduler.settings.tick = Duration::from_secs(30);
        h.set_source(Source::Entries(vec![1]));
        let before = OffsetDateTime::now_utc();
        h.tick().await;
        let due = h.state().await.next_due_at;
        assert!(due >= before + TimeDuration::seconds(44));
        assert!(due <= before + TimeDuration::seconds(60));
    }

    #[tokio::test]
    async fn poll_syncs_and_preserves_subscription_title() {
        let h = Harness::new(10, 8).await;
        *h.source.title.lock().unwrap() = Some("  某UP主  ".into());
        h.set_source(Source::Entries(vec![1]));
        h.tick().await;
        assert_eq!(h.state().await.title.as_deref(), Some("某UP主"));

        // Transient failure must not wipe out the known title.
        h.set_source(Source::Broken);
        h.tick().await;
        assert_eq!(h.state().await.title.as_deref(), Some("某UP主"));
    }
}
