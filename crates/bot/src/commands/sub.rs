//! `/sub`, `/unsub`, `/subs`.

use feedbot_extractors::ExtractorRegistry;
use teloxide::prelude::*;
use teloxide::types::InlineKeyboardMarkup;
use teloxide::utils::html;

use super::{admin_only, is_private, user_id};
use crate::app::App;
use crate::ui::{self, UiCallback};
use feedbot_core::{Subscription, load_subscription_options, split_option_tokens};
use std::ops::Range;
use time::OffsetDateTime;
use uuid::Uuid;

const MAX_SUBS_PER_CHAT: usize = 50;
const MAX_SUBS_PER_PAGE: usize = 15;

pub fn usage_sub(registry: &ExtractorRegistry) -> String {
    ui::compose(
        "订阅",
        Some("发送可订阅来源的链接，可选附加参数。"),
        &[
            ui::section(
                "用法",
                &format!(
                    "/sub {} {}\n参数示例：{}",
                    ui::placeholder("<链接>"),
                    ui::placeholder("[+参数…]"),
                    ui::placeholder("+q:original"),
                ),
            ),
            ui::section("可订阅", &feed_examples(registry)),
        ],
    )
}

pub fn usage_unsub() -> String {
    ui::compose(
        "取消订阅",
        Some("订阅 id 可在 /subs 查看。"),
        &[ui::section(
            "用法",
            &format!("/unsub {}", ui::placeholder("<订阅id>")),
        )],
    )
}

pub(super) async fn subscribe(
    bot: &crate::app::TgBot,
    msg: &Message,
    app: &App,
    rest: String,
) -> anyhow::Result<()> {
    let (tokens, leftover) = split_option_tokens(&rest);
    let Some(url) = leftover.iter().find_map(|t| parse_sub_url(t)) else {
        ui::send_page(bot, msg.chat.id, usage_sub(&app.registry), None).await?;
        return Ok(());
    };
    let Some(user) = msg.from.clone() else {
        return Ok(());
    };
    let uid = user.id.0 as i64;
    if !app.can_manage_chat(msg.chat.id, uid, is_private(msg)).await {
        ui::send_page(bot, msg.chat.id, admin_only("管理本群订阅"), None).await?;
        return Ok(());
    }
    let Some(ext) = app.registry.match_feed(&url) else {
        ui::send_page(
            bot,
            msg.chat.id,
            ui::compose(
                "无法订阅",
                Some("这个链接不是可订阅的来源。"),
                &[ui::section("可订阅", &feed_examples(&app.registry))],
            ),
            None,
        )
        .await?;
        return Ok(());
    };
    if ext.feed_requires_login() && app.store.resolve(ext.id(), uid).await?.is_none() {
        ui::send_page(
            bot,
            msg.chat.id,
            ui::compose(
                "需要登录",
                Some(&format!(
                    "订阅 {} 需要你的登录凭据，请先私聊发送 /login {}。",
                    ext.display_name(),
                    ext.id()
                )),
                &[],
            ),
            None,
        )
        .await?;
        return Ok(());
    }
    // Validate the option text now; it is re-applied to every pushed item.
    let saved = load_subscription_options(app.store.as_ref(), ext.id(), uid, msg.chat.id.0).await?;
    if let Err(e) = ext.resolve_options(&saved, &tokens) {
        ui::send_page(
            bot,
            msg.chat.id,
            ui::compose(
                "参数错误",
                None,
                &[ui::section("详情", &html::escape(&e.to_string()))],
            ),
            None,
        )
        .await?;
        return Ok(());
    }
    let canonical = app.registry.canonicalize_feed(&url).to_string();
    let existing = app.store.list_for_chat(msg.chat.id.0).await?;
    let raw_args = tokens.join(" ");
    if let Some(dup) = existing.iter().find(|s| {
        s.source_ref == canonical
            || url::Url::parse(&s.source_ref)
                .ok()
                .is_some_and(|u| app.registry.canonicalize_feed(&u).as_str() == canonical)
    }) {
        if !dup.enabled {
            let new_args = (!raw_args.is_empty()).then_some(raw_args.as_str());
            app.store
                .set_subscription_enabled(
                    dup.id,
                    msg.chat.id.0,
                    true,
                    new_args,
                    OffsetDateTime::now_utc(),
                )
                .await?;
            ui::send_page(
                bot,
                msg.chat.id,
                ui::compose(
                    "已恢复订阅",
                    Some("该已停用的订阅已重新启用并重置失败计数。"),
                    &[ui::section(
                        "订阅 id",
                        &ui::placeholder(&dup.id.to_string()),
                    )],
                ),
                None,
            )
            .await?;
            return Ok(());
        }
        if raw_args != dup.raw_args {
            app.store
                .set_subscription_enabled(
                    dup.id,
                    msg.chat.id.0,
                    true,
                    Some(raw_args.as_str()),
                    dup.next_due_at,
                )
                .await?;
            let (lead, sections) = if raw_args.is_empty() {
                (
                    "已清空附加参数，后续推送将使用默认参数。",
                    vec![ui::section(
                        "订阅 id",
                        &ui::placeholder(&dup.id.to_string()),
                    )],
                )
            } else {
                (
                    "后续推送将使用新的参数。",
                    vec![
                        ui::section("订阅 id", &ui::placeholder(&dup.id.to_string())),
                        ui::section("参数", &ui::placeholder(&raw_args)),
                    ],
                )
            };
            ui::send_page(
                bot,
                msg.chat.id,
                ui::compose("已更新订阅参数", Some(lead), &sections),
                None,
            )
            .await?;
            return Ok(());
        }
        ui::send_page(
            bot,
            msg.chat.id,
            ui::compose(
                "已存在相同订阅",
                Some("该来源已经在本会话的订阅列表中。"),
                &[ui::section(
                    "订阅 id",
                    &ui::placeholder(&dup.id.to_string()),
                )],
            ),
            None,
        )
        .await?;
        return Ok(());
    }
    if existing.len() >= MAX_SUBS_PER_CHAT {
        ui::send_page(
            bot,
            msg.chat.id,
            ui::compose(
                "订阅数量已达上限",
                Some(&format!(
                    "每个会话最多 {MAX_SUBS_PER_CHAT} 个订阅，请先用 /unsub 删除不需要的订阅。"
                )),
                &[],
            ),
            None,
        )
        .await?;
        return Ok(());
    }
    let sub = Subscription {
        id: Uuid::new_v4(),
        chat_id: msg.chat.id.0,
        user_id: uid,
        extractor_id: ext.id().into(),
        source_ref: canonical,
        raw_args,
        cursor: None,
        interval_secs: i64::try_from(app.sub_interval.as_secs()).unwrap_or(i64::MAX),
        enabled: true,
        // Poll soon so the seen set is filled and the source is validated.
        next_due_at: OffsetDateTime::now_utc(),
        fail_count: 0,
        needs_login: false,
    };
    app.store.insert_subscription(&sub).await?;
    ui::send_page(
        bot,
        msg.chat.id,
        ui::compose(
            "已订阅",
            Some(&format!(
                "{}：首次拉取只记录已有内容，之后有新内容才推送。",
                ext.display_name()
            )),
            &[ui::section(
                "订阅 id",
                &ui::placeholder(&sub.id.to_string()),
            )],
        ),
        None,
    )
    .await?;
    Ok(())
}

