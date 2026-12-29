//! `/set`: view and edit per-user / per-chat default options.

use feedbot_core::extract::Extractor;
use feedbot_extractors::ExtractorRegistry;
use teloxide::prelude::*;
use teloxide::types::InlineKeyboardMarkup;
use teloxide::utils::html;

use super::{admin_only, is_private, unknown_platform};
use crate::app::App;
use crate::ui::{self, UiCallback};
use feedbot_core::{
    OptionKind, OptionValue, OptionValues, Scope, apply_to_layer, load_saved_options, merge_layers,
    split_option_tokens,
};

pub fn usage_set(registry: &ExtractorRegistry) -> String {
    let platforms = if registry.all().is_empty() {
        "（暂无）".into()
    } else {
        ui::join_blocks(
            &registry
                .all()
                .iter()
                .map(|ext| ui::platform_block(ext.as_ref()))
                .collect::<Vec<_>>(),
        )
    };
    ui::compose(
        "默认参数",
        None,
        &[
            ui::section(
                "用法",
                &format!(
                    "/set {plat} 查看当前默认\n/set {plat} {opts} 修改参数",
                    plat = ui::placeholder("<平台>"),
                    opts = ui::placeholder("[+参数…]"),
                ),
            ),
            ui::section("平台", &platforms),
        ],
    )
}

pub(super) async fn set_opts(
    bot: &crate::app::TgBot,
    msg: &Message,
    app: &App,
    rest: String,
) -> anyhow::Result<()> {
    let mut parts = rest.split_whitespace();
    let Some(name) = parts.next() else {
        let plats = ui::named_platforms(app.registry.all(), false);
        ui::send_page(
            bot,
            msg.chat.id,
            usage_set(&app.registry),
            ui::platform_keyboard(UiCallback::Set, &plats),
        )
        .await?;
        return Ok(());
    };
    let Some(ext) = app.registry.resolve_name(name) else {
        ui::send_page(
            bot,
            msg.chat.id,
            unknown_platform(name, &app.registry),
            None,
        )
        .await?;
        return Ok(());
    };
    let rest = parts.collect::<Vec<_>>().join(" ");
    let (tokens, leftover) = split_option_tokens(&rest);
    if !leftover.is_empty() {
        ui::send_page(
            bot,
            msg.chat.id,
            ui::compose(
                "已忽略",
                None,
                &[ui::section(
                    "无法识别的片段",
                    &html::escape(&leftover.join(" ")),
                )],
            ),
            None,
        )
        .await?;
    }
    let Some(user) = msg.from.clone() else {
        return Ok(());
    };
    let uid = user.id.0 as i64;
    let private = is_private(msg);
    if tokens.is_empty() {
        let (text, kb) = set_view_page(app, ext.id(), uid, msg.chat.id.0, private).await?;
        ui::send_page(bot, msg.chat.id, text, kb).await?;
        return Ok(());
    }
    // In groups `/set` edits the chat-wide default, which needs chat admin rights.
    if !app.can_manage_chat(msg.chat.id, uid, private).await {
        ui::send_page(bot, msg.chat.id, admin_only("修改本群默认参数"), None).await?;
        return Ok(());
    }
    let (scope, scope_id) = if private {
        (Scope::User, uid)
    } else {
        (Scope::Chat, msg.chat.id.0)
    };
    let spec = ext.options();
    let layer = app.store.get_platform(scope, scope_id, ext.id()).await?;
    // What this layer currently resolves to: user layers sit above the chat
    // layer, the chat layer only above spec defaults.
    let below = if scope == Scope::User {
        load_saved_options(app.store.as_ref(), ext.id(), uid, msg.chat.id.0).await?
    } else {
        layer.clone()
    };
    let result = merge_layers(spec, &below, &[]).and_then(|effective| {
        let updated = apply_to_layer(spec, &layer, &effective, &tokens)?;
        let mut preview = merge_layers(spec, &updated, &[])?;
        ext.validate(&mut preview)?;
        Ok(updated)
    });
    let updated = match result {
        Ok(v) => v,
        Err(e) => {
            ui::send_page(
                bot,
                msg.chat.id,
                ui::compose(
                    "参数错误",
                    None,
                    &[ui::section("详情", &html::escape(&e.to_string()))],
                ),
                Some(ui::set_view_keyboard(ext.id(), ext.auth().is_some())),
            )
            .await?;
            return Ok(());
        }
    };
    app.store
        .set_platform(scope, scope_id, ext.id(), &updated)
        .await?;
    let (text, kb) = set_view_page(app, ext.id(), uid, msg.chat.id.0, private).await?;
    ui::send_page(bot, msg.chat.id, text, kb).await?;
    Ok(())
}

