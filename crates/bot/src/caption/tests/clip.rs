//! Clip layout (YouTube, Bilibili, NetEase).

use super::{build_caption, build_caption_page, media_keyboard};
use feedbot_core::{CaptionPage, Engagement, Extracted, MediaItem, MediaKind, MediaSource};
use http::HeaderMap;
use url::Url;

const SITES: [&str; 3] = ["youtube", "bilibili", "netease"];

fn sample(
    extractor_id: &str,
    title: Option<&str>,
    desc: Option<&str>,
    engagement: Option<Engagement>,
    with_author_url: bool,
) -> Extracted {
    Extracted {
        extractor_id: extractor_id.into(),
        canonical_url: Url::parse("https://example.com/post/1").unwrap(),
        title: title.map(str::to_string),
        author: Some("bob".into()),
        author_url: with_author_url.then(|| Url::parse("https://example.com/@bob").unwrap()),
        description: desc.map(str::to_string),
        tags: Vec::new(),
        nsfw: false,
        ai: false,
        is_live: false,
        origin_label: None,
        engagement,
        items: vec![MediaItem {
            id: "v".into(),
            kind: MediaKind::Video,
            source: MediaSource::Direct {
                url: Url::parse("https://example.com/v.mp4").unwrap(),
                headers: HeaderMap::new(),
            },
            filename: None,
            cover: None,
        }],
    }
}

#[test]
fn caption_is_title_stats_expandable_without_links() {
    let mut extracted = sample(
        "youtube",
        Some("Hello <T>"),
        Some("desc"),
        Some(Engagement {
            views: Some(12_345),
            likes: Some(320),
            shares: None,
            comments: Some(4),
        }),
        true,
    );
    extracted.nsfw = true;
    let rendered = build_caption(&extracted);
    assert!(rendered.caption.starts_with("#NSFW <b>Hello &lt;T&gt;</b>"));
    assert!(
        rendered
            .caption
            .contains("bob · 浏览 1.2万 · 点赞 320 · 评论 4")
    );
    assert!(
        rendered
            .caption
            .contains("<blockquote expandable>desc</blockquote>")
    );
    assert!(!rendered.caption.contains("<a href="));
    assert!(!rendered.caption.contains(" / bob"));
}

#[test]
fn clip_album_embeds_clickable_author_and_origin_and_live_overrides_button() {
    let mut dynamic_album = sample(
        "bilibili",
        None,
        Some("九宫格"),
        Some(Engagement {
            views: None,
            likes: Some(88),
            shares: None,
            comments: None,
        }),
        true,
    );
    dynamic_album.origin_label = Some("原动态");
    let first = build_caption_page(&dynamic_album, CaptionPage { index: 0, total: 4 });
    assert!(
        first
            .caption
            .contains("<a href=\"https://example.com/@bob\">bob</a> · <a href=\"https://example.com/post/1\">原动态</a> · 点赞 88"),
        "{}",
        first.caption
    );
    let second = build_caption_page(&dynamic_album, CaptionPage { index: 2, total: 4 });
    assert!(
        second.caption.contains("原动态</a> 3/4"),
        "{}",
        second.caption
    );

    let mut live = sample(
        "bilibili",
        Some("歌回"),
        None,
        Some(Engagement {
            views: Some(500),
            likes: None,
            shares: None,
            comments: None,
        }),
        true,
    );
    live.is_live = true;
    live.origin_label = Some("直播间");
    let live_cap = build_caption(&live);
    assert!(live_cap.caption.contains("<b>歌回</b>"));
    assert!(live_cap.caption.contains("bob · 直播中 · 在线 500"));
    let kb = media_keyboard(&live).unwrap();
    assert_eq!(kb.inline_keyboard[0][1].text, "直播间");
}

#[test]
fn every_titled_site_clips_long_descriptions_in_place() {
    for site in SITES {
        let rendered = build_caption(&sample(
            site,
            Some("t"),
            Some(&"x".repeat(2000)),
            None,
            false,
        ));
        assert!(
            rendered.caption.contains("<blockquote expandable>"),
            "{site}"
        );
        assert!(rendered.caption.contains("简介过长"), "{site}");
        assert!(rendered.extras.is_empty(), "{site}");
    }
    let short = build_caption(&sample("youtube", Some("t"), Some("short"), None, false));
    assert!(
        short
            .caption
            .contains("<blockquote expandable>short</blockquote>")
    );
    assert!(!short.caption.contains("简介过长"));
    assert!(short.extras.is_empty());
}

#[test]
fn every_titled_site_links_author_and_original() {
    for site in SITES {
        let both = media_keyboard(&sample(site, None, None, None, true)).unwrap();
        assert_eq!(both.inline_keyboard[0].len(), 2, "{site}");
        assert_eq!(both.inline_keyboard[0][0].text, "作者", "{site}");
        assert_eq!(both.inline_keyboard[0][1].text, "原片", "{site}");
        let only = media_keyboard(&sample(site, None, None, None, false)).unwrap();
        assert_eq!(only.inline_keyboard[0].len(), 1, "{site}");
        assert_eq!(only.inline_keyboard[0][0].text, "原片", "{site}");
    }
}