fn feed_examples(registry: &ExtractorRegistry) -> String {
    let lines: Vec<String> = registry
        .all()
        .iter()
        .filter(|e| !e.feed_examples().is_empty())
        .map(|e| {
            let shapes = e
                .feed_examples()
                .iter()
                .map(|u| ui::placeholder(u))
                .collect::<Vec<_>>()
                .join("\n");
            let note = if e.feed_requires_login() {
                "（需登录）"
            } else {
                ""
            };
            format!("{}{note}\n{shapes}", html::escape(e.display_name()))
        })
        .collect();
    if lines.is_empty() {
        "（暂无）".into()
    } else {
        ui::join_blocks(&lines)
    }
}

pub(super) async fn unsubscribe(
    bot: &crate::app::TgBot,
    msg: &Message,
    app: &App,
    rest: String,
) -> anyhow::Result<()> {
    let trimmed = rest.trim();
    let Ok(id) = Uuid::parse_str(trimmed) else {
        let usage = ui::section("用法", &format!("/unsub {}", ui::placeholder("<订阅id>")));
        let list = app.store.list_for_chat(msg.chat.id.0).await?;
        if list.is_empty() {
            ui::send_page(
                bot,
                msg.chat.id,
                ui::compose(
                    "取消订阅",
                    Some("订阅 id 可在 /subs 查看。"),
                    &[usage, ui::section("下一步", "/sub 加链接")],
                ),
                None,
            )
            .await?;
        } else {
            for page in format_sub_pages(
                "取消订阅",
                Some("订阅 id 可在 /subs 查看。"),
                &[usage],
                &list,
                &[],
            ) {
                ui::send_page(bot, msg.chat.id, page, None).await?;
            }
        }
        return Ok(());
    };
    let uid = user_id(msg);
    if !app.can_manage_chat(msg.chat.id, uid, is_private(msg)).await {
        ui::send_page(bot, msg.chat.id, admin_only("管理本群订阅"), None).await?;
        return Ok(());
    }
    let ok = app.store.delete_subscription(id, msg.chat.id.0).await?;
    let (heading, lead, next) = if ok {
        (
            "已取消订阅",
            "该来源不会再推送到本会话。",
            "/subs 查看剩余订阅",
        )
    } else {
        ("没找到该订阅", "请核对订阅 id。", "/subs 查看本会话订阅")
    };
    ui::send_page(
        bot,
        msg.chat.id,
        ui::compose(heading, Some(lead), &[ui::section("下一步", next)]),
        None,
    )
    .await?;
    Ok(())
}

