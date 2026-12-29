mod config;

use anyhow::Context;
use config::{AppConfig, OverflowMode, TelegramMode};
use feedbot_bot::login::LoginState;
use feedbot_bot::queue::{JobQueue, prepare_recovery, run_recovery};
use feedbot_bot::transport::{self, Transport};
use feedbot_bot::worker;
use feedbot_bot::{
    Access, App, ChunkedAlbums, MediaTools, OverflowSink, Pipeline, RuntimeInfo,
    TELEGRAM_CLOUD_MAX_UPLOAD_BYTES, TELEGRAM_LOCAL_MAX_UPLOAD_BYTES, TelegramPublisher,
    TelegraphOverflow, build_bot, semaphores, user_limiter,
};
use feedbot_core::{ExtractCtx, HttpClient, HttpRequest, MediaProcessor, Store, Ytdlp};
use feedbot_extractors::{
    BilibiliEndpoints, ExtractorRegistry, ExtractorSites, NeteaseEndpoints, ReqwestClient,
    XQueryIds,
};
use feedbot_feed::{FeedScheduler, FeedSettings};
use feedbot_media::{Downloader, FfmpegCli, YtdlpCli};
use feedbot_store::SqliteStore;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};
use teloxide::dispatching::Dispatcher;
use teloxide::dispatching::dialogue::InMemStorage;
use teloxide::prelude::*;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;
use url::{Host, Url};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cfg = AppConfig::load().context("load config")?;
    init_tracing(&cfg.log.format);
    tracing::info!(version = env!("CARGO_PKG_VERSION"), mode = ?cfg.telegram.mode, "starting FeedBot");

    let token = cfg.token()?.to_string();
    let master_key = cfg.resolve_master_key()?;
    let api_url = cfg.api_url()?;

    let opening_store = Instant::now();
    let store: Arc<dyn Store> = Arc::new(
        SqliteStore::connect(&cfg.database.path, &master_key)
            .await
            .context("open sqlite")?,
    );
    tracing::info!(
        elapsed_ms = opening_store.elapsed().as_millis(),
        "SQLite store ready"
    );
    let (timeout, connect) = cfg.http_timeouts();
    let http: Arc<dyn HttpClient> = Arc::new(
        ReqwestClient::new(&cfg.http.user_agent, timeout, connect)
            .map_err(|e| anyhow::anyhow!(e.to_string()))?,
    );
    let api_kind = detect_telegram_api(http.as_ref(), &api_url).await;
    let (max_upload_bytes, limit_mode) = resolve_max_upload_bytes(
        cfg.output.max_upload_bytes,
        api_kind,
        cfg.output.max_download_bytes,
    );
    let api_endpoint = format_api_endpoint(&api_url);
    tracing::info!(
        service = api_kind.as_str(),
        endpoint = %api_endpoint,
        max_upload_mib = max_upload_bytes / (1024 * 1024),
        limit_mode,
        timeout_secs = cfg.telegram.request_timeout_secs,
        "configured Telegram Bot API"
    );

    let max_upload_limit = Arc::new(AtomicU64::new(max_upload_bytes));
    let ytdlp: Arc<dyn Ytdlp> = Arc::new(
        YtdlpCli::new(&cfg.ytdlp.bin)
            .with_download_timeout(Duration::from_secs(cfg.ytdlp.download_timeout_secs))
            .with_js_runtime(&cfg.ytdlp.js_runtime)
            .with_max_download_bytes(cfg.output.max_download_bytes),
    );
    let registry = Arc::new(ExtractorRegistry::with_sites(ExtractorSites {
        http: http.clone(),
        ytdlp: ytdlp.clone(),
        bilibili: BilibiliEndpoints {
            passport_base: cfg.bilibili.passport_base.clone(),
            api_base: cfg.bilibili.api_base.clone(),
            live_api_base: cfg.bilibili.live_api_base.clone(),
            cdn: cfg.bilibili.cdn,
        },
        netease: NeteaseEndpoints {
            api_base: cfg.netease.api_base.clone(),
        },
        x: XQueryIds {
            tweet_result_by_rest_id: cfg.x.tweet_result_by_rest_id.clone(),
            user_by_screen_name: cfg.x.user_by_screen_name.clone(),
            user_media: cfg.x.user_media.clone(),
        },
        max_upload_bytes: Some(max_upload_limit.clone()),
    }));
    let extract_ctx = ExtractCtx::new(http, ytdlp);
    let downloader = Downloader::build(
        &cfg.http.user_agent,
        connect,
        timeout,
        cfg.output.max_download_bytes,
    )?;
    let media: Arc<dyn MediaProcessor> = Arc::new(
        FfmpegCli::new(&cfg.ffmpeg.ffmpeg, &cfg.ffmpeg.ffprobe)
            .with_timeout(Duration::from_secs(cfg.ffmpeg.timeout_secs)),
    );
    let bot = build_bot(
        &token,
        &api_url,
        Duration::from_secs(cfg.telegram.request_timeout_secs),
    )
    .context("build Telegram client")?;
    match cfg.netease.api_base.parse::<url::Url>() {
        Ok(netease_url) => tracing::info!(
            host = netease_url.host_str().unwrap_or_default(),
            port = netease_url.port_or_known_default(),
            "configured NetEase API"
        ),
        Err(_) => tracing::warn!("invalid NetEase API URL"),
    }

    let (jobs, job_rx) = JobQueue::channel(256, store.clone());

    let (extract_limit, media_limit) =
        semaphores(cfg.limits.extract_permits, cfg.limits.media_permits);
    let user_limiter = user_limiter(cfg.limits.per_user_per_minute);

    let summary_threshold = cfg.output.summary_threshold as usize;
    let overflow: Arc<dyn OverflowSink> = match cfg.output.overflow {
        OverflowMode::Chunk => Arc::new(ChunkedAlbums::new(summary_threshold)),
        OverflowMode::Telegraph => Arc::new(TelegraphOverflow::new(
            extract_ctx.http.clone(),
            store.clone(),
            cfg.telegraph_settings()?,
            summary_threshold,
        )),
    };

    let app = Arc::new(App {
        bot: bot.clone(),
        registry: registry.clone(),
        store: store.clone(),
        jobs: jobs.clone(),
        access: Access {
            admin_ids: cfg.telegram.admin_ids.clone(),
            user_limiter,
        },
        pipeline: Pipeline {
            media: MediaTools {
                downloader,
                processor: media,
                ytdlp: extract_ctx.ytdlp.clone(),
                limit: media_limit,
                max_upload_bytes: max_upload_limit,
                max_photo_bytes: cfg.output.max_photo_bytes,
            },
            extract_ctx: extract_ctx.clone(),
            extract_limit,
            max_attempts: cfg.limits.max_attempts,
            album_max: cfg.output.album_max as usize,
            overflow,
        },
        sub_interval: Duration::from_secs(cfg.feed.sub_interval_secs),
        runtime: RuntimeInfo {
            telegram_service: api_kind.as_str(),
            telegram_endpoint: api_endpoint.clone(),
            limit_mode,
            initial_upload_bytes: max_upload_bytes,
        },
    });

    tracing::info!("registering Telegram commands");
    let registering_commands = Instant::now();
    install_menu_with_retry(&bot, &api_endpoint)
        .await
        .map_err(redact_telegram_error)
        .context("set_my_commands")?;
    tracing::info!(
        service = api_kind.as_str(),
        endpoint = %api_endpoint,
        max_upload_mib = max_upload_bytes / (1024 * 1024),
        limit_mode,
        elapsed_ms = registering_commands.elapsed().as_millis(),
        "connected to Telegram Bot API and registered commands"
    );

    // Snapshot unfinished jobs before live producers start so new jobs cannot
    // be recovered twice or mistaken for interrupted uploads.
    let recovery = prepare_recovery(&app).await;

    let cancel = CancellationToken::new();
    let worker_handle = tokio::spawn(worker::run_worker_pool(
        app.clone(),
        job_rx,
        cfg.limits.max_jobs,
        cancel.clone(),
    ));
    // Recovery waits for queue space, so the send loop runs in the background.
    let recovering = app.clone();
    let cancel_for_recovery = cancel.clone();
    let recovery_handle =
        tokio::spawn(async move { run_recovery(&recovering, recovery, cancel_for_recovery).await });

    let scheduler = FeedScheduler::new(
        store,
        Arc::new(jobs),
        registry,
        Arc::new(TelegramPublisher::new(bot.clone())),
        extract_ctx,
        FeedSettings {
            tick: Duration::from_secs(cfg.feed.tick_secs.max(1)),
            sub_interval: Duration::from_secs(cfg.feed.sub_interval_secs),
            max_fail_count: cfg.feed.max_fail_count,
            push_limit: cfg.feed.push_limit.max(1),
            poll_concurrency: cfg.feed.poll_concurrency.max(1),
            poll_timeout: Duration::from_secs(cfg.feed.poll_timeout_secs),
            credential_check_interval: Duration::from_secs(cfg.feed.credential_check_secs),
            job_retention: Duration::from_secs(cfg.feed.job_retention_days.saturating_mul(86_400)),
            admin_ids: cfg.telegram.admin_ids.clone(),
        },
    );
    let scheduler_handle = tokio::spawn(scheduler.run(cancel.clone()));

    let transport = match cfg.telegram.mode {
        TelegramMode::Webhook => Transport::Webhook {
            addr: cfg.webhook_addr()?,
            public_url: cfg.telegram.webhook.public_url.parse()?,
            secret_token: cfg.telegram.webhook.secret_token.clone(),
            drop_pending: cfg.telegram.webhook.drop_pending,
        },
        TelegramMode::Polling => Transport::Polling {
            timeout: Duration::from_secs(cfg.telegram.polling.timeout_secs),
            drop_pending: cfg.telegram.polling.drop_pending,
        },
    };

    let dispatcher = Dispatcher::builder(bot.clone(), feedbot_bot::handlers::schema())
        .dependencies(dptree::deps![
            app.clone(),
            InMemStorage::<LoginState>::new()
        ])
        .default_handler(|_| async {})
        .build();

    // One signal handler stops the dispatcher and the background loops together.
    let shutdown = dispatcher.shutdown_token();
    let cancel_for_signal = cancel.clone();
    let dispatch_done = CancellationToken::new();
    let dispatch_done_for_signal = dispatch_done.clone();
    tokio::spawn(async move {
        shutdown_signal().await;
        tracing::info!("shutting down");
        cancel_for_signal.cancel();
        loop {
            match shutdown.shutdown() {
                Ok(done) => {
                    done.await;
                    break;
                }
                Err(_) => {
                    tokio::select! {
                        _ = dispatch_done_for_signal.cancelled() => break,
                        _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                    }
                }
            }
        }
    });

    let dispatch_res = if cancel.is_cancelled() {
        Ok(())
    } else {
        transport::dispatch(bot, dispatcher, transport)
            .await
            .map_err(redact_telegram_error)
    };
    dispatch_done.cancel();
    cancel.cancel();

    let _ = tokio::time::timeout(Duration::from_secs(30), async {
        let _ = recovery_handle.await;
        let _ = scheduler_handle.await;
        let _ = worker_handle.await;
    })
    .await;

    dispatch_res
}

