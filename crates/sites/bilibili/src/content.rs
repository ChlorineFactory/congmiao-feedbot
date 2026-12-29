//! Live rooms, audio tracks, and columns.

use super::{BilibiliCdn, links::parse_https_url};
use feedbot_core::extract::{
    Engagement, ExtractError, Extracted, MediaItem, MediaKind, MediaSource,
};
use http::HeaderMap;
use serde_json::Value;
use url::Url;

use feedbot_site_common::{json_str, json_u64};

pub(super) fn live_from_room(
    id: &str,
    root: &Value,
    headers: &HeaderMap,
) -> Result<Extracted, ExtractError> {
    let room = root.pointer("/data/room_info").unwrap_or(&Value::Null);
    let anchor = root
        .pointer("/data/anchor_info/base_info")
        .unwrap_or(&Value::Null);
    let cover = json_str(room, "/cover")
        .and_then(parse_https_url)
        .or_else(|| json_str(room, "/keyframe").and_then(parse_https_url))
        .ok_or_else(|| ExtractError::Failed("直播没有封面".into()))?;
    let uid = json_u64(room, "/uid");
    Ok(Extracted {
        extractor_id: "bilibili".into(),
        canonical_url: Url::parse(&format!("https://live.bilibili.com/{id}"))
            .map_err(|e| ExtractError::Failed(e.to_string()))?,
        title: json_str(room, "/title").map(str::to_string),
        author: json_str(anchor, "/uname").map(str::to_string),
        author_url: uid.and_then(|n| Url::parse(&format!("https://space.bilibili.com/{n}")).ok()),
        description: json_str(room, "/description")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        tags: Vec::new(),
        nsfw: false,
        ai: false,
        is_live: true,
        origin_label: Some("直播间"),
        engagement: Engagement::packed(json_u64(room, "/online"), None, None, None),
        items: vec![MediaItem {
            id: format!("live_{id}"),
            kind: MediaKind::Photo,
            source: MediaSource::Direct {
                url: cover,
                headers: headers.clone(),
            },
            filename: Some(format!("bilibili-live-{id}.jpg")),
            cover: None,
        }],
    })
}

pub(super) fn audio_from_api(
    id: &str,
    song_root: &Value,
    stream: &Value,
    headers: HeaderMap,
    cdn: BilibiliCdn,
) -> Result<Extracted, ExtractError> {
    let song = song_root.get("data").unwrap_or(&Value::Null);
    let mut urls = stream
        .pointer("/data/cdns")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(parse_https_url);
    let source = cdn
        .order(urls.next(), urls)
        .ok_or_else(|| ExtractError::Failed("没有可用的音频地址".into()))?;
    let cover = json_str(song, "/cover").and_then(parse_https_url);
    let uid = json_u64(song, "/uid");
    Ok(Extracted {
        extractor_id: "bilibili".into(),
        canonical_url: Url::parse(&format!("https://www.bilibili.com/audio/au{id}"))
            .map_err(|e| ExtractError::Failed(e.to_string()))?,
        title: json_str(song, "/title").map(str::to_string),
        author: json_str(song, "/uname").map(str::to_string),
        author_url: uid.and_then(|n| Url::parse(&format!("https://space.bilibili.com/{n}")).ok()),
        description: json_str(song, "/intro")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        tags: Vec::new(),
        nsfw: false,
        ai: false,
        is_live: false,
        origin_label: Some("原曲"),
        engagement: Engagement::packed(
            json_u64(song, "/statistic/play"),
            None,
            None,
            json_u64(song, "/statistic/comment").or_else(|| json_u64(song, "/comment")),
        ),
        items: vec![MediaItem {
            id: format!("au{id}"),
            kind: MediaKind::Audio,
            source: MediaSource::Streams {
                stream: source,
                audio: None,
                headers,
            },
            filename: Some(format!("bilibili-au{id}.m4a")),
            cover,
        }],
    })
}

pub(super) fn article_from_api(
    id: &str,
    root: &Value,
    headers: &HeaderMap,
) -> Result<Extracted, ExtractError> {
    let data = root.get("data").unwrap_or(&Value::Null);
    let cover = json_str(data, "/banner_url").and_then(parse_https_url);
    let mid = json_u64(data, "/mid");
    let items = match cover {
        Some(url) => vec![MediaItem {
            id: format!("cv{id}"),
            kind: MediaKind::Photo,
            source: MediaSource::Direct {
                url,
                headers: headers.clone(),
            },
            filename: Some(format!("bilibili-cv{id}.jpg")),
            cover: None,
        }],
        None => Vec::new(),
    };
    Ok(Extracted {
        extractor_id: "bilibili".into(),
        canonical_url: Url::parse(&format!("https://www.bilibili.com/read/cv{id}"))
            .map_err(|e| ExtractError::Failed(e.to_string()))?,
        title: json_str(data, "/title").map(str::to_string),
        author: json_str(data, "/author_name").map(str::to_string),
        author_url: mid.and_then(|n| Url::parse(&format!("https://space.bilibili.com/{n}")).ok()),
        description: json_str(data, "/summary")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        tags: Vec::new(),
        nsfw: false,
        ai: false,
        is_live: false,
        origin_label: Some("原文"),
        engagement: Engagement::packed(
            json_u64(data, "/stats/view"),
            json_u64(data, "/stats/like"),
            None,
            json_u64(data, "/stats/reply"),
        ),
        items,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn audio_uses_statistic_play_instead_of_passtime() {
        let song = json!({
            "data": {
                "title": "曲目",
                "uname": "作者",
                "uid": 1,
                "passtime": 1_700_000_000u64,
                "statistic": { "play": 42, "comment": 7 }
            }
        });
        let stream = json!({ "data": { "cdns": ["https://upos.example/a.m4a"] } });
        let extracted =
            audio_from_api("12", &song, &stream, HeaderMap::new(), BilibiliCdn::BaseUrl).unwrap();
        let eng = extracted.engagement.unwrap();
        assert_eq!(eng.views, Some(42));
        assert_eq!(eng.comments, Some(7));

        let no_stats = json!({
            "data": { "title": "曲目", "passtime": 1_700_000_000u64 }
        });
        let extracted_no_stats = audio_from_api(
            "12",
            &no_stats,
            &stream,
            HeaderMap::new(),
            BilibiliCdn::BaseUrl,
        )
        .unwrap();
        assert!(extracted_no_stats.engagement.is_none());
    }

    #[test]
    fn live_room_uses_live_prefixed_item_id_and_falls_back_to_keyframe() {
        let root = json!({
            "data": {
                "room_info": {
                    "uid": 99,
                    "title": "直播标题",
                    "description": "房间简介",
                    "online": 1234,
                    "cover": "",
                    "keyframe": "http://i0.hdslb.com/bfs/live/kf.jpg"
                },
                "anchor_info": {
                    "base_info": { "uname": "主播" }
                }
            }
        });
        let extracted = live_from_room("12345", &root, &HeaderMap::new()).unwrap();
        assert_eq!(
            extracted.canonical_url.as_str(),
            "https://live.bilibili.com/12345"
        );
        assert_eq!(extracted.title.as_deref(), Some("直播标题"));
        assert_eq!(extracted.author.as_deref(), Some("主播"));
        assert_eq!(extracted.description.as_deref(), Some("房间简介"));
        assert_eq!(extracted.engagement.as_ref().unwrap().views, Some(1234));
        assert_eq!(extracted.items.len(), 1);
        assert_eq!(extracted.items[0].id, "live_12345");
    }
}