pub(crate) async fn apply_set_button(
    app: &App,
    platform: &str,
    key: &str,
    val: &str,
    user_id: i64,
    chat_id: i64,
    private: bool,
) -> anyhow::Result<Result<String, String>> {
    let Some(ext) = app.registry.resolve_name(platform) else {
        return Ok(Err("未知平台".into()));
    };
    let (scope, scope_id) = if private {
        (Scope::User, user_id)
    } else {
        (Scope::Chat, chat_id)
    };
    let layer = app.store.get_platform(scope, scope_id, ext.id()).await?;
    let below = if scope == Scope::User {
        load_saved_options(app.store.as_ref(), ext.id(), user_id, chat_id).await?
    } else {
        layer.clone()
    };
    match mutate_layer_option(ext.as_ref(), &layer, &below, key, val) {
        Ok((updated, toast)) => {
            app.store
                .set_platform(scope, scope_id, ext.id(), &updated)
                .await?;
            Ok(Ok(toast))
        }
        Err(err) => Ok(Err(err)),
    }
}

pub(crate) async fn reset_set_layer(
    app: &App,
    platform: &str,
    user_id: i64,
    chat_id: i64,
    private: bool,
) -> anyhow::Result<bool> {
    let Some(ext) = app.registry.resolve_name(platform) else {
        return Ok(false);
    };
    let (scope, scope_id) = if private {
        (Scope::User, user_id)
    } else {
        (Scope::Chat, chat_id)
    };
    app.store
        .set_platform(scope, scope_id, ext.id(), &OptionValues::new())
        .await?;
    Ok(true)
}

fn mutate_layer_option(
    ext: &dyn Extractor,
    layer: &OptionValues,
    below: &OptionValues,
    key: &str,
    val: &str,
) -> Result<(OptionValues, String), String> {
    let spec = ext.options();
    let Some(def) = spec.get(key) else {
        return Err(format!("未知参数 +{key}"));
    };
    let canonical_key = def.name;
    let (updated, toast) = if val == "~" {
        let mut next = layer.clone();
        next.remove(canonical_key);
        let mut preview = merge_layers(spec, &next, &[]).map_err(|e| e.to_string())?;
        ext.validate(&mut preview).map_err(|e| e.to_string())?;
        (next, format!("+{canonical_key} 已恢复默认"))
    } else {
        let token = match val {
            "+" => format!("+{canonical_key}"),
            "-" => format!("-{canonical_key}"),
            other => format!("+{canonical_key}:{other}"),
        };
        let effective = merge_layers(spec, below, &[]).map_err(|e| e.to_string())?;
        let next = apply_to_layer(spec, layer, &effective, std::slice::from_ref(&token))
            .map_err(|e| e.to_string())?;
        let mut preview = merge_layers(spec, &next, &[]).map_err(|e| e.to_string())?;
        ext.validate(&mut preview).map_err(|e| e.to_string())?;
        (next, format!("已设为 {token}"))
    };
    Ok((updated, toast))
}

