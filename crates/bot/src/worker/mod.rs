//! Job pipeline: extract → prepare (download/process) → deliver (upload),
//! with retries, cancellation checks, and the Telegram `file_id` cache.

mod deliver;
mod prepare;
mod presence;

use crate::app::{App, TELEGRAM_CLOUD_MAX_UPLOAD_BYTES};
use crate::queue::QueuedJob;
use deliver::{
    Outgoing, Post, Target, cache_entry, deliver, finish_delivery, send_page_link, send_text_post,
};
use feedbot_core::extract::{ExtractRequest, Extracted, MediaKind, MediaSource, RequesterInfo};
use feedbot_core::job::MediaCacheEntry;
use feedbot_core::options::{OptionSpec, OptionValue, OptionValues, split_option_tokens};
use feedbot_core::{
    AuthProvider, ExtractError, JobState, MediaError, StoreError, load_saved_options,
    load_subscription_options,
};
use prepare::prepare_all;
use presence::Presence;
use std::sync::Arc;
use std::time::Duration;
use teloxide::RequestError;
use teloxide::types::{ChatAction, ChatId, MessageId, ReplyParameters};
use tokio::sync::{Semaphore, mpsc};
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, debug, error, info, warn};

/// The job was cancelled (`/cancel`) or finished elsewhere; stop silently.
#[derive(Debug, thiserror::Error)]
#[error("任务已取消")]
struct JobCancelled;

/// Run at most `max_jobs` jobs at once. A slot is taken before a job is
/// received, so while all slots are busy jobs wait in the bounded channel and
/// `JobQueue::submit` reports a full queue instead of piling up tasks.
pub async fn run_worker_pool(
    app: Arc<App>,
    mut rx: mpsc::Receiver<QueuedJob>,
    max_jobs: usize,
    cancel: CancellationToken,
) {
    let slots = Arc::new(Semaphore::new(max_jobs.max(1)));
    let mut tasks = tokio::task::JoinSet::new();
    loop {
        while tasks.try_join_next().is_some() {}
        let permit = tokio::select! {
            _ = cancel.cancelled() => break,
            permit = slots.clone().acquire_owned() => match permit {
                Ok(permit) => permit,
                Err(_) => break,
            },
        };
        let job = tokio::select! {
            _ = cancel.cancelled() => break,
            job = rx.recv() => match job {
                Some(job) => job,
                None => break,
            },
        };
        let app = app.clone();
        let job_cancel = cancel.clone();
        let span = tracing::info_span!("job", job_id = %job.id);
        tasks.spawn(
            async move {
                let _permit = permit;
                if process_job(app, job, job_cancel).await.is_err() {
                    error!("failed to save final job state");
                }
            }
            .instrument(span),
        );
    }
    while tasks.join_next().await.is_some() {}
}