fn redact_telegram_error(err: teloxide::RequestError) -> anyhow::Error {
    match err {
        teloxide::RequestError::Network(source) => {
            let detail = match Arc::try_unwrap(source) {
                Ok(inner) => inner.without_url().to_string(),
                Err(shared) => {
                    if shared.is_connect() {
                        "connect error".into()
                    } else if shared.is_timeout() {
                        "request timed out".into()
                    } else if shared.is_body() {
                        "request/response body error".into()
                    } else {
                        "transport error".into()
                    }
                }
            };
            anyhow::anyhow!("Telegram Bot API network error: {detail}")
        }
        other => anyhow::Error::new(other),
    }
}

/// Ctrl-C, or SIGTERM from `docker stop`, systemd, and Kubernetes.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
                return;
            }
            Err(e) => tracing::warn!(error = %e, "SIGTERM handler unavailable"),
        }
    }
    tokio::signal::ctrl_c().await.ok();
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TelegramApiKind {
    Cloud,
    Local,
    Proxy,
}

impl TelegramApiKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Cloud => "telegram-cloud-api",
            Self::Local => "local-telegram-bot-api",
            Self::Proxy => "telegram-api-proxy",
        }
    }
}

fn format_api_endpoint(url: &Url) -> String {
    let scheme = url.scheme();
    let host = url.host_str().unwrap_or_default();
    match url.port() {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    }
}

