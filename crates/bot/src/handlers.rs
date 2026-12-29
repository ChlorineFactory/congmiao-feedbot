use crate::app::{App, TgBot};
use crate::commands::{self, Command};
use crate::login::{self, LoginDialogue, LoginState};
use crate::queue::QueuedJob;
use crate::ui::{self, UiCallback};
use feedbot_core::Scope;
use feedbot_extractors::ExtractorRegistry;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use teloxide::dispatching::dialogue::InMemStorage;
use teloxide::dispatching::{UpdateHandler, dialogue};
use teloxide::payloads::{AnswerCallbackQuerySetters, SetMessageReactionSetters};
use teloxide::prelude::*;
use teloxide::sugar::request::RequestReplyExt;
use teloxide::types::{ChatAction, ChatKind, MessageEntityKind, ReactionType};

pub fn schema() -> UpdateHandler<anyhow::Error> {
    let command_handler = Update::filter_message()
        .filter_command::<Command>()
        .endpoint(crate::commands::handle);

    let message_handler = Update::filter_message().endpoint(login::on_text);

    let callback_handler = Update::filter_callback_query().endpoint(handle_callback);

    dialogue::enter::<Update, InMemStorage<LoginState>, LoginState, _>()
        .branch(command_handler)
        .branch(message_handler)
        .branch(callback_handler)
}