async fn process_job(
    app: Arc<App>,
    job: QueuedJob,
    cancel: CancellationToken,
) -> anyhow::Result<()> {
    let mut presence = Presence::new(app.bot.clone(), ChatId(job.chat_id), job.message_id);
    let max_attempts = app.pipeline.max_attempts.max(1);
    let mut attempt = 1;
    let err = loop {
        app.store.bump_attempt(job.id).await.ok();
        match run_once(&app, &job, &mut presence).await {
            Ok(()) => {
                app.store.set_state(job.id, JobState::Done, None).await?;
                info!(attempt, "job completed");
                presence.stop().await;
                return Ok(());
            }
            Err(e) if e.is::<JobCancelled>() => {
                info!("job cancelled");
                presence.stop().await;
                return Ok(());
            }
            Err(e) if is_retryable(&e) && attempt < max_attempts => {
                let delay = Duration::from_secs(2u64.pow(attempt.min(6)));
                warn!(
                    attempt,
                    max_attempts,
                    delay_secs = delay.as_secs(),
                    cause = job_failure_kind(&e),
                    "retrying job"
                );
                presence.stop_refresh();
                tokio::select! {
                    _ = cancel.cancelled() => {
                        presence.stop().await;
                        return Ok(());
                    }
                    _ = tokio::time::sleep(delay) => {}
                }
                attempt += 1;
            }
            Err(e) => break e,
        }
    };
    if let Some(ExtractError::Filtered(reason)) = err.downcast_ref::<ExtractError>() {
        if job.message_id == 0 {
            let _ = app.store.set_state(job.id, JobState::Done, None).await;
            presence.stop().await;
        } else {
            let _ = app
                .store
                .set_state(job.id, JobState::Cancelled, Some(reason))
                .await;
            presence.fail(&format!("已按参数跳过：{reason}")).await;
        }
        return Ok(());
    }
    if let Some(origin) = &job.feed_origin {
        if matches!(
            err.downcast_ref::<ExtractError>(),
            Some(ExtractError::Failed(msg)) if msg == "尚未开播"
        ) {
            if app
                .store
                .subscription_exists(origin.subscription_id)
                .await
                .unwrap_or(false)
            {
                let _ = app
                    .store
                    .forget_seen(origin.subscription_id, &origin.item_key)
                    .await;
            }
            let _ = app
                .store
                .set_state(job.id, JobState::Cancelled, Some("upcoming"))
                .await;
            presence.stop().await;
            return Ok(());
        }
        if let Some(ExtractError::AuthRequired(platform_id)) = err.downcast_ref::<ExtractError>() {
            if let Ok(Some((meta, cred))) = app.store.resolve_entry(platform_id, job.user_id).await
                && let Some(ext) = app.registry.by_id(platform_id)
                && let Some(provider) = ext.auth()
                && let Ok(Ok(status)) = tokio::time::timeout(
                    Duration::from_secs(30),
                    AuthProvider::check(provider, &cred),
                )
                .await
                && status.needs_login()
            {
                let _ = app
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
            }
            let exists = app
                .store
                .subscription_exists(origin.subscription_id)
                .await
                .unwrap_or(false);
            let failure = job_failure_message(&err, attempt);
            let still_running = app
                .store
                .set_state(job.id, JobState::Failed, Some(&failure))
                .await?;
            if exists {
                let _ = app
                    .store
                    .forget_seen(origin.subscription_id, &origin.item_key)
                    .await;
                let newly_paused = app
                    .store
                    .pause_for_login(origin.subscription_id)
                    .await
                    .unwrap_or(false);
                if still_running && newly_paused {
                    let name = app
                        .registry
                        .by_id(platform_id)
                        .map(|e| e.display_name().to_string())
                        .unwrap_or_else(|| platform_id.clone());
                    presence
                        .fail(&format!(
                            "订阅推送 {} 需要 {name} 登录，已暂停该订阅。订阅者私聊发送 /login {platform_id} 后会自动恢复并补推。",
                            job.url
                        ))
                        .await;
                } else {
                    presence.stop().await;
                }
                return Ok(());
            }
        }
    }
    let failure = job_failure_message(&err, attempt);
    let still_running = app
        .store
        .set_state(job.id, JobState::Failed, Some(&failure))
        .await?;
    if still_running {
        let notice = if job.message_id == 0 {
            format!("订阅推送失败（{}）：{failure}", job.url)
        } else {
            format!("失败：{failure}")
        };
        presence.fail(&notice).await;
    } else {
        presence.stop().await;
    }
    Ok(())
}

fn job_failure_message(error: &anyhow::Error, attempt: u32) -> String {
    let Some(RequestError::Network(source)) = error.downcast_ref::<RequestError>() else {
        warn!(attempt, cause = job_failure_kind(error), "job failed");
        return error.to_string();
    };
    let (cause, message) = if source.is_connect() {
        ("connect", "无法连接 Telegram Bot API")
    } else if source.is_timeout() {
        ("timeout", "请求 Telegram Bot API 超时")
    } else if source.is_body() {
        ("body", "向 Telegram Bot API 发送数据失败")
    } else {
        ("transport", "请求 Telegram Bot API 时发生网络错误")
    };
    let io_kind = error.chain().find_map(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .map(std::io::Error::kind)
    });
    warn!(
        attempt,
        cause,
        timed_out = source.is_timeout(),
        ?io_kind,
        "Telegram Bot API request failed"
    );
    message.into()
}

fn job_failure_kind(error: &anyhow::Error) -> &'static str {
    if let Some(error) = error.downcast_ref::<ExtractError>() {
        return match error {
            ExtractError::NoExtractor => "no_extractor",
            ExtractError::AuthRequired(_) => "authentication_required",
            ExtractError::Network(_) => "extract_network",
            ExtractError::Failed(_) => "extract_failed",
            ExtractError::Options(_) => "extract_options",
            ExtractError::Filtered(_) => "filtered",
            ExtractError::Unsupported => "unsupported_link",
        };
    }
    if let Some(error) = error.downcast_ref::<MediaError>() {
        return media_failure_kind(error);
    }
    if error.is::<RequestError>() {
        "telegram_request"
    } else if error.is::<StoreError>() {
        "store"
    } else {
        "unexpected"
    }
}

