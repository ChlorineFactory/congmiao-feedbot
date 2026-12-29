//! Dynamics (feed posts) and opus articles.

use super::BilibiliTarget;
use super::api::media_headers;
use super::links::{is_bvid, parse_https_url, parse_target};
use feedbot_core::extract::{
    Engagement, ExtractError, Extracted, MediaItem, MediaKind, MediaSource,
};
use http::HeaderMap;
use serde_json::Value;
use std::collections::HashSet;
use url::Url;

use feedbot_site_common::{json_str, json_u64};

#[derive(Default)]
pub(super) struct OpusProjection {
    title: String,
    text: String,
    pictures: Vec<String>,
}

pub(super) fn dynamic_from_item(
    id: &str,
    item: &Value,
    headers: &HeaderMap,
) -> Result<Extracted, ExtractError> {
    let outer_dynamic = item
        .pointer("/modules/module_dynamic")
        .unwrap_or(&Value::Null);
    let outer_text = dynamic_text(outer_dynamic);
    let is_forward = json_str(item, "/type") == Some("DYNAMIC_TYPE_FORWARD")
        || item.get("orig").is_some_and(|v| !v.is_null());
    let source_item = item.get("orig").filter(|v| !v.is_null()).unwrap_or(item);
    let source_dynamic = source_item
        .pointer("/modules/module_dynamic")
        .unwrap_or(&Value::Null);
    let source_major = source_dynamic.pointer("/major").unwrap_or(&Value::Null);
    let source_id = source_id(source_item, id);
    let title = major_title(source_major);
    let mut text = dynamic_text(source_dynamic);
    let pictures = pictures_from_dynamic(source_dynamic);
    if is_forward {
        let origin_author = author_name(source_item);
        text = format_forward_text(&outer_text, &origin_author, &text);
    }
    let mut items = photos_from_urls(source_id, &pictures, headers);
    let is_live_card = json_str(source_item, "/type") == Some("DYNAMIC_TYPE_LIVE_RCMD")
        || source_major.get("live_rcmd").is_some()
        || source_major.get("live").is_some();
    if items.is_empty()
        && let Some(cover) = major_cover(source_major)
            .as_deref()
            .and_then(parse_https_url)
    {
        let mut item = photo_item(source_id, 0, cover, headers);
        if is_live_card {
            item.id = format!("live_{source_id}");
        }
        items.push(item);
    }
    let canonical_url = if !is_forward && json_str(item, "/type") == Some("DYNAMIC_TYPE_LIVE_RCMD")
    {
        live_room_url_from_major(source_major)
            .and_then(|u| Url::parse(&u).ok())
            .unwrap_or_else(|| {
                Url::parse(&format!("https://www.bilibili.com/opus/{id}"))
                    .expect("valid opus fallback url")
            })
    } else {
        Url::parse(&format!("https://www.bilibili.com/opus/{id}"))
            .map_err(|e| ExtractError::Failed(e.to_string()))?
    };
    let author_mid = json_u64(item, "/modules/module_author/mid")
        .or_else(|| json_u64(item, "/modules/module_author/author/mid"))
        .or_else(|| json_u64(item, "/basic/uid"));
    let is_live_rcmd = !is_forward && json_str(item, "/type") == Some("DYNAMIC_TYPE_LIVE_RCMD");
    Ok(Extracted {
        extractor_id: "bilibili".into(),
        canonical_url,
        title: (!title.is_empty()).then_some(title),
        author: {
            let n = author_name(item);
            (!n.is_empty()).then_some(n)
        },
        author_url: author_mid
            .and_then(|n| Url::parse(&format!("https://space.bilibili.com/{n}")).ok()),
        description: (!text.is_empty()).then_some(text),
        tags: Vec::new(),
        nsfw: false,
        ai: false,
        is_live: is_live_rcmd,
        origin_label: Some(if is_live_rcmd {
            "直播间"
        } else {
            "原动态"
        }),
        engagement: Engagement::packed(
            json_u64(item, "/modules/module_stat/view/count"),
            json_u64(item, "/modules/module_stat/like/count"),
            json_u64(item, "/modules/module_stat/forward/count"),
            json_u64(item, "/modules/module_stat/comment/count"),
        ),
        items,
    })
}

