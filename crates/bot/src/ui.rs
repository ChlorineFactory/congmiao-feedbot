//! Shared HTML layout and inline-keyboard helpers for command replies.

use crate::app::TgBot;
use feedbot_core::extract::Extractor;
use std::sync::Arc;
use teloxide::payloads::{EditMessageTextSetters, SendMessageSetters};
use teloxide::prelude::*;
use teloxide::types::{ChatId, InlineKeyboardButton, InlineKeyboardMarkup, MessageId};
use teloxide::utils::html;

pub fn title(name: &str) -> String {
    format!("<b>{}</b>", html::escape(name))
}

pub fn title_with_id(name: &str, id: &str) -> String {
    format!("{} ({})", title(name), placeholder(id))
}

pub fn lead(text: &str) -> String {
    html::escape(text)
}

pub fn compose(name: &str, lead_plain: Option<&str>, sections: &[String]) -> String {
    let mut out = title(name);
    if let Some(text) = lead_plain.filter(|s| !s.is_empty()) {
        out.push('\n');
        out.push_str(&lead(text));
    }
    for s in sections {
        out.push_str(s);
    }
    out
}

pub fn section(heading: &str, body: &str) -> String {
    if body.is_empty() {
        return format!("\n<b>{}</b>", html::escape(heading));
    }
    format!(
        "\n<b>{}</b>\n<blockquote>{}</blockquote>",
        html::escape(heading),
        body
    )
}

pub fn section_expandable(heading: &str, body: &str) -> String {
    if body.is_empty() {
        return format!("\n<b>{}</b>", html::escape(heading));
    }
    format!(
        "\n<b>{}</b>\n<blockquote expandable>{}</blockquote>",
        html::escape(heading),
        body
    )
}

pub fn placeholder(s: &str) -> String {
    format!("<code>{}</code>", html::escape(s))
}

pub fn cmd_line(cmd: &str, desc: &str) -> String {
    format!("{} — {}", cmd, html::escape(desc))
}

pub fn platform_block(ext: &dyn Extractor) -> String {
    let auth = if ext.auth().is_some() {
        "需要登录"
    } else {
        "无需登录"
    };
    format!(
        "<code>{}</code>  {}\n{auth}",
        html::escape(ext.id()),
        html::escape(ext.display_name())
    )
}