pub(crate) async fn set_view_page(
    app: &App,
    name: &str,
    user_id: i64,
    chat_id: i64,
    private: bool,
) -> anyhow::Result<(String, Option<InlineKeyboardMarkup>)> {
    let Some(ext) = app.registry.resolve_name(name) else {
        return Ok((unknown_platform(name, &app.registry), None));
    };
    let (layer, saved) = if private {
        let layer = app
            .store
            .get_platform(Scope::User, user_id, ext.id())
            .await?;
        let saved = load_saved_options(app.store.as_ref(), ext.id(), user_id, chat_id).await?;
        (layer, saved)
    } else {
        let layer = app
            .store
            .get_platform(Scope::Chat, chat_id, ext.id())
            .await?;
        (layer.clone(), layer)
    };
    let current = merge_layers(ext.options(), &saved, &[])?;
    Ok((
        format_set_view(ext.as_ref(), &layer, &current, private),
        Some(set_interactive_keyboard(ext.as_ref(), &layer, &current)),
    ))
}

fn format_set_view(
    ext: &dyn Extractor,
    layer: &OptionValues,
    values: &OptionValues,
    private: bool,
) -> String {
    let spec = ext.options();
    let values_body = if spec.options.is_empty() {
        "（此平台没有可配置参数）".into()
    } else {
        spec.options
            .iter()
            .map(|def| {
                let explicit = layer.get(def.name).is_some();
                let tag = if explicit {
                    ""
                } else {
                    "  <i>（默认）</i>"
                };
                match values.get(def.name) {
                    Some(OptionValue::Flag(true)) => {
                        format!("<code>+{}</code> = 开启{tag}", def.name)
                    }
                    Some(OptionValue::Flag(false)) => {
                        format!("<code>-{}</code> = 关闭{tag}", def.name)
                    }
                    Some(v) => format!(
                        "<code>+{}</code> = <code>{}</code>{tag}",
                        def.name,
                        html::escape(&v.to_string())
                    ),
                    None => format!("<code>+{}</code> = 默认", def.name),
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let mut sections = vec![
        ui::section("当前取值", &values_body),
        ui::section_expandable("参数说明", &spec.help_table()),
    ];
    if let Some(example) = set_example(ext) {
        sections.push(ui::section(
            "命令修改",
            &format!(
                "点击下方按钮切换，或发送 /set {} {}",
                html::escape(ext.id()),
                ui::placeholder(&example)
            ),
        ));
    }
    let lead = if private {
        "个人默认参数"
    } else {
        "本群默认参数（成员个人设置优先）"
    };
    ui::compose(ext.display_name(), Some(lead), &sections)
}

fn set_interactive_keyboard(
    ext: &dyn Extractor,
    layer: &OptionValues,
    effective: &OptionValues,
) -> InlineKeyboardMarkup {
    let platform = ext.id();
    let mut rows: Vec<Vec<(String, UiCallback)>> = Vec::new();
    let mut flag_buttons: Vec<(String, UiCallback)> = Vec::new();

    for def in ext.options().options {
        match def.kind {
            OptionKind::Enum { variants } => {
                for chunk in variants.chunks(3) {
                    let row = chunk
                        .iter()
                        .map(|&v| {
                            let is_eff = matches!(
                                effective.get(def.name),
                                Some(OptionValue::Enum(cur)) if cur == v
                            );
                            let is_exp = matches!(
                                layer.get(def.name),
                                Some(OptionValue::Enum(cur)) if cur == v
                            );
                            let label = if is_eff {
                                format!("✓ +{}:{v}", def.name)
                            } else {
                                format!("+{}:{v}", def.name)
                            };
                            let val = if is_exp { "~".into() } else { v.to_string() };
                            (
                                label,
                                UiCallback::SetOpt {
                                    platform: platform.into(),
                                    key: def.name.into(),
                                    val,
                                },
                            )
                        })
                        .collect();
                    rows.push(row);
                }
            }
            OptionKind::Flag => {
                let (label, next_val) = match layer.get(def.name) {
                    Some(OptionValue::Flag(true)) => (format!("✓ +{}", def.name), "-"),
                    Some(OptionValue::Flag(false)) => (format!("✕ -{}", def.name), "~"),
                    _ => (format!("{}: 默认", def.name), "+"),
                };
                flag_buttons.push((
                    label,
                    UiCallback::SetOpt {
                        platform: platform.into(),
                        key: def.name.into(),
                        val: next_val.into(),
                    },
                ));
            }
            _ => {}
        }
    }

    for chunk in flag_buttons.chunks(2) {
        rows.push(chunk.to_vec());
    }

    if !layer.is_empty() {
        rows.push(vec![(
            "↺ 恢复默认".into(),
            UiCallback::SetReset(platform.into()),
        )]);
    }

    let mut nav = vec![
        ("全部命令".into(), UiCallback::HelpOverview),
        ("平台帮助".into(), UiCallback::HelpPlatform(platform.into())),
    ];
    if ext.auth().is_some() {
        nav.push(("登录".into(), UiCallback::Login(platform.into())));
    }
    rows.push(nav);

    ui::keyboard(rows)
}

fn set_example(ext: &dyn Extractor) -> Option<String> {
    let def = ext.options().options.first()?;
    let token = match def.kind {
        OptionKind::Flag => format!("+{}", def.name),
        OptionKind::Int { min, .. } => format!("+{}:{min}", def.name),
        OptionKind::Str { .. } => format!("+{}:…", def.name),
        OptionKind::Enum { variants } => {
            let v = variants.first().copied().unwrap_or("…");
            format!("+{}:{v}", def.name)
        }
        OptionKind::IntRange { min, max } => format!("+{}:{min}-{max}", def.name),
        OptionKind::List { .. } => format!("+{}:a,b", def.name),
    };
    Some(token)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interactive_set_cycles_flags_toggles_enums_and_resets() {
        let registry = ExtractorRegistry::builtin();
        let bili = registry.by_id("bilibili").unwrap();
        let mut layer = OptionValues::new();

        // Enum: set +q:1080, then tap again ("~") to clear override back to default 720.
        let (next, toast) =
            mutate_layer_option(bili.as_ref(), &layer, &layer, "q", "1080").unwrap();
        assert_eq!(toast, "已设为 +q:1080");
        assert_eq!(next.get("q"), Some(&OptionValue::Enum("1080".into())));
        layer = next;

        let (cleared, toast) =
            mutate_layer_option(bili.as_ref(), &layer, &layer, "q", "~").unwrap();
        assert_eq!(toast, "+q 已恢复默认");
        assert!(cleared.get("q").is_none());
        layer = cleared;

        // Flag cycle: 默认 -> "+" (+live) -> "-" (-live) -> "~" (默认).
        let (s1, _) = mutate_layer_option(bili.as_ref(), &layer, &layer, "live", "+").unwrap();
        assert_eq!(s1.get("live"), Some(&OptionValue::Flag(true)));
        let (s2, _) = mutate_layer_option(bili.as_ref(), &s1, &s1, "live", "-").unwrap();
        assert_eq!(s2.get("live"), Some(&OptionValue::Flag(false)));
        let (s3, _) = mutate_layer_option(bili.as_ref(), &s2, &s2, "live", "~").unwrap();
        assert!(s3.is_empty());

        let eff = merge_layers(bili.options(), &s2, &[]).unwrap();
        let kb = set_interactive_keyboard(bili.as_ref(), &s2, &eff);
        let labels: Vec<&str> = kb
            .inline_keyboard
            .iter()
            .flatten()
            .map(|b| b.text.as_str())
            .collect();
        assert!(labels.contains(&"✓ +q:720"));
        assert!(labels.contains(&"✕ -live"));
        assert!(labels.contains(&"↺ 恢复默认"));
    }
}