fn format_forward_text(outer_text: &str, origin_author: &str, origin_text: &str) -> String {
    let origin = if origin_text.is_empty() {
        "原动态已删除或不可见".into()
    } else if origin_author.is_empty() {
        origin_text.to_string()
    } else {
        format!("转发自 {origin_author}：\n{origin_text}")
    };
    if outer_text.is_empty() {
        origin
    } else {
        format!("{outer_text}\n\n{origin}")
    }
}

pub(super) fn apply_opus(extracted: &mut Extracted, opus: OpusProjection, item: &Value) {
    if !opus.title.is_empty() {
        extracted.title = Some(opus.title);
    }
    if !opus.text.is_empty() {
        let is_forward = json_str(item, "/type") == Some("DYNAMIC_TYPE_FORWARD")
            || item.get("orig").is_some_and(|v| !v.is_null());
        if is_forward {
            let outer_dynamic = item
                .pointer("/modules/module_dynamic")
                .unwrap_or(&Value::Null);
            let outer_text = dynamic_text(outer_dynamic);
            let source_item = item.get("orig").filter(|v| !v.is_null()).unwrap_or(item);
            let origin_author = author_name(source_item);
            extracted.description =
                Some(format_forward_text(&outer_text, &origin_author, &opus.text));
        } else {
            extracted.description = Some(opus.text);
        }
    }
    if !opus.pictures.is_empty()
        && let Ok(headers) = media_headers(None)
    {
        let id = extracted
            .items
            .first()
            .map(|i| i.id.as_str())
            .unwrap_or("opus");
        extracted.items = photos_from_urls(id, &opus.pictures, &headers);
    }
}

pub(super) fn opus_from_item(item: &Value) -> OpusProjection {
    let mut title = json_str(item, "/basic/title")
        .unwrap_or_default()
        .to_string();
    let mut paragraphs = Vec::new();
    let mut pictures = Vec::new();
    if let Some(modules) = item.get("modules").and_then(Value::as_array) {
        for module in modules {
            if title.is_empty() {
                title = json_str(module, "/module_title/text")
                    .unwrap_or_default()
                    .to_string();
            }
            let Some(content) = module.get("module_content") else {
                continue;
            };
            if let Some(items) = content.pointer("/paragraphs").and_then(Value::as_array) {
                for paragraph in items {
                    let line = opus_paragraph_text(paragraph);
                    if !line.is_empty() {
                        paragraphs.push(line);
                    }
                    if let Some(pics) = paragraph.pointer("/pic/pics").and_then(Value::as_array) {
                        for pic in pics {
                            if let Some(url) = json_str(pic, "/url")
                                .or_else(|| json_str(pic, "/src"))
                                .and_then(normalize_asset)
                            {
                                pictures.push(url);
                            }
                        }
                    }
                }
            }
        }
    }
    OpusProjection {
        title,
        text: paragraphs.join("\n\n"),
        pictures,
    }
}

pub(super) fn needs_opus(item: &Value) -> bool {
    json_str(
        item.pointer("/modules/module_dynamic/major")
            .unwrap_or(&Value::Null),
        "/type",
    ) == Some("MAJOR_TYPE_OPUS")
        || json_str(
            item.pointer("/orig/modules/module_dynamic/major")
                .unwrap_or(&Value::Null),
            "/type",
        ) == Some("MAJOR_TYPE_OPUS")
}

pub(super) fn source_id<'a>(item: &'a Value, fallback: &'a str) -> &'a str {
    json_str(item, "/id_str")
        .or_else(|| json_str(item, "/basic/dyn_id_str"))
        .unwrap_or(fallback)
}

pub(super) fn author_name(item: &Value) -> String {
    json_str(item, "/modules/module_author/name")
        .or_else(|| json_str(item, "/modules/module_author/uname"))
        .or_else(|| json_str(item, "/modules/module_author/author/name"))
        .unwrap_or_default()
        .to_string()
}