async fn handle_callback(
    bot: TgBot,
    q: CallbackQuery,
    app: Arc<App>,
    dialogue: LoginDialogue,
) -> anyhow::Result<()> {
    let Some(data) = q.data.as_deref() else {
        bot.answer_callback_query(q.id).await.ok();
        return Ok(());
    };
    let Some(cb) = ui::decode(data) else {
        bot.answer_callback_query(q.id).await.ok();
        return Ok(());
    };
    let Some(msg) = q.regular_message().cloned() else {
        bot.answer_callback_query(q.id)
            .text("消息已过期，请重新发送命令")
            .show_alert(true)
            .await
            .ok();
        return Ok(());
    };
    let user_id = q.from.id.0 as i64;
    let private = matches!(msg.chat.kind, ChatKind::Private(_));

    match cb {
        UiCallback::HelpOverview | UiCallback::HelpPlatform(_) => {
            bot.answer_callback_query(q.id).await.ok();
            let name = if let UiCallback::HelpPlatform(id) = &cb {
                id.as_str()
            } else {
                ""
            };
            let (text, kb) = commands::help_page(&app, name, private.then_some(user_id)).await;
            let _ = ui::edit_page(&bot, msg.chat.id, msg.id, text, kb).await;
        }
        UiCallback::Set(id) => {
            let (text, kb) =
                commands::set_view_page(&app, &id, user_id, msg.chat.id.0, private).await?;
            let _ = ui::edit_page(&bot, msg.chat.id, msg.id, text, kb).await;
            bot.answer_callback_query(q.id).await.ok();
        }
        UiCallback::Logout(id) => {
            if !private {
                bot.answer_callback_query(q.id)
                    .text("请私聊使用 /logout")
                    .show_alert(true)
                    .await
                    .ok();
                return Ok(());
            }
            login::abort(&dialogue).await;
            let (text, kb) = commands::logout_html(&app, &id, (Scope::User, user_id)).await?;
            let _ = ui::edit_page(&bot, msg.chat.id, msg.id, text, kb).await;
            bot.answer_callback_query(q.id).await.ok();
        }
        UiCallback::Login(id) => {
            if !private {
                bot.answer_callback_query(q.id)
                    .text("请私聊使用 /login")
                    .show_alert(true)
                    .await
                    .ok();
                return Ok(());
            }
            bot.answer_callback_query(q.id).await.ok();
            login::begin(&bot, &msg, app, dialogue, id, false).await?;
        }
        UiCallback::CancelLogin => {
            let exited = login::abort(&dialogue).await;
            bot.answer_callback_query(q.id)
                .text(if exited {
                    "已退出登录"
                } else {
                    "当前没有进行中的登录"
                })
                .await
                .ok();
            if exited {
                bot.send_message(msg.chat.id, "已退出登录。").await?;
            }
        }
        UiCallback::SetOpt { platform, key, val } => {
            if !app.can_manage_chat(msg.chat.id, user_id, private).await {
                bot.answer_callback_query(q.id)
                    .text("只有群管理员可以修改本群默认参数")
                    .show_alert(true)
                    .await
                    .ok();
                return Ok(());
            }
            match commands::apply_set_button(
                &app,
                &platform,
                &key,
                &val,
                user_id,
                msg.chat.id.0,
                private,
            )
            .await?
            {
                Ok(toast) => {
                    let (text, kb) =
                        commands::set_view_page(&app, &platform, user_id, msg.chat.id.0, private)
                            .await?;
                    let _ = ui::edit_page(&bot, msg.chat.id, msg.id, text, kb).await;
                    bot.answer_callback_query(q.id).text(toast).await.ok();
                }
                Err(err) => {
                    bot.answer_callback_query(q.id)
                        .text(err)
                        .show_alert(true)
                        .await
                        .ok();
                }
            }
        }
        UiCallback::SetReset(platform) => {
            if !app.can_manage_chat(msg.chat.id, user_id, private).await {
                bot.answer_callback_query(q.id)
                    .text("只有群管理员可以修改本群默认参数")
                    .show_alert(true)
                    .await
                    .ok();
                return Ok(());
            }
            let _ =
                commands::reset_set_layer(&app, &platform, user_id, msg.chat.id.0, private).await?;
            let (text, kb) =
                commands::set_view_page(&app, &platform, user_id, msg.chat.id.0, private).await?;
            let _ = ui::edit_page(&bot, msg.chat.id, msg.id, text, kb).await;
            bot.answer_callback_query(q.id)
                .text("已恢复默认参数")
                .await
                .ok();
        }
        UiCallback::SubsPage(page) => {
            let (text, kb) = commands::subs_page_view(&app, msg.chat.id.0, page).await?;
            let _ = ui::edit_page(&bot, msg.chat.id, msg.id, text, kb).await;
            bot.answer_callback_query(q.id).await.ok();
        }
        UiCallback::ToggleSub { id, page } => {
            if !app.can_manage_chat(msg.chat.id, user_id, private).await {
                bot.answer_callback_query(q.id)
                    .text("只有群管理员可以管理本群订阅")
                    .show_alert(true)
                    .await
                    .ok();
                return Ok(());
            }
            let Ok(uuid) = uuid::Uuid::parse_str(&id) else {
                bot.answer_callback_query(q.id)
                    .text("订阅 id 无效")
                    .await
                    .ok();
                return Ok(());
            };
            let list = app.store.list_for_chat(msg.chat.id.0).await?;
            let Some(sub) = list.iter().find(|s| s.id == uuid) else {
                bot.answer_callback_query(q.id)
                    .text("没找到该订阅")
                    .await
                    .ok();
                return Ok(());
            };
            let next_enabled = !sub.enabled;
            app.store
                .set_subscription_enabled(
                    uuid,
                    msg.chat.id.0,
                    next_enabled,
                    None,
                    time::OffsetDateTime::now_utc(),
                )
                .await?;
            let after = app.store.list_for_chat(msg.chat.id.0).await?;
            let target_page =
                commands::subs_page_index(&after, &app.registry, uuid).unwrap_or(page);
            let (text, kb) = commands::subs_page_from_list(&after, &app.registry, target_page);
            let _ = ui::edit_page(&bot, msg.chat.id, msg.id, text, kb).await;
            bot.answer_callback_query(q.id)
                .text(if next_enabled {
                    "已恢复订阅"
                } else {
                    "已停用订阅"
                })
                .await
                .ok();
        }
        UiCallback::Unsub { id, page } => {
            if !app.can_manage_chat(msg.chat.id, user_id, private).await {
                bot.answer_callback_query(q.id)
                    .text("只有群管理员可以管理本群订阅")
                    .show_alert(true)
                    .await
                    .ok();
                return Ok(());
            }
            let Ok(uuid) = uuid::Uuid::parse_str(&id) else {
                bot.answer_callback_query(q.id)
                    .text("订阅 id 无效")
                    .await
                    .ok();
                return Ok(());
            };
            let deleted = app.store.delete_subscription(uuid, msg.chat.id.0).await?;
            let after = app.store.list_for_chat(msg.chat.id.0).await?;
            let (text, kb) = commands::subs_page_from_list(&after, &app.registry, page);
            let _ = ui::edit_page(&bot, msg.chat.id, msg.id, text, kb).await;
            bot.answer_callback_query(q.id)
                .text(if deleted {
                    "已取消订阅"
                } else {
                    "没找到该订阅"
                })
                .await
                .ok();
        }
    }
    Ok(())
}

