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
const MAX_SUBS_PER_PAGE: usize = 8;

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
        Some("支持按 #序号、短 ID、完整 UUID 或订阅链接退订。"),
        &[ui::section(
            "用法",
            &format!(
                "/unsub {}\n示例：<code>/unsub 1</code> · <code>/unsub 550e8400</code> · <code>/unsub &lt;链接&gt;</code>",
                ui::placeholder("<#序号 | 短ID | 链接>")
            ),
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
        title: None,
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
    let short_id = short_sub_id(sub.id);
    ui::send_page(
        bot,
        msg.chat.id,
        ui::compose(
            "已订阅",
            Some(&format!(
                "{}：首次拉取同步名称并记录已有内容，之后有新内容才推送。",
                ext.display_name()
            )),
            &[ui::section(
                "订阅 ID",
                &format!(
                    "{}（完整：{}）",
                    ui::placeholder(&short_id),
                    ui::placeholder(&sub.id.to_string())
                ),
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UnsubMatch {
    Empty,
    Found(Uuid),
    NotFound,
    Ambiguous(Vec<Uuid>),
}

pub(crate) fn resolve_unsub_target(
    raw: &str,
    list: &[Subscription],
    registry: &ExtractorRegistry,
) -> UnsubMatch {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return UnsubMatch::Empty;
    }
    if let Ok(id) = Uuid::parse_str(trimmed) {
        return if list.iter().any(|s| s.id == id) {
            UnsubMatch::Found(id)
        } else {
            UnsubMatch::NotFound
        };
    }
    if let Some(num_raw) = trimmed.strip_prefix('#') {
        return match num_raw.parse::<usize>() {
            Ok(idx) if idx >= 1 => list
                .get(idx - 1)
                .map(|s| UnsubMatch::Found(s.id))
                .unwrap_or(UnsubMatch::NotFound),
            _ => UnsubMatch::NotFound,
        };
    }
    if trimmed.len() < 4 && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return match trimmed.parse::<usize>() {
            Ok(idx) if idx >= 1 => list
                .get(idx - 1)
                .map(|s| UnsubMatch::Found(s.id))
                .unwrap_or(UnsubMatch::NotFound),
            _ => UnsubMatch::NotFound,
        };
    }
    if let Some(url) = parse_sub_url(trimmed) {
        let canon = registry.canonicalize_feed(&url).to_string();
        if let Some(found) = list.iter().find(|s| {
            s.source_ref == canon
                || s.source_ref == url.as_str()
                || url::Url::parse(&s.source_ref)
                    .ok()
                    .is_some_and(|u| registry.canonicalize_feed(&u).as_str() == canon)
        }) {
            return UnsubMatch::Found(found.id);
        }
        return UnsubMatch::NotFound;
    }
    let hex_prefix: String = trimmed
        .chars()
        .filter(|c| *c != '-')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if hex_prefix.len() >= 4 && hex_prefix.chars().all(|c| c.is_ascii_hexdigit()) {
        let matches: Vec<Uuid> = list
            .iter()
            .filter(|s| s.id.simple().to_string().starts_with(&hex_prefix))
            .map(|s| s.id)
            .collect();
        return match matches.as_slice() {
            [] => UnsubMatch::NotFound,
            [only] => UnsubMatch::Found(*only),
            _ => UnsubMatch::Ambiguous(matches),
        };
    }
    UnsubMatch::NotFound
}

pub(super) async fn unsubscribe(
    bot: &crate::app::TgBot,
    msg: &Message,
    app: &App,
    rest: String,
) -> anyhow::Result<()> {
    let trimmed = rest.trim();
    let list = app.store.list_for_chat(msg.chat.id.0).await?;
    if trimmed.is_empty() {
        if list.is_empty() {
            let mut html = usage_unsub();
            html.push_str(&ui::section("下一步", "/sub 加链接"));
            ui::send_page(bot, msg.chat.id, html, None).await?;
        } else {
            let (text, kb) = subs_page_from_list(&list, &app.registry, 0);
            ui::send_page(bot, msg.chat.id, text, kb).await?;
        }
        return Ok(());
    }
    let uid = user_id(msg);
    if !app.can_manage_chat(msg.chat.id, uid, is_private(msg)).await {
        ui::send_page(bot, msg.chat.id, admin_only("管理本群订阅"), None).await?;
        return Ok(());
    }
    match resolve_unsub_target(trimmed, &list, &app.registry) {
        UnsubMatch::Found(id) => {
            let label = list
                .iter()
                .find(|s| s.id == id)
                .map(|s| {
                    s.title
                        .as_deref()
                        .filter(|t| !t.trim().is_empty())
                        .unwrap_or(&s.source_ref)
                        .to_string()
                })
                .unwrap_or_else(|| short_sub_id(id));
            let ok = app.store.delete_subscription(id, msg.chat.id.0).await?;
            let (heading, lead) = if ok {
                ("已取消订阅", format!("已退订：{label}"))
            } else {
                ("没找到该订阅", "该订阅可能已被删除。".into())
            };
            ui::send_page(
                bot,
                msg.chat.id,
                ui::compose(
                    heading,
                    Some(&lead),
                    &[ui::section("下一步", "/subs 查看剩余订阅")],
                ),
                None,
            )
            .await?;
        }
        UnsubMatch::Ambiguous(ids) => {
            let candidates = ids
                .into_iter()
                .map(|id| ui::placeholder(&id.to_string()[..12]))
                .collect::<Vec<_>>()
                .join(" · ");
            ui::send_page(
                bot,
                msg.chat.id,
                ui::compose(
                    "匹配到多个订阅",
                    Some("请输入更长的 ID 前缀，或直接使用 /subs 中的 #序号。"),
                    &[ui::section("候选", &candidates)],
                ),
                None,
            )
            .await?;
        }
        UnsubMatch::NotFound | UnsubMatch::Empty => {
            ui::send_page(
                bot,
                msg.chat.id,
                ui::compose(
                    "没找到该订阅",
                    Some("支持 #序号（如 /unsub 1）、短 ID（如 /unsub 550e8400）、完整 UUID 或订阅链接。"),
                    &[ui::section("下一步", "/subs 查看本会话订阅")],
                ),
                None,
            )
            .await?;
        }
    }
    Ok(())
}

pub(super) async fn list_subs(
    bot: &crate::app::TgBot,
    msg: &Message,
    app: &App,
) -> anyhow::Result<()> {
    let (text, kb) = subs_page_view(app, msg.chat.id.0, 0).await?;
    ui::send_page(bot, msg.chat.id, text, kb).await?;
    Ok(())
}

pub(crate) async fn subs_page_view(
    app: &App,
    chat_id: i64,
    requested_page: usize,
) -> anyhow::Result<(String, Option<InlineKeyboardMarkup>)> {
    let list = app.store.list_for_chat(chat_id).await?;
    Ok(subs_page_from_list(&list, &app.registry, requested_page))
}

pub(crate) fn subs_page_from_list(
    list: &[Subscription],
    registry: &ExtractorRegistry,
    requested_page: usize,
) -> (String, Option<InlineKeyboardMarkup>) {
    let mut pages = subs_pages_from_list(list, registry);
    let idx = requested_page.min(pages.len().saturating_sub(1));
    pages.swap_remove(idx)
}

pub(crate) fn subs_pages_from_list(
    list: &[Subscription],
    registry: &ExtractorRegistry,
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
    format_sub_pages_with_controls("订阅", list, registry, &[suffix])
}

pub(crate) fn subs_page_index(
    list: &[Subscription],
    registry: &ExtractorRegistry,
    target: Uuid,
) -> Option<usize> {
    if list.is_empty() {
        return None;
    }
    let items: Vec<String> = list
        .iter()
        .enumerate()
        .map(|(i, s)| format_sub_entry(i + 1, s, registry))
        .collect();
    let suffix = subs_cancel_section();
    sub_page_ranges("订阅", &items, &[suffix])
        .into_iter()
        .position(|range| list[range].iter().any(|s| s.id == target))
}

fn subs_cancel_section() -> String {
    ui::section(
        "管理",
        &format!(
            "点击下方按钮停用/退订，或发送 /unsub {}",
            ui::placeholder("<#序号 | 短ID | 链接>")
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

fn short_sub_id(id: Uuid) -> String {
    let s = id.simple().to_string();
    s[..8].to_string()
}

fn compact_source_label(source_ref: &str) -> String {
    let trimmed = source_ref
        .strip_prefix("https://")
        .or_else(|| source_ref.strip_prefix("http://"))
        .unwrap_or(source_ref)
        .trim_end_matches('/');
    const MAX_CHARS: usize = 56;
    if trimmed.chars().count() <= MAX_CHARS {
        trimmed.to_string()
    } else {
        let head: String = trimmed.chars().take(MAX_CHARS - 1).collect();
        format!("{head}…")
    }
}

fn format_sub_entry(index: usize, s: &Subscription, registry: &ExtractorRegistry) -> String {
    let platform = registry
        .by_id(&s.extractor_id)
        .map(|e| e.display_name())
        .unwrap_or(&s.extractor_id);
    let title_part = s
        .title
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(|t| format!(" · <b>{}</b>", html::escape(t)))
        .unwrap_or_default();
    let status = if !s.enabled {
        "  （已停用）".to_string()
    } else if s.needs_login {
        format!("  （需登录：/login {}）", html::escape(&s.extractor_id))
    } else if s.fail_count > 0 {
        format!("  （重试中：失败 {} 次）", s.fail_count)
    } else {
        String::new()
    };
    let args = if s.raw_args.is_empty() {
        String::new()
    } else {
        format!("  {}", ui::placeholder(&s.raw_args))
    };
    let link_line = if s.source_ref.starts_with("https://") || s.source_ref.starts_with("http://") {
        format!(
            "<a href=\"{}\">{}</a>",
            html::escape(&s.source_ref),
            html::escape(&compact_source_label(&s.source_ref))
        )
    } else {
        html::escape(&s.source_ref)
    };
    format!(
        "<b>#{index}</b>  {}{title_part}  <code>{}</code>{args}{status}\n{link_line}",
        html::escape(platform),
        short_sub_id(s.id),
    )
}

fn sub_controls(
    subs: &[(usize, &Subscription)],
    page_idx: usize,
    total_pages: usize,
) -> Option<InlineKeyboardMarkup> {
    if subs.is_empty() {
        return None;
    }
    let mut rows: Vec<Vec<(String, UiCallback)>> = subs
        .iter()
        .map(|(num, s)| {
            let id = s.id.to_string();
            let toggle_label = if s.enabled {
                format!("#{num} 停用")
            } else {
                format!("#{num} 恢复")
            };
            vec![
                (
                    toggle_label,
                    UiCallback::ToggleSub {
                        id: id.clone(),
                        page: page_idx,
                    },
                ),
                (
                    format!("#{num} 退订"),
                    UiCallback::Unsub { id, page: page_idx },
                ),
            ]
        })
        .collect();
    if total_pages > 1 {
        let mut nav = Vec::with_capacity(3);
        if page_idx > 0 {
            nav.push(("◀ 上一页".into(), UiCallback::SubsPage(page_idx - 1)));
        }
        nav.push((
            format!("第 {}/{} 页", page_idx + 1, total_pages),
            UiCallback::SubsPage(page_idx),
        ));
        if page_idx + 1 < total_pages {
            nav.push(("下一页 ▶".into(), UiCallback::SubsPage(page_idx + 1)));
        }
        rows.push(nav);
    }
    Some(ui::keyboard(rows))
}

fn sub_page_ranges(
    heading: &str,
    items: &[String],
    suffix_sections: &[String],
) -> Vec<Range<usize>> {
    let lead_probe = Some("共 99 条 · 第 99/99 页");
    let mut ranges = Vec::new();
    let mut start = 0;
    while start < items.len() {
        let mut end = start + 1;
        while end < items.len() && end - start < MAX_SUBS_PER_PAGE {
            let candidate_body = ui::join_blocks(&items[start..=end]);
            let mut sections = vec![ui::section("本会话订阅", &candidate_body)];
            sections.extend_from_slice(suffix_sections);
            let page = ui::compose(heading, lead_probe, &sections);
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
    list: &[Subscription],
    registry: &ExtractorRegistry,
    suffix_sections: &[String],
) -> Vec<(String, Option<InlineKeyboardMarkup>)> {
    let items: Vec<String> = list
        .iter()
        .enumerate()
        .map(|(i, s)| format_sub_entry(i + 1, s, registry))
        .collect();
    let ranges = sub_page_ranges(heading, &items, suffix_sections);
    let total_pages = ranges.len();
    let mut pages = Vec::with_capacity(total_pages);
    for (page_idx, range) in ranges.into_iter().enumerate() {
        let start = range.start;
        let end = range.end;
        let body = ui::join_blocks(&items[start..end]);
        let mut sections = vec![ui::section("本会话订阅", &body)];
        sections.extend_from_slice(suffix_sections);
        let lead = if total_pages > 1 {
            format!(
                "共 {} 条 · 第 {}/{} 页",
                list.len(),
                page_idx + 1,
                total_pages
            )
        } else {
            format!("共 {} 条", list.len())
        };
        let slice: Vec<(usize, &Subscription)> = list[start..end]
            .iter()
            .enumerate()
            .map(|(offset, s)| (start + offset + 1, s))
            .collect();
        pages.push((
            ui::compose(heading, Some(&lead), &sections),
            sub_controls(&slice, page_idx, total_pages),
        ));
    }
    pages
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sub_pages_paginate_under_telegram_limit_and_show_titles() {
        let registry = ExtractorRegistry::builtin();
        let long_url = format!("https://pixiv.net/users/{}", "1".repeat(120));
        let subs: Vec<Subscription> = (0..20)
            .map(|i| Subscription {
                id: Uuid::new_v4(),
                chat_id: 1,
                user_id: 1,
                extractor_id: "pixiv".into(),
                source_ref: long_url.clone(),
                title: (i == 0).then(|| "画师A <test>".into()),
                raw_args: if i == 0 { "-ai".into() } else { String::new() },
                cursor: None,
                interval_secs: 3600,
                enabled: true,
                next_due_at: OffsetDateTime::now_utc(),
                fail_count: if i == 1 { 2 } else { 0 },
                needs_login: false,
            })
            .collect();
        let pages = subs_pages_from_list(&subs, &registry);
        assert_eq!(pages.len(), 3);
        for (page, kb) in &pages {
            assert!(crate::caption::utf16_len(page) <= crate::caption::TEXT_LIMIT);
            assert!(kb.is_some());
        }
        assert!(pages[0].0.contains("Pixiv · <b>画师A &lt;test&gt;</b>"));
        assert!(pages[0].0.contains("<code>-ai</code>"));
        assert!(pages[0].0.contains("重试中：失败 2 次"));
        assert!(pages[0].0.contains("第 1/3 页"));
        assert_eq!(subs_page_index(&subs, &registry, subs[0].id), Some(0));
        assert_eq!(subs_page_index(&subs, &registry, subs[19].id), Some(2));
    }

    #[test]
    fn resolve_unsub_matches_index_short_id_full_uuid_and_url() {
        let registry = ExtractorRegistry::builtin();
        let id1 = Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap();
        let id2 = Uuid::parse_str("550e9999-e29b-41d4-a716-446655440000").unwrap();
        let list = vec![
            Subscription {
                id: id1,
                chat_id: 1,
                user_id: 1,
                extractor_id: "bilibili".into(),
                source_ref: "https://space.bilibili.com/2".into(),
                title: Some("UP1".into()),
                raw_args: String::new(),
                cursor: None,
                interval_secs: 3600,
                enabled: true,
                next_due_at: OffsetDateTime::now_utc(),
                fail_count: 0,
                needs_login: false,
            },
            Subscription {
                id: id2,
                chat_id: 1,
                user_id: 1,
                extractor_id: "pixiv".into(),
                source_ref: "https://pixiv.net/users/9".into(),
                title: Some("Artist".into()),
                raw_args: String::new(),
                cursor: None,
                interval_secs: 3600,
                enabled: true,
                next_due_at: OffsetDateTime::now_utc(),
                fail_count: 0,
                needs_login: false,
            },
        ];

        assert_eq!(
            resolve_unsub_target("1", &list, &registry),
            UnsubMatch::Found(id1)
        );
        assert_eq!(
            resolve_unsub_target("#2", &list, &registry),
            UnsubMatch::Found(id2)
        );
        assert_eq!(
            resolve_unsub_target("550e8400", &list, &registry),
            UnsubMatch::Found(id1)
        );
        assert_eq!(
            resolve_unsub_target("550e", &list, &registry),
            UnsubMatch::Ambiguous(vec![id1, id2])
        );
        assert_eq!(
            resolve_unsub_target(&id2.to_string(), &list, &registry),
            UnsubMatch::Found(id2)
        );
        assert_eq!(
            resolve_unsub_target("https://m.bilibili.com/space/2", &list, &registry),
            UnsubMatch::Found(id1)
        );
        assert_eq!(
            resolve_unsub_target("99", &list, &registry),
            UnsubMatch::NotFound
        );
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