pub(super) fn dynamic_text(dynamic: &Value) -> String {
    let text = json_str(dynamic, "/desc/text")
        .or_else(|| json_str(dynamic, "/major/opus/summary/text"))
        .unwrap_or_default();
    if !text.is_empty() {
        return text.to_string();
    }
    dynamic
        .pointer("/desc/rich_text_nodes")
        .and_then(Value::as_array)
        .map(|nodes| {
            nodes
                .iter()
                .filter_map(|node| {
                    json_str(node, "/text")
                        .or_else(|| json_str(node, "/orig_text"))
                        .or_else(|| json_str(node, "/emoji/text"))
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(super) fn live_rcmd_play_info(major: &Value) -> Option<Value> {
    let rcmd = major.get("live_rcmd")?;
    if let Some(info) = rcmd.get("live_play_info").filter(|v| v.is_object()) {
        return Some(info.clone());
    }
    let raw = json_str(rcmd, "/content")?;
    let parsed: Value = serde_json::from_str(raw).ok()?;
    parsed
        .get("live_play_info")
        .filter(|v| v.is_object())
        .cloned()
        .or_else(|| parsed.is_object().then_some(parsed))
}

pub(super) fn live_room_url_from_major(major: &Value) -> Option<String> {
    if let Some(room_id) = json_u64(major, "/live/room_id").or_else(|| json_u64(major, "/live/id"))
    {
        return Some(format!("https://live.bilibili.com/{room_id}"));
    }
    if let Some(info) = live_rcmd_play_info(major) {
        if let Some(room_id) = json_u64(&info, "/room_id").or_else(|| json_u64(&info, "/id")) {
            return Some(format!("https://live.bilibili.com/{room_id}"));
        }
        if let Some(url) = json_str(&info, "/link")
            .or_else(|| json_str(&info, "/jump_url"))
            .and_then(normalize_asset)
        {
            if let Ok(parsed) = Url::parse(&url)
                && let Some(BilibiliTarget::Live(room)) = parse_target(&parsed)
            {
                return Some(format!("https://live.bilibili.com/{room}"));
            }
            return Some(url);
        }
    }
    if let Some(url) = json_str(major, "/live/jump_url").and_then(normalize_asset) {
        if let Ok(parsed) = Url::parse(&url)
            && let Some(BilibiliTarget::Live(room)) = parse_target(&parsed)
        {
            return Some(format!("https://live.bilibili.com/{room}"));
        }
        return Some(url);
    }
    None
}

pub(super) fn video_url_from_major(major: &Value) -> Option<String> {
    if let Some(bvid) = json_str(major, "/archive/bvid")
        .or_else(|| json_str(major, "/ugc_season/bvid"))
        .filter(|b| is_bvid(b))
    {
        return Some(format!("https://www.bilibili.com/video/{bvid}"));
    }
    for pointer in ["/archive/jump_url", "/ugc_season/jump_url"] {
        if let Some(url) = json_str(major, pointer).and_then(normalize_asset)
            && let Ok(parsed) = Url::parse(&url)
            && let Some(BilibiliTarget::Video(id)) = parse_target(&parsed)
        {
            return Some(format!("https://www.bilibili.com/video/{id}"));
        }
    }
    if let Some(aid) =
        json_u64(major, "/archive/aid").or_else(|| json_u64(major, "/ugc_season/aid"))
    {
        return Some(format!("https://www.bilibili.com/video/av{aid}"));
    }
    None
}

pub(super) fn major_title(major: &Value) -> String {
    if let Some(title) = [
        "/opus/title",
        "/archive/title",
        "/ugc_season/title",
        "/pgc/title",
        "/article/title",
        "/music/title",
        "/live/title",
        "/common/title",
        "/title",
    ]
    .into_iter()
    .find_map(|p| json_str(major, p).filter(|s| !s.is_empty()))
    {
        return title.to_string();
    }
    live_rcmd_play_info(major)
        .as_ref()
        .and_then(|info| json_str(info, "/title").filter(|s| !s.is_empty()))
        .unwrap_or_default()
        .to_string()
}

pub(super) fn major_cover(major: &Value) -> Option<String> {
    if let Some(cover) = [
        "/archive/cover",
        "/ugc_season/cover",
        "/pgc/cover",
        "/article/cover",
        "/article/covers/0",
        "/music/cover",
        "/live/cover",
        "/common/cover",
        "/cover",
    ]
    .into_iter()
    .find_map(|p| json_str(major, p).filter(|s| !s.is_empty()))
    {
        return Some(cover.to_string());
    }
    live_rcmd_play_info(major).and_then(|info| {
        json_str(&info, "/cover")
            .filter(|s| !s.is_empty())
            .or_else(|| json_str(&info, "/keyframe").filter(|s| !s.is_empty()))
            .map(str::to_string)
    })
}

pub(super) fn pictures_from_dynamic(dynamic: &Value) -> Vec<String> {
    dynamic
        .pointer("/major/opus/pics")
        .or_else(|| dynamic.pointer("/major/draw/items"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|v| {
                    json_str(v, "/url")
                        .or_else(|| json_str(v, "/src"))
                        .or_else(|| json_str(v, "/live_url"))
                        .and_then(normalize_asset)
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(super) fn embedded_url(major: &Value) -> Option<String> {
    if let Some(video) = video_url_from_major(major) {
        return Some(video);
    }
    if let Some(live) = live_room_url_from_major(major) {
        return Some(live);
    }
    for pointer in [
        "/pgc/jump_url",
        "/article/jump_url",
        "/music/jump_url",
        "/common/jump_url",
    ] {
        if let Some(url) = json_str(major, pointer).and_then(normalize_asset) {
            return Some(url);
        }
    }
    if let Some(auid) = json_u64(major, "/music/id") {
        return Some(format!("https://www.bilibili.com/audio/au{auid}"));
    }
    if let Some(article_id) = json_u64(major, "/article/id") {
        return Some(format!("https://www.bilibili.com/read/cv{article_id}"));
    }
    None
}

pub(super) fn opus_paragraph_text(paragraph: &Value) -> String {
    if let Some(nodes) = paragraph.pointer("/text/nodes").and_then(Value::as_array) {
        let text: String = nodes
            .iter()
            .filter_map(|node| {
                json_str(node, "/word/words")
                    .or_else(|| json_str(node, "/rich/text"))
                    .or_else(|| json_str(node, "/rich/orig_text"))
            })
            .collect();
        if !text.is_empty() {
            return text;
        }
    }
    json_str(paragraph, "/text/text")
        .unwrap_or_default()
        .to_string()
}

pub(super) fn photos_from_urls(id: &str, urls: &[String], headers: &HeaderMap) -> Vec<MediaItem> {
    let mut seen = HashSet::new();
    urls.iter()
        .filter_map(|u| parse_https_url(u))
        .filter(|u| seen.insert(u.as_str().to_string()))
        .enumerate()
        .map(|(i, url)| photo_item(id, i, url, headers))
        .collect()
}

pub(super) fn photo_item(id: &str, index: usize, url: Url, headers: &HeaderMap) -> MediaItem {
    MediaItem {
        id: format!("{id}_{index}"),
        kind: MediaKind::Photo,
        source: MediaSource::Direct {
            url,
            headers: headers.clone(),
        },
        filename: Some(format!("bilibili-dynamic-{id}-{index}.jpg")),
        cover: None,
    }
}

pub(super) fn normalize_asset(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if value.starts_with("//") {
        let candidate = format!("https:{value}");
        return Url::parse(&candidate).ok().map(String::from);
    }
    if value.starts_with("http://") {
        let mut url = Url::parse(value).ok()?;
        if url.port() == Some(80) {
            let _ = url.set_port(None);
        }
        url.set_scheme("https").ok()?;
        return Some(url.into());
    }
    value
        .starts_with("https://")
        .then(|| Url::parse(value).ok().map(String::from))
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn normalize_asset_upgrades_http_and_drops_port_80() {
        assert_eq!(
            normalize_asset("http://i0.hdslb.com:80/a.jpg").as_deref(),
            Some("https://i0.hdslb.com/a.jpg")
        );
        assert_eq!(
            normalize_asset("//i0.hdslb.com/b.jpg").as_deref(),
            Some("https://i0.hdslb.com/b.jpg")
        );
    }

    #[test]
    fn apply_opus_preserves_forward_header() {
        let item = json!({
            "id_str": "20",
            "type": "DYNAMIC_TYPE_FORWARD",
            "modules": {
                "module_author": { "name": "B" },
                "module_dynamic": { "desc": { "text": "外层评论" } }
            },
            "orig": {
                "id_str": "10",
                "modules": {
                    "module_author": { "name": "原作者" },
                    "module_dynamic": { "major": { "type": "MAJOR_TYPE_OPUS" } }
                }
            }
        });
        let mut extracted = dynamic_from_item("20", &item, &HeaderMap::new()).unwrap();
        apply_opus(
            &mut extracted,
            OpusProjection {
                title: "专栏标题".into(),
                text: "完整正文".into(),
                pictures: vec![],
            },
            &item,
        );
        let desc = extracted.description.unwrap();
        assert!(desc.contains("外层评论"), "{desc}");
        assert!(desc.contains("转发自 原作者"), "{desc}");
        assert!(desc.contains("完整正文"), "{desc}");
    }

    #[test]
    fn dynamic_parses_live_rcmd_and_ugc_season() {
        let live_content = json!({
            "type": 1,
            "live_play_info": {
                "room_id": 778899,
                "title": "开播啦",
                "cover": "http://i0.hdslb.com/bfs/live/cover.jpg",
                "link": "https://live.bilibili.com/778899?broadcast_type=0"
            }
        })
        .to_string();
        let live_item = json!({
            "id_str": "901",
            "type": "DYNAMIC_TYPE_LIVE_RCMD",
            "modules": {
                "module_author": { "name": "主播", "mid": 7 },
                "module_dynamic": {
                    "major": {
                        "type": "MAJOR_TYPE_LIVE_RCMD",
                        "live_rcmd": { "content": live_content }
                    }
                }
            }
        });
        let extracted = dynamic_from_item("901", &live_item, &HeaderMap::new()).unwrap();
        assert_eq!(
            extracted.canonical_url.as_str(),
            "https://live.bilibili.com/778899"
        );
        assert_eq!(extracted.title.as_deref(), Some("开播啦"));
        assert_eq!(extracted.items.len(), 1);
        assert_eq!(extracted.items[0].id, "live_901");
        assert_eq!(
            embedded_url(live_item.pointer("/modules/module_dynamic/major").unwrap()).as_deref(),
            Some("https://live.bilibili.com/778899")
        );

        let ugc_item = json!({
            "id_str": "902",
            "type": "DYNAMIC_TYPE_UGC_SEASON",
            "modules": {
                "module_author": { "name": "UP", "mid": 8 },
                "module_dynamic": {
                    "major": {
                        "type": "MAJOR_TYPE_UGC_SEASON",
                        "ugc_season": {
                            "aid": "170001",
                            "title": "合集第3话",
                            "cover": "https://i0.hdslb.com/bfs/ugc.jpg",
                            "jump_url": "//www.bilibili.com/video/BV1xx411c7mD/"
                        }
                    }
                }
            }
        });
        let ugc = dynamic_from_item("902", &ugc_item, &HeaderMap::new()).unwrap();
        assert_eq!(ugc.title.as_deref(), Some("合集第3话"));
        assert_eq!(ugc.items.len(), 1);
        assert_eq!(
            embedded_url(ugc_item.pointer("/modules/module_dynamic/major").unwrap()).as_deref(),
            Some("https://www.bilibili.com/video/BV1xx411c7mD")
        );
    }
}