pub async fn handle_url_message(bot: TgBot, msg: Message, app: Arc<App>) -> anyhow::Result<()> {
    let found = extract_urls(&msg);
    if found.is_empty() {
        return Ok(());
    }
    let private = matches!(msg.chat.kind, ChatKind::Private(_));
    let raw_args = strip_urls(msg.text().or(msg.caption()).unwrap_or(""), &found);
    // Groups see plenty of unrelated links; only react to supported ones.
    let urls: Vec<url::Url> =
        dedupe_urls(&app.registry, found.into_iter().map(|f| f.url).collect())
            .into_iter()
            .filter(|u| app.registry.match_url(u).is_some())
            .collect();
    if urls.is_empty() {
        if private {
            bot.send_message(msg.chat.id, "没有可解析的链接。用 /help 查看支持的平台。")
                .reply_to(msg.id)
                .await?;
        }
        return Ok(());
    }
    static PRUNE_TICKS: AtomicUsize = AtomicUsize::new(0);
    if PRUNE_TICKS
        .fetch_add(1, Ordering::Relaxed)
        .is_multiple_of(256)
    {
        app.access.user_limiter.retain_recent();
        app.access.user_limiter.shrink_to_fit();
    }
    let user_id = msg.from.as_ref().map(|u| u.id.0 as i64).unwrap_or(0);
    let limiter_key = msg
        .from
        .as_ref()
        .map(|u| u.id.0)
        .unwrap_or(msg.chat.id.0 as u64);
    let mut reacted = false;
    let mut notice = None;
    for url in urls {
        if app.access.user_limiter.check_key(&limiter_key).is_err() {
            notice = Some("发送太快了，部分链接已忽略，请稍后再试。");
            break;
        }
        if !reacted {
            reacted = true;
            let _ = bot
                .set_message_reaction(msg.chat.id, msg.id)
                .reaction([ReactionType::Emoji {
                    emoji: "👀".into()
                }])
                .await;
            let _ = bot.send_chat_action(msg.chat.id, ChatAction::Typing).await;
        }
        let job = QueuedJob::new(msg.chat.id.0, user_id, msg.id.0, url, raw_args.clone());
        if let Err(e) = app.jobs.submit(job).await {
            tracing::warn!(error = %e, "enqueue failed");
            notice = Some("任务队列已满，请稍后再试。");
            break;
        }
    }
    if let Some(text) = notice {
        let _ = bot.send_message(msg.chat.id, text).reply_to(msg.id).await;
    }
    Ok(())
}

/// A link found in a message, with the exact text it occupied (if any).
struct FoundUrl {
    url: url::Url,
    raw: Option<String>,
}

fn extract_urls(msg: &Message) -> Vec<FoundUrl> {
    if let Some(text) = msg.text() {
        extract_urls_from_parts(text, msg.entities())
    } else if let Some(caption) = msg.caption() {
        extract_urls_from_parts(caption, msg.caption_entities())
    } else {
        Vec::new()
    }
}

fn extract_urls_from_parts(
    text: &str,
    entities: Option<&[teloxide::types::MessageEntity]>,
) -> Vec<FoundUrl> {
    let mut out = Vec::new();
    if let Some(entities) = entities {
        for ent in entities {
            match &ent.kind {
                MessageEntityKind::Url => {
                    if let Some(slice) = utf16_slice(text, ent.offset, ent.length) {
                        // Telegram also marks bare `example.com/x` as URLs.
                        let url = parse_web_url(&slice)
                            .or_else(|| parse_web_url(&format!("https://{slice}")));
                        if let Some(url) = url {
                            out.push(FoundUrl {
                                url,
                                raw: Some(slice),
                            });
                        }
                    }
                }
                MessageEntityKind::TextLink { url } if matches!(url.scheme(), "http" | "https") => {
                    out.push(FoundUrl {
                        url: url.clone(),
                        raw: None,
                    });
                }
                _ => {}
            }
        }
    }
    if out.is_empty() {
        for token in text.split_whitespace() {
            if let Some(url) = parse_web_url(token) {
                out.push(FoundUrl {
                    url,
                    raw: Some(token.to_string()),
                });
            }
        }
    }
    out
}

fn parse_web_url(raw: &str) -> Option<url::Url> {
    let parsed = url::Url::parse(raw).ok()?;
    matches!(parsed.scheme(), "http" | "https").then_some(parsed)
}

fn dedupe_urls(registry: &ExtractorRegistry, urls: Vec<url::Url>) -> Vec<url::Url> {
    let mut seen = HashSet::new();
    urls.into_iter()
        .filter(|u| seen.insert(registry.canonicalize(u).to_string()))
        .collect()
}