fn media_failure_kind(error: &MediaError) -> &'static str {
    match error {
        MediaError::MissingBinary => "missing_ffmpeg",
        MediaError::Ffmpeg(_) => "ffmpeg",
        MediaError::MissingYtdlp => "missing_yt_dlp",
        MediaError::Ytdlp(_) => "yt_dlp",
        MediaError::Download(_) => "download",
        MediaError::TooLarge(_) => "download_size_limit",
        MediaError::Io(_) => "media_io",
    }
}

fn is_retryable(err: &anyhow::Error) -> bool {
    if let Some(e) = err.downcast_ref::<ExtractError>() {
        return e.retryable();
    }
    matches!(
        err.downcast_ref::<MediaError>(),
        Some(MediaError::Download(_))
    )
}

/// Record progress; aborts the run when the job was cancelled meanwhile.
async fn advance(app: &App, job: &QueuedJob, state: JobState) -> anyhow::Result<()> {
    if app.store.set_state(job.id, state, None).await? {
        info!(stage = state.as_str(), "job stage started");
        Ok(())
    } else {
        Err(JobCancelled.into())
    }
}

async fn run_once(app: &App, job: &QueuedJob, presence: &mut Presence) -> anyhow::Result<()> {
    advance(app, job, JobState::Extracting).await?;
    presence.set_action(ChatAction::Typing).await;

    let extract_permit = app.pipeline.extract_limit.acquire().await?;
    let url = app.registry.canonicalize(&job.url);
    let Some(extractor) = app.registry.match_url(&url) else {
        return Err(ExtractError::NoExtractor.into());
    };
    let (tokens, leftover) = split_option_tokens(&job.raw_args);
    if !leftover.is_empty() {
        warn!("ignored unrecognized option fragments");
    }
    let saved = if job.message_id == 0 {
        load_subscription_options(app.store.as_ref(), extractor.id(), job.user_id, job.chat_id)
            .await?
    } else {
        load_saved_options(app.store.as_ref(), extractor.id(), job.user_id, job.chat_id).await?
    };
    let options = extractor.resolve_options(&saved, &tokens)?;
    let credential = app.store.resolve(extractor.id(), job.user_id).await?;
    let has_cred = credential.is_some();
    let req = ExtractRequest {
        url,
        options: options.clone(),
        credential,
        requester: RequesterInfo {
            user_id: job.user_id,
            chat_id: job.chat_id,
        },
    };
    // Extraction always runs, even on a cache hit: it doubles as the access
    // check (login, deletion) and refreshes caption metadata.
    debug!(platform = extractor.id(), "requesting metadata");
    let mut extracted = extractor.extract(&app.pipeline.extract_ctx, &req).await?;
    drop(extract_permit);

    let spoiler = media_spoiler(&options, extracted.nsfw);
    let force_document = options.flag("doc");
    let silent = options.flag("silent");
    let present = extractor.present();
    let total_items = extracted.items.len();
    info!(
        platform = extractor.id(),
        items = total_items,
        "extraction completed"
    );
    let target = Target {
        bot: &app.bot,
        chat: ChatId(job.chat_id),
        reply: reply_params(job),
        silent,
    };

    if total_items == 0 {
        advance(app, job, JobState::Uploading).await?;
        return send_text_post(
            &target,
            Post {
                present,
                extracted: &extracted,
            },
        )
        .await;
    }

    let page_key = OptionValues::cache_key(
        extracted.canonical_url.as_str(),
        extractor.options(),
        &options,
    );
    let private_x = has_cred && extracted.extractor_id == "x";
    if !private_x
        && let Some(page) = app
            .pipeline
            .overflow
            .publish_page(&extracted, &page_key)
            .await
    {
        info!(items = total_items, "published as Telegraph page");
        advance(app, job, JobState::Uploading).await?;
        send_page_link(
            &target,
            Post {
                present,
                extracted: &extracted,
            },
            &page,
            spoiler,
        )
        .await?;
        return Ok(());
    }

    let initial_upload_bytes = app.pipeline.media.max_upload_bytes();
    let mut source_key = media_cache_key(
        &extracted,
        extractor.options(),
        &options,
        initial_upload_bytes,
        prepare::telegram_photo_max_bytes(&app.pipeline.media),
        has_cred,
        force_document,
    );
    if let Some(key) = source_key.as_deref() {
        let hits = app.store.get_cache_all(key).await?;
        if hits.len() == total_items {
            info!(items = hits.len(), "using cached Telegram files");
            advance(app, job, JobState::Uploading).await?;
            presence.set_action(upload_action(hits[0].kind)).await;
            let outgoing: Vec<Outgoing> = hits.iter().map(Outgoing::cached).collect();
            match deliver(
                app,
                &target,
                Post {
                    present,
                    extracted: &extracted,
                },
                &outgoing,
                spoiler,
            )
            .await
            {
                Ok((group_count, _)) => {
                    finish_delivery(
                        app,
                        &target,
                        Post {
                            present,
                            extracted: &extracted,
                        },
                        outgoing.len(),
                        total_items,
                        group_count,
                        &[],
                    )
                    .await?;
                    return Ok(());
                }
                Err(err) if is_invalid_file_id_error(&err.source) => {
                    warn!(
                        platform = extractor.id(),
                        sent_any = err.sent_any,
                        "cached Telegram file_id rejected; invalidating cache"
                    );
                    let _ = app.store.delete_cache(key).await;
                    if err.sent_any {
                        return Err(err.source);
                    }
                }
                Err(err) => return Err(err.source),
            }
        }
    }

    advance(app, job, JobState::Downloading).await?;
    let dir = tempfile::tempdir().map_err(|e| MediaError::Io(e.to_string()))?;
    let retry_items = (app.pipeline.media.max_upload_bytes() > TELEGRAM_CLOUD_MAX_UPLOAD_BYTES)
        .then(|| extracted.items.clone());
    let items = std::mem::take(&mut extracted.items);
    let (mut prepared, mut skipped) = prepare_all(app, items, dir.path(), force_document).await?;
    info!(
        prepared = prepared.len(),
        skipped = skipped.len(),
        "media preparation completed"
    );

    advance(app, job, JobState::Uploading).await?;
    presence
        .set_action(
            prepared
                .first()
                .map(|item| upload_action(item.kind))
                .unwrap_or(ChatAction::Typing),
        )
        .await;

    let mut outgoing: Vec<Outgoing> = prepared.iter().map(Outgoing::local).collect();
    let (group_count, sent) = match deliver(
        app,
        &target,
        Post {
            present,
            extracted: &extracted,
        },
        &outgoing,
        spoiler,
    )
    .await
    {
        Ok(res) => res,
        Err(err) if !err.sent_any && is_payload_too_large_error(&err.source) => {
            let Some(prev) = app
                .pipeline
                .media
                .clamp_max_upload_bytes(TELEGRAM_CLOUD_MAX_UPLOAD_BYTES)
            else {
                return Err(err.source);
            };
            let Some(items) = retry_items else {
                return Err(err.source);
            };
            warn!(
                previous_mib = prev / (1024 * 1024),
                new_mib = TELEGRAM_CLOUD_MAX_UPLOAD_BYTES / (1024 * 1024),
                "Telegram Bot API rejected upload with 413; lowering upload limit and retrying with compression"
            );
            let retry_dir = dir.path().join("retry-cloud-limit");
            tokio::fs::create_dir_all(&retry_dir)
                .await
                .map_err(|e| MediaError::Io(e.to_string()))?;
            let mut retry_extracted = extracted.clone();
            retry_extracted.items = items.clone();
            source_key = media_cache_key(
                &retry_extracted,
                extractor.options(),
                &options,
                app.pipeline.media.max_upload_bytes(),
                prepare::telegram_photo_max_bytes(&app.pipeline.media),
                has_cred,
                force_document,
            );
            advance(app, job, JobState::Downloading).await?;
            let (reprepared, reskipped) =
                prepare_all(app, items, &retry_dir, force_document).await?;
            prepared = reprepared;
            skipped = reskipped;
            advance(app, job, JobState::Uploading).await?;
            presence
                .set_action(
                    prepared
                        .first()
                        .map(|item| upload_action(item.kind))
                        .unwrap_or(ChatAction::Typing),
                )
                .await;
            outgoing = prepared.iter().map(Outgoing::local).collect();
            deliver(
                app,
                &target,
                Post {
                    present,
                    extracted: &extracted,
                },
                &outgoing,
                spoiler,
            )
            .await
            .map_err(|e| e.source)?
        }
        Err(err) => return Err(err.source),
    };
    // Cache complete sets only. A temporary preparation failure should be retried on the next request.
    if let Some(key) = source_key.as_deref()
        && skipped.is_empty()
        && prepared.iter().all(|item| item.cacheable)
    {
        let entries: Vec<MediaCacheEntry> = sent
            .iter()
            .filter_map(|(pos, msg)| cache_entry(key, *pos, msg))
            .collect();
        if entries.len() == outgoing.len() && app.store.put_many(&entries).await.is_err() {
            warn!("failed to store media cache");
        }
    }
    finish_delivery(
        app,
        &target,
        Post {
            present,
            extracted: &extracted,
        },
        outgoing.len(),
        total_items,
        group_count,
        &skipped,
    )
    .await?;
    drop(dir);
    Ok(())
}

