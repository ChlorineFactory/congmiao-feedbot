//! Space (uploader) subscriptions: `space.bilibili.com/{mid}` for every
//! dynamic, `/{mid}/video` for uploads only.

use super::BilibiliExtractor;
use super::dynamic::{author_name, live_room_url_from_major, video_url_from_major};
use super::links::is_bilibili_host;
use feedbot_core::extract::{ExtractCtx, ExtractError, FeedEntry, FeedPage};
use feedbot_core::options::{OptionValue, OptionValues};
use serde_json::Value;
use url::Url;

use feedbot_site_common::{is_digits, json_str, json_u64, parse_url};

const SPACE_FEATURES: &str = "itemOpusStyle";
const TYPE_VIDEO: &str = "DYNAMIC_TYPE_AV";
const TYPE_UGC_SEASON: &str = "DYNAMIC_TYPE_UGC_SEASON";
const TYPE_LIVE_RCMD: &str = "DYNAMIC_TYPE_LIVE_RCMD";
const TYPE_FORWARD: &str = "DYNAMIC_TYPE_FORWARD";
/// Deleted or invisible dynamics.
const TYPE_NONE: &str = "DYNAMIC_TYPE_NONE";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SpaceSource {
    pub(super) mid: String,
    pub(super) videos_only: bool,
}

/// `space.bilibili.com/{mid}[/dynamic|/video|/upload/video]` and the mobile
/// `bilibili.com/space/{mid}`.
pub(super) fn parse_space(url: &Url) -> Option<SpaceSource> {
    let host = url.host_str()?.to_ascii_lowercase();
    let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    let rest = if host == "space.bilibili.com" {
        segments.as_slice()
    } else if is_bilibili_host(&host) && segments.first() == Some(&"space") {
        &segments[1..]
    } else {
        return None;
    };
    let (mid, tab) = match rest {
        [mid] => (*mid, None),
        [mid, tab, ..] => (*mid, Some(tab.to_ascii_lowercase())),
        [] => return None,
    };
    if !is_digits(mid) {
        return None;
    }
    let videos_only = match tab.as_deref() {
        None | Some("dynamic") => false,
        Some("video" | "upload") => true,
        Some(_) => return None,
    };
    Some(SpaceSource {
        mid: mid.to_string(),
        videos_only,
    })
}

pub(super) fn canonical_space_url(url: &Url) -> Option<Url> {
    let source = parse_space(url)?;
    let raw = if source.videos_only {
        format!("https://space.bilibili.com/{}/video", source.mid)
    } else {
        format!("https://space.bilibili.com/{}", source.mid)
    };
    Url::parse(&raw).ok()
}

impl BilibiliExtractor {
    pub(super) async fn space_feed_page(
        &self,
        ctx: &ExtractCtx,
        source: &SpaceSource,
        cookie: Option<&str>,
        options: &OptionValues,
    ) -> Result<FeedPage, ExtractError> {
        let root = self
            .wbi_json(
                ctx,
                &self.api_base,
                "/x/polymer/web-dynamic/v1/feed/space",
                &[
                    ("host_mid".into(), source.mid.clone()),
                    ("features".into(), SPACE_FEATURES.into()),
                ],
                cookie,
            )
            .await?;
        space_page_with_options(&root, source, options)
    }
}

/// Feed entries from the first page of a space feed, newest first. Video
/// dynamics point at the video so they get the video layout; others at the
/// dynamic itself. The key is always the dynamic id.
#[cfg(test)]
pub(super) fn space_entries(
    root: &Value,
    videos_only: bool,
) -> Result<Vec<FeedEntry>, ExtractError> {
    let source = SpaceSource {
        mid: String::new(),
        videos_only,
    };
    Ok(space_page_with_options(root, &source, &OptionValues::new())?.entries)
}