fn utf16_slice(text: &str, offset: usize, length: usize) -> Option<String> {
    let utf16: Vec<u16> = text.encode_utf16().collect();
    let end = offset.checked_add(length)?;
    if end > utf16.len() {
        return None;
    }
    String::from_utf16(&utf16[offset..end]).ok()
}

/// Remove links as they were written (not their normalized form), leaving the
/// option text around them.
fn strip_urls(text: &str, found: &[FoundUrl]) -> String {
    let mut rest = text.to_string();
    for raw in found.iter().filter_map(|f| f.raw.as_deref()) {
        rest = rest.replacen(raw, " ", 1);
    }
    rest
}

#[cfg(test)]
mod tests {
    use super::*;
    use url::Url;

    #[test]
    fn dedupe_music_urls_that_only_differ_by_tracking() {
        let a = Url::parse("https://music.youtube.com/watch?v=jNQXAC9IVRw&si=abc").unwrap();
        let b = Url::parse("https://music.youtube.com/watch?v=jNQXAC9IVRw").unwrap();
        let out = dedupe_urls(&ExtractorRegistry::builtin(), vec![a.clone(), b]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0], a);
    }

    #[test]
    fn strips_links_as_written() {
        let found = vec![FoundUrl {
            url: Url::parse("https://www.pixiv.net/artworks/1").unwrap(),
            raw: Some("HTTPS://WWW.PIXIV.NET/artworks/1".into()),
        }];
        let rest = strip_urls("+q:original HTTPS://WWW.PIXIV.NET/artworks/1 +sp", &found);
        let (tokens, leftover) = feedbot_core::split_option_tokens(&rest);
        assert_eq!(tokens, vec!["+q:original", "+sp"]);
        assert!(leftover.is_empty());
    }

    #[test]
    fn bilibili_share_title_allows_inline_quality() {
        let link = "https://www.bilibili.com/video/BV1FWs66jEnz/";
        let message = format!("【[零协汉化] 月亮计划10周年纪念动画 (Mili - City Blue)】 {link}");
        let found = [FoundUrl {
            url: Url::parse(link).unwrap(),
            raw: Some(link.into()),
        }];
        let registry = ExtractorRegistry::builtin();
        let extractor = registry.match_url(&found[0].url).unwrap();
        for (inline, quality) in [("", "720"), (" +q:1080", "1080")] {
            let rest = strip_urls(&format!("{message}{inline}"), &found);
            let (tokens, _) = feedbot_core::split_option_tokens(&rest);
            let opts = extractor
                .resolve_options(&Default::default(), &tokens)
                .unwrap();
            assert_eq!(opts.get("q").unwrap().to_string(), quality);
        }
    }

    #[test]
    fn only_web_schemes_are_links() {
        assert!(parse_web_url("https://x.com/a/status/1").is_some());
        assert!(parse_web_url("ftp://x.com/a").is_none());
        assert!(parse_web_url("+q:original").is_none());
    }

    #[test]
    fn keeps_youtube_video_and_music_distinct() {
        let video = Url::parse("https://youtube.com/watch?v=jNQXAC9IVRw").unwrap();
        let music = Url::parse("https://music.youtube.com/watch?v=jNQXAC9IVRw").unwrap();
        let out = dedupe_urls(
            &ExtractorRegistry::builtin(),
            vec![video.clone(), music.clone()],
        );
        assert_eq!(out, vec![video, music]);
    }

    #[test]
    fn dedupe_across_site_host_aliases() {
        let registry = ExtractorRegistry::builtin();
        let urls = [
            "https://youtu.be/jNQXAC9IVRw?si=a",
            "https://www.youtube.com/watch?v=jNQXAC9IVRw",
            "https://x.com/a/status/1",
            "https://twitter.com/a/status/1",
            "https://b23.tv/BV1xx411c7mD",
            "https://www.bilibili.com/video/BV1xx411c7mD",
        ];
        let out = dedupe_urls(
            &registry,
            urls.iter().map(|u| Url::parse(u).unwrap()).collect(),
        );
        assert_eq!(out.len(), 3);
    }

    #[test]
    fn extract_urls_from_caption_parts_finds_text_and_entities() {
        let caption = "好图 https://www.pixiv.net/artworks/123 +sp";
        let found = extract_urls_from_parts(caption, None);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].url.as_str(), "https://www.pixiv.net/artworks/123");
        let rest = strip_urls(caption, &found);
        let (tokens, _) = feedbot_core::split_option_tokens(&rest);
        assert_eq!(tokens, vec!["+sp"]);
    }
}