fn media_cache_key(
    extracted: &Extracted,
    spec: &OptionSpec,
    options: &OptionValues,
    max_upload_bytes: u64,
    max_photo_bytes: u64,
    has_cred: bool,
    force_document: bool,
) -> Option<String> {
    if extracted.is_live
        || extracted.items.iter().any(|item| {
            item.id.starts_with("live_")
                || item
                    .filename
                    .as_deref()
                    .is_some_and(|f| f.starts_with("live."))
        })
    {
        return None;
    }
    let base = OptionValues::cache_key(extracted.canonical_url.as_str(), spec, options);
    let auth = if has_cred { "auth" } else { "anon" };
    let items_fp = feedbot_core::items_fingerprint(&extracted.items);
    let photo_suffix = if force_document {
        "-doc".to_string()
    } else if extracted
        .items
        .iter()
        .any(|item| item.kind == MediaKind::Photo)
    {
        format!("-photo-{max_photo_bytes}")
    } else {
        String::new()
    };
    let ytdlp_suffix = if extracted.items.iter().any(|item| {
        matches!(
            item.source,
            MediaSource::YtDlp {
                audio_only: true,
                ..
            }
        )
    }) {
        "-ytdlp-audio-v1"
    } else {
        ""
    };
    Some(format!(
        "{base}#v4-{auth}-{items_fp}-u{max_upload_bytes}{photo_suffix}{ytdlp_suffix}"
    ))
}