pub(super) fn space_page_with_options(
    root: &Value,
    source: &SpaceSource,
    options: &OptionValues,
) -> Result<FeedPage, ExtractError> {
    let items = root
        .pointer("/data/items")
        .and_then(Value::as_array)
        .ok_or_else(|| ExtractError::Failed("Bilibili 未返回动态列表".into()))?;
    let skip_live = options.get("live") == Some(&OptionValue::Flag(false));
    let skip_forward = options.get("fw") == Some(&OptionValue::Flag(false));
    let uploader = items
        .iter()
        .find(|item| {
            !source.mid.is_empty()
                && json_u64(item, "/modules/module_author/mid")
                    .is_some_and(|mid| mid.to_string() == source.mid)
        })
        .or_else(|| items.first())
        .map(author_name)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let title = uploader.map(|name| {
        if source.videos_only {
            format!("{name}（投稿）")
        } else {
            name
        }
    });

    let mut dated: Vec<(u64, FeedEntry)> = Vec::new();
    for item in items {
        let Some(id) = json_str(item, "/id_str").filter(|s| is_digits(s)) else {
            continue;
        };
        let kind = json_str(item, "/type").unwrap_or_default();
        if kind == TYPE_NONE {
            continue;
        }
        if skip_live && kind == TYPE_LIVE_RCMD {
            continue;
        }
        let is_forward =
            kind == TYPE_FORWARD || item.get("orig").is_some_and(|orig| !orig.is_null());
        if skip_forward && is_forward {
            continue;
        }
        let major = item
            .pointer("/modules/module_dynamic/major")
            .unwrap_or(&Value::Null);
        let video_link = matches!(kind, TYPE_VIDEO | TYPE_UGC_SEASON)
            .then(|| video_url_from_major(major))
            .flatten();
        let link = if source.videos_only {
            let Some(v) = video_link else {
                continue;
            };
            v
        } else if let Some(v) = video_link {
            v
        } else if kind == TYPE_LIVE_RCMD
            && let Some(live) = live_room_url_from_major(major)
        {
            live
        } else {
            format!("https://t.bilibili.com/{id}")
        };
        let url = parse_url(&link)?;
        // A pinned dynamic comes first regardless of age; order by publish time
        // so it does not count as the newest entry.
        let published = json_u64(item, "/modules/module_author/pub_ts").unwrap_or(0);
        dated.push((
            published,
            FeedEntry {
                key: id.to_string(),
                url,
            },
        ));
    }
    dated.sort_by_key(|(published, _)| std::cmp::Reverse(*published));
    Ok(FeedPage {
        title,
        entries: dated.into_iter().map(|(_, e)| e).collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn space_links() {
        let all = |mid: &str| {
            Some(SpaceSource {
                mid: mid.into(),
                videos_only: false,
            })
        };
        let videos = Some(SpaceSource {
            mid: "2".into(),
            videos_only: true,
        });
        assert_eq!(parse_space(&url("https://space.bilibili.com/2")), all("2"));
        assert_eq!(
            parse_space(&url("https://space.bilibili.com/2/dynamic")),
            all("2")
        );
        assert_eq!(
            parse_space(&url("https://space.bilibili.com/2/video")),
            videos
        );
        assert_eq!(
            parse_space(&url("https://space.bilibili.com/2/upload/video")),
            videos
        );
        assert_eq!(parse_space(&url("https://bilibili.com/space/7")), all("7"));
        assert_eq!(
            parse_space(&url("https://m.bilibili.com/space/7")),
            all("7")
        );
        assert_eq!(parse_space(&url("https://space.bilibili.com/")), None);
        assert_eq!(parse_space(&url("https://space.bilibili.com/abc")), None);
        assert_eq!(
            parse_space(&url("https://space.bilibili.com/2/favlist")),
            None
        );
        assert_eq!(
            parse_space(&url("https://www.bilibili.com/video/BV1xx411c7mD")),
            None
        );
        assert_eq!(parse_space(&url("https://example.com/space/2")), None);
    }

    fn fixture() -> Value {
        json!({
            "code": 0,
            "data": {
                "items": [
                    {
                        "id_str": "100",
                        "type": "DYNAMIC_TYPE_DRAW",
                        "modules": {
                            "module_tag": { "text": "置顶" },
                            "module_author": { "pub_ts": 1000 }
                        }
                    },
                    {
                        "id_str": "300",
                        "type": "DYNAMIC_TYPE_AV",
                        "modules": {
                            "module_author": { "pub_ts": 3000 },
                            "module_dynamic": {
                                "major": { "archive": { "bvid": "BV1xx411c7mD" } }
                            }
                        }
                    },
                    {
                        "id_str": "250",
                        "type": "DYNAMIC_TYPE_NONE",
                        "modules": { "module_author": { "pub_ts": 2500 } }
                    },
                    {
                        "id_str": "200",
                        "type": "DYNAMIC_TYPE_FORWARD",
                        "modules": { "module_author": { "pub_ts": 2000 } }
                    },
                    { "type": "DYNAMIC_TYPE_WORD" }
                ]
            }
        })
    }

    #[test]
    fn entries_newest_first_with_video_links() {
        let entries = space_entries(&fixture(), false).unwrap();
        let keys: Vec<&str> = entries.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(keys, ["300", "200", "100"]);
        assert_eq!(
            entries[0].url.as_str(),
            "https://www.bilibili.com/video/BV1xx411c7mD"
        );
        assert_eq!(entries[1].url.as_str(), "https://t.bilibili.com/200");
    }

    #[test]
    fn videos_only_keeps_uploads() {
        let entries = space_entries(&fixture(), true).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].key, "300");
    }

    #[test]
    fn missing_items_is_an_error() {
        assert!(space_entries(&json!({ "code": 0, "data": {} }), false).is_err());
        assert!(
            space_entries(&json!({ "code": 0, "data": { "items": [] } }), false)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn live_rcmd_and_ugc_season_entries_route_to_live_and_video() {
        let live_content = json!({
            "type": 1,
            "live_play_info": {
                "room_id": 4242,
                "title": "开播",
                "cover": "https://i0.hdslb.com/bfs/live/c.jpg"
            }
        })
        .to_string();
        let root = json!({
            "code": 0,
            "data": {
                "items": [
                    {
                        "id_str": "500",
                        "type": "DYNAMIC_TYPE_LIVE_RCMD",
                        "modules": {
                            "module_author": { "pub_ts": 5000 },
                            "module_dynamic": {
                                "major": {
                                    "type": "MAJOR_TYPE_LIVE_RCMD",
                                    "live_rcmd": { "content": live_content }
                                }
                            }
                        }
                    },
                    {
                        "id_str": "400",
                        "type": "DYNAMIC_TYPE_UGC_SEASON",
                        "modules": {
                            "module_author": { "pub_ts": 4000 },
                            "module_dynamic": {
                                "major": {
                                    "type": "MAJOR_TYPE_UGC_SEASON",
                                    "ugc_season": {
                                        "aid": "170001",
                                        "jump_url": "//www.bilibili.com/video/BV1xx411c7mD/"
                                    }
                                }
                            }
                        }
                    }
                ]
            }
        });
        let all = space_entries(&root, false).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].key, "500");
        assert_eq!(all[0].url.as_str(), "https://live.bilibili.com/4242");
        assert_eq!(all[1].key, "400");
        assert_eq!(
            all[1].url.as_str(),
            "https://www.bilibili.com/video/BV1xx411c7mD"
        );

        let videos = space_entries(&root, true).unwrap();
        assert_eq!(videos.len(), 1);
        assert_eq!(videos[0].key, "400");
        assert_eq!(
            videos[0].url.as_str(),
            "https://www.bilibili.com/video/BV1xx411c7mD"
        );
    }

    #[test]
    fn space_page_extracts_uploader_title_and_applies_live_and_forward_filters() {
        let live_content = json!({
            "live_play_info": { "room_id": 4242, "title": "开播" }
        })
        .to_string();
        let root = json!({
            "code": 0,
            "data": {
                "items": [
                    {
                        "id_str": "300",
                        "type": "DYNAMIC_TYPE_LIVE_RCMD",
                        "modules": {
                            "module_author": { "mid": 2, "name": "测试UP主", "pub_ts": 3000 },
                            "module_dynamic": {
                                "major": { "live_rcmd": { "content": live_content } }
                            }
                        }
                    },
                    {
                        "id_str": "200",
                        "type": "DYNAMIC_TYPE_FORWARD",
                        "modules": { "module_author": { "mid": 2, "name": "测试UP主", "pub_ts": 2000 } },
                        "orig": { "id_str": "199" }
                    },
                    {
                        "id_str": "100",
                        "type": "DYNAMIC_TYPE_AV",
                        "modules": {
                            "module_author": { "mid": 2, "name": "测试UP主", "pub_ts": 1000 },
                            "module_dynamic": {
                                "major": { "archive": { "bvid": "BV1xx411c7mD" } }
                            }
                        }
                    }
                ]
            }
        });
        let mut opts = OptionValues::new();
        opts.insert("live", OptionValue::Flag(false));
        opts.insert("fw", OptionValue::Flag(false));
        let page = space_page_with_options(
            &root,
            &SpaceSource {
                mid: "2".into(),
                videos_only: false,
            },
            &opts,
        )
        .unwrap();
        assert_eq!(page.title.as_deref(), Some("测试UP主"));
        let keys: Vec<&str> = page.entries.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(keys, ["100"]);

        let videos_page = space_page_with_options(
            &root,
            &SpaceSource {
                mid: "2".into(),
                videos_only: true,
            },
            &OptionValues::new(),
        )
        .unwrap();
        assert_eq!(videos_page.title.as_deref(), Some("测试UP主（投稿）"));
    }
}