fn is_official_telegram_host(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    let host = host.trim_end_matches('.');
    host == "api.telegram.org" || host.ends_with(".telegram.org")
}

fn is_local_network_http(url: &Url) -> bool {
    if url.scheme() != "http" {
        return false;
    }
    match url.host() {
        Some(Host::Domain(domain)) => {
            let lower = domain.to_ascii_lowercase();
            let host = lower.trim_end_matches('.');
            !host.is_empty()
                && (!host.contains('.')
                    || host == "localhost"
                    || host.ends_with(".localhost")
                    || host.ends_with(".local")
                    || host.ends_with(".internal"))
        }
        Some(Host::Ipv4(ip)) => is_local_ipv4(ip),
        Some(Host::Ipv6(ip)) => is_local_ipv6(ip),
        None => false,
    }
}

fn is_local_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    let is_cgnat = octets[0] == 100 && (octets[1] & 0b1100_0000) == 64;
    ip.is_loopback() || ip.is_private() || ip.is_link_local() || is_cgnat
}

fn is_local_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_local_ipv4(v4);
    }
    ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local()
}

const TELEGRAM_STARTUP_WAIT_MAX: Duration = Duration::from_secs(60);
const TELEGRAM_PROBE_TIMEOUT: Duration = Duration::from_secs(3);