pub fn join_blocks(blocks: &[String]) -> String {
    blocks.join("\n\n")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiCallback {
    HelpOverview,
    HelpPlatform(String),
    Login(String),
    Set(String),
    SetOpt {
        platform: String,
        key: String,
        val: String,
    },
    SetReset(String),
    Logout(String),
    CancelLogin,
    SubsPage(usize),
    ToggleSub {
        id: String,
        page: usize,
    },
    Unsub {
        id: String,
        page: usize,
    },
}

pub fn encode(cb: &UiCallback) -> String {
    match cb {
        UiCallback::HelpOverview => "ui:help".into(),
        UiCallback::HelpPlatform(id) => format!("ui:help:{id}"),
        UiCallback::Login(id) => format!("ui:login:{id}"),
        UiCallback::Set(id) => format!("ui:set:{id}"),
        UiCallback::SetOpt { platform, key, val } => format!("ui:setv:{platform}:{key}:{val}"),
        UiCallback::SetReset(id) => format!("ui:setr:{id}"),
        UiCallback::Logout(id) => format!("ui:logout:{id}"),
        UiCallback::CancelLogin => "ui:cancel".into(),
        UiCallback::SubsPage(page) => format!("ui:subp:{page}"),
        UiCallback::ToggleSub { id, page } => format!("ui:subt:{id}:{page}"),
        UiCallback::Unsub { id, page } => format!("ui:subd:{id}:{page}"),
    }
}

pub fn decode(data: &str) -> Option<UiCallback> {
    let rest = data.strip_prefix("ui:")?;
    match rest {
        "help" => return Some(UiCallback::HelpOverview),
        "cancel" => return Some(UiCallback::CancelLogin),
        _ => {}
    }
    let (kind, id) = rest.split_once(':')?;
    if id.is_empty() {
        return None;
    }
    match kind {
        "help" => Some(UiCallback::HelpPlatform(id.into())),
        "login" => Some(UiCallback::Login(id.into())),
        "set" => Some(UiCallback::Set(id.into())),
        "setv" => {
            let (platform, kv) = id.split_once(':')?;
            let (key, val) = kv.split_once(':')?;
            if platform.is_empty() || key.is_empty() || val.is_empty() {
                return None;
            }
            Some(UiCallback::SetOpt {
                platform: platform.into(),
                key: key.into(),
                val: val.into(),
            })
        }
        "setr" => Some(UiCallback::SetReset(id.into())),
        "logout" => Some(UiCallback::Logout(id.into())),
        "subp" => id.parse::<usize>().ok().map(UiCallback::SubsPage),
        "subt" => {
            let (sub_id, page) = parse_sub_cb_target(id)?;
            Some(UiCallback::ToggleSub { id: sub_id, page })
        }
        "subd" => {
            let (sub_id, page) = parse_sub_cb_target(id)?;
            Some(UiCallback::Unsub { id: sub_id, page })
        }
        _ => None,
    }
}

fn parse_sub_cb_target(raw: &str) -> Option<(String, usize)> {
    if let Some((id, page_raw)) = raw.split_once(':') {
        if id.is_empty() {
            return None;
        }
        let page = page_raw.parse::<usize>().ok()?;
        Some((id.to_string(), page))
    } else {
        (!raw.is_empty()).then(|| (raw.to_string(), 0))
    }
}

pub fn keyboard(rows: Vec<Vec<(String, UiCallback)>>) -> InlineKeyboardMarkup {
    let mapped = rows
        .into_iter()
        .map(|row| {
            row.into_iter()
                .map(|(label, cb)| InlineKeyboardButton::callback(label, encode(&cb)))
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    InlineKeyboardMarkup::new(mapped)
}

pub fn platform_keyboard(
    action: fn(String) -> UiCallback,
    platforms: &[(&str, &str)],
) -> Option<InlineKeyboardMarkup> {
    if platforms.is_empty() {
        return None;
    }
    let mut rows = Vec::new();
    for chunk in platforms.chunks(3) {
        let row = chunk
            .iter()
            .map(|(id, label)| ((*label).to_string(), action((*id).to_string())))
            .collect();
        rows.push(row);
    }
    Some(keyboard(rows))
}

pub fn help_platform_keyboard(id: &str, can_login: bool) -> InlineKeyboardMarkup {
    let mut row = vec![("全部命令".into(), UiCallback::HelpOverview)];
    if can_login {
        row.push(("登录".into(), UiCallback::Login(id.into())));
    }
    row.push(("默认参数".into(), UiCallback::Set(id.into())));
    keyboard(vec![row])
}

pub fn set_view_keyboard(id: &str, can_login: bool) -> InlineKeyboardMarkup {
    let mut row = vec![
        ("全部命令".into(), UiCallback::HelpOverview),
        ("平台帮助".into(), UiCallback::HelpPlatform(id.into())),
    ];
    if can_login {
        row.push(("登录".into(), UiCallback::Login(id.into())));
    }
    keyboard(vec![row])
}

pub fn named_platforms(all: &[Arc<dyn Extractor>], auth_only: bool) -> Vec<(&str, &str)> {
    all.iter()
        .filter(|e| !auth_only || e.auth().is_some())
        .map(|e| (e.id(), e.display_name()))
        .collect()
}

pub async fn send_page(
    bot: &TgBot,
    chat_id: ChatId,
    html: impl Into<String>,
    markup: Option<InlineKeyboardMarkup>,
) -> anyhow::Result<()> {
    let mut req = bot.send_message(chat_id, html.into());
    if let Some(kb) = markup {
        req = req.reply_markup(kb);
    }
    req.await?;
    Ok(())
}

pub async fn edit_page(
    bot: &TgBot,
    chat_id: ChatId,
    message_id: MessageId,
    html: impl Into<String>,
    markup: Option<InlineKeyboardMarkup>,
) -> anyhow::Result<()> {
    let mut req = bot.edit_message_text(chat_id, message_id, html.into());
    if let Some(kb) = markup {
        req = req.reply_markup(kb);
    }
    req.await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_callback_data() {
        let cases = [
            UiCallback::HelpOverview,
            UiCallback::HelpPlatform("pixiv".into()),
            UiCallback::Login("pixiv".into()),
            UiCallback::Set("pixiv".into()),
            UiCallback::SetOpt {
                platform: "bilibili".into(),
                key: "q".into(),
                val: "1080".into(),
            },
            UiCallback::SetOpt {
                platform: "pixiv".into(),
                key: "ai".into(),
                val: "~".into(),
            },
            UiCallback::SetReset("bilibili".into()),
            UiCallback::Logout("px".into()),
            UiCallback::CancelLogin,
            UiCallback::SubsPage(0),
            UiCallback::SubsPage(3),
            UiCallback::ToggleSub {
                id: "550e8400-e29b-41d4-a716-446655440000".into(),
                page: 2,
            },
            UiCallback::Unsub {
                id: "550e8400-e29b-41d4-a716-446655440000".into(),
                page: 1,
            },
        ];
        for cb in cases {
            let encoded = encode(&cb);
            assert!(encoded.len() <= 64, "callback over 64 bytes: {encoded}");
            assert_eq!(decode(&encoded), Some(cb));
        }
        // Legacy callback format without `:page` decodes to page 0.
        assert_eq!(
            decode("ui:subt:550e8400-e29b-41d4-a716-446655440000"),
            Some(UiCallback::ToggleSub {
                id: "550e8400-e29b-41d4-a716-446655440000".into(),
                page: 0,
            })
        );
        assert_eq!(
            decode("ui:subd:550e8400-e29b-41d4-a716-446655440000"),
            Some(UiCallback::Unsub {
                id: "550e8400-e29b-41d4-a716-446655440000".into(),
                page: 0,
            })
        );
        assert_eq!(decode("nope"), None);
        assert_eq!(decode("ui:other"), None);
        assert_eq!(decode("ui:help:"), None);
        assert_eq!(decode("ui:setv:bilibili:q:"), None);
        assert_eq!(decode("ui:subp:abc"), None);
        assert_eq!(encode(&UiCallback::HelpOverview), "ui:help");
        assert_eq!(encode(&UiCallback::CancelLogin), "ui:cancel");
        assert_eq!(
            encode(&UiCallback::HelpPlatform("pixiv".into())),
            "ui:help:pixiv"
        );
    }

    #[test]
    fn section_uses_blockquote() {
        let html = compose(
            "CongMiaoFeedBot",
            Some("发送链接即可解析。"),
            &[section("平台", "<code>pixiv</code>  Pixiv")],
        );
        assert!(html.starts_with("<b>CongMiaoFeedBot</b>"));
        assert!(html.contains("<blockquote>"));
        assert!(html.contains("<code>pixiv</code>"));
    }
}