fn is_payload_too_large_error(err: &anyhow::Error) -> bool {
    match err.downcast_ref::<RequestError>() {
        Some(RequestError::Api(api)) => {
            let msg = api.to_string().to_ascii_lowercase();
            msg.contains("request entity too large")
                || msg.contains("payload too large")
                || msg.contains("file is too big")
                || msg.contains("413")
        }
        Some(RequestError::Network(net)) => net.status().is_some_and(|s| s.as_u16() == 413),
        _ => false,
    }
}

fn is_invalid_file_id_error(err: &anyhow::Error) -> bool {
    let Some(RequestError::Api(api)) = err.downcast_ref::<RequestError>() else {
        return false;
    };
    let msg = api.to_string().to_ascii_lowercase();
    msg.contains("wrong file identifier")
        || msg.contains("wrong remote file identifier")
        || msg.contains("file reference expired")
        || msg.contains("invalid file id")
        || msg.contains("wrong file_id")
        || msg.contains("type of file mismatch")
}

fn reply_params(job: &QueuedJob) -> Option<ReplyParameters> {
    (job.message_id != 0).then(|| ReplyParameters::new(MessageId(job.message_id)))
}

fn media_spoiler(options: &OptionValues, nsfw: bool) -> bool {
    match options.get("sp") {
        Some(OptionValue::Flag(flag)) => *flag,
        _ => nsfw,
    }
}