fn startup_retry_delay(attempt: u32) -> Duration {
    let secs = 1u64
        .checked_shl(attempt.saturating_sub(1).min(4))
        .unwrap_or(5)
        .min(5);
    Duration::from_secs(secs)
}

fn is_transient_startup_error(err: &teloxide::RequestError) -> bool {
    matches!(
        err,
        teloxide::RequestError::Network(_) | teloxide::RequestError::Io(_)
    )
}

async fn install_menu_with_retry(
    bot: &feedbot_bot::TgBot,
    api_endpoint: &str,
) -> Result<(), teloxide::RequestError> {
    let started = Instant::now();
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        match feedbot_bot::commands::install_menu(bot).await {
            Ok(()) => return Ok(()),
            Err(err) if is_transient_startup_error(&err) => {
                let remaining = TELEGRAM_STARTUP_WAIT_MAX.saturating_sub(started.elapsed());
                if remaining.is_zero() {
                    return Err(err);
                }
                let delay = startup_retry_delay(attempt).min(remaining);
                tracing::warn!(
                    attempt,
                    endpoint = %api_endpoint,
                    retry_in_secs = delay.as_secs(),
                    "Telegram Bot API not ready for set_my_commands; retrying"
                );
                tokio::time::sleep(delay).await;
            }
            Err(err) => return Err(err),
        }
    }
}

fn classify_telegram_probe(resp: &feedbot_core::HttpResponse, api_url: &Url) -> TelegramApiKind {
    if (300..400).contains(&resp.status)
        && resp
            .headers
            .get("location")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|loc| loc.to_ascii_lowercase().contains("telegram.org"))
    {
        return TelegramApiKind::Proxy;
    }
    if resp.status == 404 {
        let body = String::from_utf8_lossy(&resp.body);
        if body.contains("\"error_code\":404") || body.contains("\"Not Found\"") {
            return TelegramApiKind::Local;
        }
    }
    if is_local_network_http(api_url) {
        TelegramApiKind::Local
    } else {
        TelegramApiKind::Proxy
    }
}

async fn detect_telegram_api(http: &dyn HttpClient, api_url: &Url) -> TelegramApiKind {
    if is_official_telegram_host(api_url) {
        return TelegramApiKind::Cloud;
    }
    let mut probe_url = api_url.clone();
    probe_url.set_path("/");
    probe_url.set_query(None);
    probe_url.set_fragment(None);
    let endpoint = format_api_endpoint(api_url);
    let started = Instant::now();
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        let req = HttpRequest::get(probe_url.clone(), Default::default()).without_redirects();
        if let Ok(Ok(resp)) = tokio::time::timeout(TELEGRAM_PROBE_TIMEOUT, http.fetch(req)).await {
            return classify_telegram_probe(&resp, api_url);
        }
        let remaining = TELEGRAM_STARTUP_WAIT_MAX.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            tracing::warn!(
                endpoint = %endpoint,
                waited_secs = started.elapsed().as_secs(),
                "Telegram Bot API probe timed out; falling back to URL heuristic"
            );
            break;
        }
        let delay = startup_retry_delay(attempt).min(remaining);
        tracing::warn!(
            attempt,
            endpoint = %endpoint,
            retry_in_secs = delay.as_secs(),
            "waiting for Telegram Bot API to become ready"
        );
        tokio::time::sleep(delay).await;
    }
    if is_local_network_http(api_url) {
        TelegramApiKind::Local
    } else {
        TelegramApiKind::Proxy
    }
}