pub(super) async fn list_subs(
    bot: &crate::app::TgBot,
    msg: &Message,
    app: &App,
) -> anyhow::Result<()> {
    let pages = subs_pages(app, msg.chat.id.0).await?;
    for (text, kb) in pages {
        ui::send_page(bot, msg.chat.id, text, kb).await?;
    }
    Ok(())
}

pub(crate) async fn subs_pages(
    app: &App,
    chat_id: i64,
) -> anyhow::Result<Vec<(String, Option<InlineKeyboardMarkup>)>> {
    let list = app.store.list_for_chat(chat_id).await?;
    Ok(subs_pages_from_list(&list))
}

pub(crate) fn subs_pages_from_list(
    list: &[Subscription],
) -> Vec<(String, Option<InlineKeyboardMarkup>)> {
    if list.is_empty() {
        return vec![(
            ui::compose(
                "订阅",
                Some("当前没有订阅。"),
                &[ui::section("下一步", "/sub 加链接")],
            ),
            None,
        )];
    }
    let suffix = subs_cancel_section();
    format_sub_pages_with_controls("订阅", None, &[], list, &[suffix])
}

pub(crate) fn subs_page_index(list: &[Subscription], target: Uuid) -> Option<usize> {
    if list.is_empty() {
        return None;
    }
    let items: Vec<String> = list
        .iter()
        .enumerate()
        .map(|(i, s)| format_sub_entry(i + 1, s))
        .collect();
    let suffix = subs_cancel_section();
    sub_page_ranges("订阅", None, &[], &items, &[suffix])
        .into_iter()
        .position(|range| list[range].iter().any(|s| s.id == target))
}

fn subs_cancel_section() -> String {
    ui::section(
        "取消",
        &format!(
            "点击下方按钮，或发送 /unsub {}",
            ui::placeholder("<订阅id>")
        ),
    )
}

fn parse_sub_url(raw: &str) -> Option<url::Url> {
    if let Ok(url) = url::Url::parse(raw) {
        return matches!(url.scheme(), "http" | "https").then_some(url);
    }
    if !raw.contains("://") && raw.contains('.') {
        let url = url::Url::parse(&format!("https://{raw}")).ok()?;
        if url.host_str().is_some_and(|h| h.contains('.')) {
            return Some(url);
        }
    }
    None
}

fn format_sub_entry(index: usize, s: &Subscription) -> String {
    let status = if !s.enabled {
        "  （已停用）".to_string()
    } else if s.needs_login {
        format!("  （需重新登录：/login {}）", html::escape(&s.extractor_id))
    } else {
        String::new()
    };
    let args = if s.raw_args.is_empty() {
        String::new()
    } else {
        format!("  {}", ui::placeholder(&s.raw_args))
    };
    format!(
        "<b>#{index}</b>  <code>{}</code>  {}{args}{status}\n{}",
        s.id,
        html::escape(&s.extractor_id),
        html::escape(&s.source_ref)
    )
}

fn sub_controls(subs: &[(usize, &Subscription)]) -> Option<InlineKeyboardMarkup> {
    if subs.is_empty() {
        return None;
    }
    let rows = subs
        .iter()
        .map(|(num, s)| {
            let id = s.id.to_string();
            let toggle_label = if s.enabled {
                format!("#{num} 停用")
            } else {
                format!("#{num} 恢复")
            };
            vec![
                (toggle_label, UiCallback::ToggleSub(id.clone())),
                (format!("#{num} 退订"), UiCallback::Unsub(id)),
            ]
        })
        .collect();
    Some(ui::keyboard(rows))
}