fn upload_action(kind: MediaKind) -> ChatAction {
    match kind {
        MediaKind::Photo => ChatAction::UploadPhoto,
        MediaKind::Video | MediaKind::Animation => ChatAction::UploadVideo,
        MediaKind::Audio | MediaKind::Document => ChatAction::UploadDocument,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn r18_spoilers_by_default() {
        let empty = OptionValues::new();
        assert!(media_spoiler(&empty, true));
        assert!(!media_spoiler(&empty, false));
    }

    #[test]
    fn plus_sp_spoilers_sfw() {
        let mut v = OptionValues::new();
        v.insert("sp", OptionValue::Flag(true));
        assert!(media_spoiler(&v, false));
        assert!(media_spoiler(&v, true));
    }

    #[test]
    fn minus_sp_disables_r18() {
        let mut v = OptionValues::new();
        v.insert("sp", OptionValue::Flag(false));
        assert!(!media_spoiler(&v, true));
        assert!(!media_spoiler(&v, false));
    }

    fn sample_extracted(id: &str, kind: MediaKind, filename: Option<&str>) -> Extracted {
        Extracted {
            extractor_id: "bilibili".into(),
            canonical_url: url::Url::parse("https://www.bilibili.com/video/BV1xx").unwrap(),
            title: None,
            author: None,
            author_url: None,
            description: None,
            tags: Vec::new(),
            nsfw: false,
            ai: false,
            is_live: false,
            origin_label: None,
            engagement: None,
            items: vec![feedbot_core::MediaItem {
                id: id.into(),
                kind,
                source: MediaSource::Direct {
                    url: url::Url::parse("https://example.com/a.mp4").unwrap(),
                    headers: http::HeaderMap::new(),
                },
                filename: filename.map(str::to_string),
                cover: None,
            }],
        }
    }

    #[test]
    fn media_cache_key_isolates_auth_limits_and_items_and_skips_live() {
        let spec = &OptionSpec::EMPTY;
        let opts = OptionValues::new();
        let ex = sample_extracted("v1", MediaKind::Video, Some("v.mp4"));

        let anon = media_cache_key(&ex, spec, &opts, 50_000, 10_000, false, false).unwrap();
        let auth = media_cache_key(&ex, spec, &opts, 50_000, 10_000, true, false).unwrap();
        assert_ne!(anon, auth);

        let bigger_limit =
            media_cache_key(&ex, spec, &opts, 100_000, 10_000, false, false).unwrap();
        assert_ne!(anon, bigger_limit);

        let photo_ex = sample_extracted("p1", MediaKind::Photo, Some("p.png"));
        let as_photo =
            media_cache_key(&photo_ex, spec, &opts, 50_000, 10_000, false, false).unwrap();
        let as_doc = media_cache_key(&photo_ex, spec, &opts, 50_000, 10_000, false, true).unwrap();
        assert_ne!(as_photo, as_doc);

        let changed_item = media_cache_key(
            &sample_extracted("v2", MediaKind::Video, Some("v.mp4")),
            spec,
            &opts,
            50_000,
            10_000,
            false,
            false,
        )
        .unwrap();
        assert_ne!(anon, changed_item);

        let mut live_flag = sample_extracted("room1", MediaKind::Photo, Some("cover.jpg"));
        live_flag.is_live = true;
        assert!(media_cache_key(&live_flag, spec, &opts, 50_000, 10_000, false, false).is_none());

        let live_id = sample_extracted("live_123", MediaKind::Photo, Some("cover.jpg"));
        assert!(media_cache_key(&live_id, spec, &opts, 50_000, 10_000, false, false).is_none());

        let live_file = sample_extracted("yt", MediaKind::Photo, Some("live.webp"));
        assert!(media_cache_key(&live_file, spec, &opts, 50_000, 10_000, false, false).is_none());
    }

    #[test]
    fn invalid_file_id_detection_ignores_unrelated_api_errors() {
        let wrong_id: anyhow::Error = RequestError::Api(teloxide::ApiError::Unknown(
            "Bad Request: wrong file identifier/HTTP URL specified".into(),
        ))
        .into();
        assert!(is_invalid_file_id_error(&wrong_id));

        let expired: anyhow::Error = RequestError::Api(teloxide::ApiError::Unknown(
            "Bad Request: FILE_REFERENCE_EXPIRED (file reference expired)".into(),
        ))
        .into();
        assert!(is_invalid_file_id_error(&expired));

        let blocked: anyhow::Error = RequestError::Api(teloxide::ApiError::BotBlocked).into();
        assert!(!is_invalid_file_id_error(&blocked));

        let not_found: anyhow::Error = RequestError::Api(teloxide::ApiError::ChatNotFound).into();
        assert!(!is_invalid_file_id_error(&not_found));
    }

    #[test]
    fn payload_too_large_detection_matches_413_errors() {
        let too_large: anyhow::Error = RequestError::Api(teloxide::ApiError::Unknown(
            "Request Entity Too Large".into(),
        ))
        .into();
        assert!(is_payload_too_large_error(&too_large));

        let too_big: anyhow::Error = RequestError::Api(teloxide::ApiError::Unknown(
            "Bad Request: file is too big".into(),
        ))
        .into();
        assert!(is_payload_too_large_error(&too_big));

        let blocked: anyhow::Error = RequestError::Api(teloxide::ApiError::BotBlocked).into();
        assert!(!is_payload_too_large_error(&blocked));
    }
}