fn resolve_max_upload_bytes(
    configured: u64,
    kind: TelegramApiKind,
    max_download_bytes: u64,
) -> (u64, &'static str) {
    if configured > 0 {
        return (configured, "configured");
    }
    let bytes = match kind {
        TelegramApiKind::Local => TELEGRAM_LOCAL_MAX_UPLOAD_BYTES.min(max_download_bytes.max(1)),
        TelegramApiKind::Cloud | TelegramApiKind::Proxy => TELEGRAM_CLOUD_MAX_UPLOAD_BYTES,
    };
    (bytes, "auto")
}

fn init_tracing(format: &str) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    if format == "json" {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .json()
            .init();
    } else {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .pretty()
            .init();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn telegram_api_heuristics_and_upload_limit_resolution() {
        assert!(is_official_telegram_host(
            &Url::parse("https://api.telegram.org").unwrap()
        ));
        assert!(!is_official_telegram_host(
            &Url::parse("http://telegram-bot-api:8081").unwrap()
        ));

        assert!(is_local_network_http(
            &Url::parse("http://telegram-bot-api:8081").unwrap()
        ));
        assert!(is_local_network_http(
            &Url::parse("http://127.0.0.1:8081").unwrap()
        ));
        assert!(!is_local_network_http(
            &Url::parse("https://tg-proxy.example.com").unwrap()
        ));

        let dl = 2 * 1024 * 1024 * 1024;
        assert_eq!(
            resolve_max_upload_bytes(0, TelegramApiKind::Cloud, dl),
            (TELEGRAM_CLOUD_MAX_UPLOAD_BYTES, "auto")
        );
        assert_eq!(
            resolve_max_upload_bytes(0, TelegramApiKind::Proxy, dl),
            (TELEGRAM_CLOUD_MAX_UPLOAD_BYTES, "auto")
        );
        assert_eq!(
            resolve_max_upload_bytes(0, TelegramApiKind::Local, dl),
            (TELEGRAM_LOCAL_MAX_UPLOAD_BYTES, "auto")
        );
        assert_eq!(
            resolve_max_upload_bytes(123_456, TelegramApiKind::Local, dl),
            (123_456, "configured")
        );

        assert_eq!(startup_retry_delay(1), Duration::from_secs(1));
        assert_eq!(startup_retry_delay(2), Duration::from_secs(2));
        assert_eq!(startup_retry_delay(3), Duration::from_secs(4));
        assert_eq!(startup_retry_delay(4), Duration::from_secs(5));
        assert_eq!(startup_retry_delay(10), Duration::from_secs(5));

        let local_resp = feedbot_core::HttpResponse {
            status: 404,
            headers: Default::default(),
            body: br#"{"ok":false,"error_code":404,"description":"Not Found"}"#
                .to_vec()
                .into(),
            final_url: Url::parse("https://tg.example.com/").unwrap(),
        };
        assert_eq!(
            classify_telegram_probe(&local_resp, &Url::parse("https://tg.example.com").unwrap()),
            TelegramApiKind::Local
        );

        let mut proxy_resp = feedbot_core::HttpResponse {
            status: 302,
            headers: Default::default(),
            body: Vec::new().into(),
            final_url: Url::parse("https://tg.example.com/").unwrap(),
        };
        proxy_resp.headers.insert(
            "location",
            "https://core.telegram.org/bots".parse().unwrap(),
        );
        assert_eq!(
            classify_telegram_probe(&proxy_resp, &Url::parse("https://tg.example.com").unwrap()),
            TelegramApiKind::Proxy
        );
    }
}