fn format_sub_pages(
    heading: &str,
    lead: Option<&str>,
    prefix_sections: &[String],
    list: &[Subscription],
    suffix_sections: &[String],
) -> Vec<String> {
    format_sub_pages_with_controls(heading, lead, prefix_sections, list, suffix_sections)
        .into_iter()
        .map(|(text, _)| text)
        .collect()
}

fn sub_page_ranges(
    heading: &str,
    lead: Option<&str>,
    prefix_sections: &[String],
    items: &[String],
    suffix_sections: &[String],
) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut start = 0;
    while start < items.len() {
        let mut end = start + 1;
        while end < items.len() && end - start < MAX_SUBS_PER_PAGE {
            let candidate_body = ui::join_blocks(&items[start..=end]);
            let mut sections = Vec::new();
            if ranges.is_empty() {
                sections.extend_from_slice(prefix_sections);
            }
            sections.push(ui::section("本会话订阅", &candidate_body));
            if end + 1 == items.len() {
                sections.extend_from_slice(suffix_sections);
            }
            let page = ui::compose(
                heading,
                if ranges.is_empty() { lead } else { None },
                &sections,
            );
            if crate::caption::utf16_len(&page) <= crate::caption::TEXT_LIMIT {
                end += 1;
            } else {
                break;
            }
        }
        ranges.push(start..end);
        start = end;
    }
    ranges
}

fn format_sub_pages_with_controls(
    heading: &str,
    lead: Option<&str>,
    prefix_sections: &[String],
    list: &[Subscription],
    suffix_sections: &[String],
) -> Vec<(String, Option<InlineKeyboardMarkup>)> {
    let items: Vec<String> = list
        .iter()
        .enumerate()
        .map(|(i, s)| format_sub_entry(i + 1, s))
        .collect();
    let ranges = sub_page_ranges(heading, lead, prefix_sections, &items, suffix_sections);
    let mut pages = Vec::with_capacity(ranges.len());
    for range in ranges {
        let start = range.start;
        let end = range.end;
        let body = ui::join_blocks(&items[start..end]);
        let mut sections = Vec::new();
        if pages.is_empty() {
            sections.extend_from_slice(prefix_sections);
        }
        sections.push(ui::section("本会话订阅", &body));
        if end == items.len() {
            sections.extend_from_slice(suffix_sections);
        }
        let slice: Vec<(usize, &Subscription)> = list[start..end]
            .iter()
            .enumerate()
            .map(|(offset, s)| (start + offset + 1, s))
            .collect();
        pages.push((
            ui::compose(
                heading,
                if pages.is_empty() { lead } else { None },
                &sections,
            ),
            sub_controls(&slice),
        ));
    }
    pages
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sub_pages_split_under_telegram_limit() {
        let long_url = format!("https://example.com/{}", "a".repeat(200));
        let subs: Vec<Subscription> = (0..30)
            .map(|_| Subscription {
                id: Uuid::new_v4(),
                chat_id: 1,
                user_id: 1,
                extractor_id: "pixiv".into(),
                source_ref: long_url.clone(),
                raw_args: String::new(),
                cursor: None,
                interval_secs: 3600,
                enabled: true,
                next_due_at: OffsetDateTime::now_utc(),
                fail_count: 0,
                needs_login: false,
            })
            .collect();
        let pages = format_sub_pages("订阅", None, &[], &subs, &[ui::section("取消", "/unsub")]);
        assert!(pages.len() >= 2);
        for page in pages {
            assert!(crate::caption::utf16_len(&page) <= crate::caption::TEXT_LIMIT);
        }
        assert_eq!(subs_page_index(&subs, subs[0].id), Some(0));
        assert!(subs_page_index(&subs, subs[29].id).is_some_and(|idx| idx >= 1));
    }

    #[test]
    fn parse_sub_url_accepts_bare_domains_and_rejects_non_web() {
        assert_eq!(
            parse_sub_url("space.bilibili.com/2").unwrap().as_str(),
            "https://space.bilibili.com/2"
        );
        assert_eq!(
            parse_sub_url("x.com/jack").unwrap().as_str(),
            "https://x.com/jack"
        );
        assert_eq!(
            parse_sub_url("https://pixiv.net/users/1").unwrap().as_str(),
            "https://pixiv.net/users/1"
        );
        assert!(parse_sub_url("ftp://example.com/feed").is_none());
        assert!(parse_sub_url("+q:1080").is_none());
        assert!(parse_sub_url("localhost/feed").is_none());
    }
}
