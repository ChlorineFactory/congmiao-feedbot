use crate::app::TgBot;
use axum::Router;
use axum::routing::get;
use std::net::SocketAddr;
use std::time::Duration;
use teloxide::dispatching::{DefaultKey, Dispatcher};
use teloxide::error_handlers::LoggingErrorHandler;
use teloxide::payloads::{DeleteWebhookSetters, SetWebhookSetters};
use teloxide::requests::Requester;
use teloxide::types::AllowedUpdate;
use teloxide::update_listeners::{Polling, webhooks};
use url::Url;

const ALLOWED_UPDATES: [AllowedUpdate; 2] = [AllowedUpdate::Message, AllowedUpdate::CallbackQuery];

#[derive(Debug, Clone)]
pub enum Transport {
    Polling {
        timeout: Duration,
        drop_pending: bool,
    },
    Webhook {
        addr: SocketAddr,
        public_url: Url,
        secret_token: String,
        drop_pending: bool,
    },
}

pub async fn dispatch(
    bot: TgBot,
    mut dispatcher: Dispatcher<TgBot, anyhow::Error, DefaultKey>,
    transport: Transport,
) -> Result<(), teloxide::RequestError> {
    match transport {
        Transport::Polling {
            timeout,
            drop_pending,
        } => {
            tracing::debug!(drop_pending, "deleting Telegram webhook before polling");
            bot.delete_webhook()
                .drop_pending_updates(drop_pending)
                .await?;
            let mut builder = Polling::builder(bot.clone())
                .timeout(timeout)
                .allowed_updates(ALLOWED_UPDATES.to_vec());
            if drop_pending {
                builder = builder.drop_pending_updates();
            }
            let listener = builder.build();
            tracing::info!(
                timeout_secs = timeout.as_secs(),
                drop_pending,
                "starting Telegram long polling"
            );
            dispatcher
                .try_dispatch_with_listener(listener, LoggingErrorHandler::new())
                .await
        }
        Transport::Webhook {
            addr,
            public_url,
            secret_token,
            drop_pending,
        } => {
            let mut options = webhooks::Options::new(addr, public_url.clone());
            if drop_pending {
                options = options.drop_pending_updates();
            }
            if !secret_token.is_empty() {
                options = options.secret_token(secret_token.clone());
            }
            let address = options.address;
            let tcp = tokio::net::TcpListener::bind(address)
                .await
                .map_err(|e| teloxide::RequestError::Io(std::sync::Arc::new(e)))?;
            tracing::info!(%address, drop_pending, "registering Telegram webhook");
            let mut set_webhook = bot
                .set_webhook(public_url)
                .allowed_updates(ALLOWED_UPDATES.to_vec())
                .drop_pending_updates(drop_pending);
            if !secret_token.is_empty() {
                set_webhook = set_webhook.secret_token(secret_token);
            }
            set_webhook.await?;
            let (listener, stop_flag, router) = webhooks::axum_no_setup(options);
            let router = Router::new()
                .route("/healthz", get(|| async { "ok" }))
                .merge(router);
            let cleanup_bot = bot.clone();
            tokio::spawn(async move {
                tracing::info!(%address, "Telegram webhook listener ready");
                if let Err(e) = axum::serve(tcp, router)
                    .with_graceful_shutdown(stop_flag)
                    .await
                {
                    tracing::error!(error = %e, "webhook server error");
                }
                if let Err(e) = cleanup_bot.delete_webhook().await {
                    tracing::warn!(error = %e, "failed to delete Telegram webhook on shutdown");
                }
            });
            dispatcher
                .try_dispatch_with_listener(listener, LoggingErrorHandler::new())
                .await
        }
    }
}
