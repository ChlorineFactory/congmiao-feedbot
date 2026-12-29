//! X (Twitter) status extractor via syndication, with optional cookie login.
//!
//! Anonymous requests use the `syndication` endpoint; with a login cookie the
//! `graphql` endpoint is used. Both produce a `Tweet`, which `media` turns into
//! media items. `auth` validates and normalizes cookies. `timeline` polls
//! profile subscriptions (login required).

mod auth;
mod graphql;
mod media;
mod syndication;
mod timeline;

use auth::{XAuth, cookie_from_req};
use graphql::fetch_graphql_tweet;
use media::media_items;
use syndication::fetch_syndication;
use timeline::parse_profile;

use async_trait::async_trait;
use feedbot_core::auth::AuthProvider;
use feedbot_core::extract::{
    Engagement, ExtractCtx, ExtractError, ExtractRequest, Extracted, Extractor, FeedEntry,
    FeedPage, HttpClient, MediaKind,
};
use feedbot_core::options::{
    OPT_DOCUMENT, OPT_SILENT, OPT_SPOILER, OptionDef, OptionDefault, OptionKind, OptionSpec,
    OptionValue,
};
use feedbot_core::{Present, SiteMeta};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;
use url::Url;

use feedbot_site_common::{rewrite_host, select_pages};

const X_REWRITE_HOSTS: &[&str] = &[
    "x.com",
    "www.x.com",
    "mobile.x.com",
    "mobile.twitter.com",
    "m.twitter.com",
    "www.twitter.com",
    "fxtwitter.com",
    "www.fxtwitter.com",
    "vxtwitter.com",
    "www.vxtwitter.com",
    "fixupx.com",
    "www.fixupx.com",
    "fixvx.com",
    "www.fixvx.com",
];

const SPEC: OptionSpec = OptionSpec {
    options: &[
        OptionDef {
            name: "q",
            aliases: &["quality"],
            kind: OptionKind::Enum {
                variants: &["orig", "large"],
            },
            default: Some(OptionDefault::Enum("orig")),
            affects_output: true,
            desc: "图片 orig 或 large。视频始终取最高码率 mp4",
        },
        OptionDef {
            name: "p",
            aliases: &["pages"],
            kind: OptionKind::IntRange { min: 1, max: 999 },
            default: None,
            affects_output: true,
            desc: "多图页码或区间，例如 +p:2、+p:1-3",
        },
        OPT_DOCUMENT,
        OPT_SPOILER,
        OPT_SILENT,
    ],
};

/// GraphQL query ids of the x.com web client (from gallery-dl's
/// `extractor/twitter.py`). They rotate; a 404 from X means they need updating.
#[derive(Debug, Clone)]
pub struct XQueryIds {
    pub tweet_result_by_rest_id: String,
    pub user_by_screen_name: String,
    pub user_media: String,
}

impl Default for XQueryIds {
    fn default() -> Self {
        Self {
            tweet_result_by_rest_id: "qxWQxcMLiTPcavz9Qy5hwQ".into(),
            user_by_screen_name: "ck5KkZ8t5cOmoLssopN99Q".into(),
            user_media: "jCRhbOzdgOHp6u9H4g2tEg".into(),
        }
    }
}

pub struct XExtractor {
    auth: XAuth,
    /// Lowercased screen name → (user id, cached instant), for profile subscriptions.
    user_ids: Mutex<HashMap<String, (String, Instant)>>,
}

impl XExtractor {
    pub fn new(http: Arc<dyn HttpClient>, query_ids: XQueryIds) -> Self {
        Self {
            auth: XAuth { http, query_ids },
            user_ids: Mutex::new(HashMap::new()),
        }
    }

    fn lock_user_ids(&self) -> MutexGuard<'_, HashMap<String, (String, Instant)>> {
        self.user_ids.lock().unwrap_or_else(|e| e.into_inner())
    }
}

const META: SiteMeta = SiteMeta {
    id: "x",
    name: "X",
    aliases: &["twitter", "tw"],
    priority: 70,
    kinds: &["纯文本", "图片", "视频", "动图 GIF"],
    examples: &["/status/{id}", "/{user}/status/{id}", "/i/web/status/{id}"],
    feed_examples: &["x.com/{user}", "x.com/{user}/media"],
};

#[async_trait]
impl Extractor for XExtractor {
    fn meta(&self) -> SiteMeta {
        META
    }
    fn matches(&self, url: &Url) -> bool {
        is_x_host(url) && parse_tweet_id(url).is_some()
    }
    fn rewrite_url(&self, url: &Url) -> Option<Url> {
        rewrite_host(url, X_REWRITE_HOSTS, "twitter.com")
    }
    fn present(&self) -> Present {
        Present::Post { origin: "原帖" }
    }
    fn options(&self) -> &'static OptionSpec {
        &SPEC
    }
    fn auth(&self) -> Option<&dyn AuthProvider> {
        Some(&self.auth)
    }
    fn feed_matches(&self, url: &Url) -> bool {
        parse_profile(url).is_some()
    }
    fn rewrite_feed_url(&self, url: &Url) -> Option<Url> {
        let name = parse_profile(url)?;
        Url::parse(&format!("https://x.com/{}", name.to_ascii_lowercase())).ok()
    }
    fn feed_requires_login(&self) -> bool {
        true
    }

    async fn feed_page(
        &self,
        ctx: &ExtractCtx,
        req: &ExtractRequest,
    ) -> Result<FeedPage, ExtractError> {
        let screen_name = parse_profile(&req.url).ok_or(ExtractError::Unsupported)?;
        let cookie = cookie_from_req(req).ok_or_else(|| ExtractError::AuthRequired("x".into()))?;
        self.profile_feed_page(ctx, &screen_name, &cookie).await
    }

    async fn feed(
        &self,
        ctx: &ExtractCtx,
        req: &ExtractRequest,
    ) -> Result<Vec<FeedEntry>, ExtractError> {
        Ok(self.feed_page(ctx, req).await?.entries)
    }

    async fn extract(
        &self,
        ctx: &ExtractCtx,
        req: &ExtractRequest,
    ) -> Result<Extracted, ExtractError> {
        let id = parse_tweet_id(&req.url).ok_or(ExtractError::Unsupported)?;
        let cookie = cookie_from_req(req);
        let has_cred = cookie.is_some();
        let orig = !matches!(req.options.get("q"), Some(OptionValue::Enum(q)) if q == "large");
        let page_range = match req.options.get("p") {
            Some(OptionValue::IntRange { start, end }) => Some((*start, *end)),
            _ => None,
        };

        let tweet = if has_cred {
            let query_id = &self.auth.query_ids.tweet_result_by_rest_id;
            match fetch_graphql_tweet(ctx, query_id, id, cookie.as_deref()).await {
                Ok(tweet) => tweet,
                Err(ExtractError::AuthRequired(_)) => {
                    return Err(ExtractError::AuthRequired("x".into()));
                }
                Err(_) => fetch_syndication(ctx, id).await?,
            }
        } else {
            fetch_syndication(ctx, id).await?
        };

        let text = tweet.text.as_deref().map(str::trim).unwrap_or("");
        let items = select_pages(media_items(&tweet, id, orig), page_range);
        if items.is_empty() && (tweet.has_attachments || text.is_empty()) {
            return Err(ExtractError::Failed("没有可发送的媒体".into()));
        }

        let canonical_url = Url::parse(&format!("https://x.com/i/status/{id}"))
            .map_err(|e| ExtractError::Failed(e.to_string()))?;
        let screen = tweet.screen_name.as_deref().filter(|s| !s.is_empty());
        let author = tweet
            .name
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| screen.map(|s| format!("@{s}")));
        let author_url = screen.and_then(|s| Url::parse(&format!("https://x.com/{s}")).ok());
        let title = title_from_text(text);
        let description = if text.is_empty() {
            None
        } else {
            Some(text.to_string())
        };

        Ok(Extracted {
            extractor_id: self.id().into(),
            canonical_url,
            title,
            author,
            author_url,
            description,
            tags: Vec::new(),
            nsfw: tweet.nsfw,
            ai: false,
            is_live: false,
            origin_label: None,
            engagement: tweet.engagement,
            items,
        })
    }
}

fn is_x_host(url: &Url) -> bool {
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    host == "twitter.com" || X_REWRITE_HOSTS.contains(&host.as_str())
}

fn parse_tweet_id(url: &Url) -> Option<u64> {
    let segs: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    for pair in segs.windows(2) {
        if pair[0] == "status" {
            let digits = pair[1].split(|c: char| !c.is_ascii_digit()).next()?;
            return digits.parse().ok();
        }
    }
    None
}

struct Tweet {
    text: Option<String>,
    name: Option<String>,
    screen_name: Option<String>,
    nsfw: bool,
    engagement: Option<Engagement>,
    has_attachments: bool,
    media: Vec<RawMedia>,
}

struct RawMedia {
    kind: MediaKind,
    url: String,
}

fn title_from_text(text: &str) -> Option<String> {
    let line = text.lines().next()?.trim();
    if line.is_empty() {
        return None;
    }
    const MAX: usize = 80;
    if line.chars().count() <= MAX {
        Some(line.to_string())
    } else {
        Some(line.chars().take(MAX).collect())
    }
}

/// Expand `t.co` URL entities to their target `expanded_url` and remove
/// self-referential media or quoted-status `t.co` links.
pub(crate) fn clean_tweet_text(
    raw: &str,
    url_pairs: &[(String, String)],
    strip_urls: &[String],
) -> String {
    let mut out = raw.to_string();
    for s in strip_urls {
        if !s.is_empty() {
            out = out.replace(s, "");
        }
    }
    for (short, expanded) in url_pairs {
        if !short.is_empty() && !expanded.is_empty() {
            out = out.replace(short, expanded);
        }
    }
    out.lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

pub(crate) fn is_quoted_status_url(expanded_url: &str, quoted_id: Option<&str>) -> bool {
    let Some(qid) = quoted_id.filter(|s| !s.is_empty()) else {
        return false;
    };
    let clean = expanded_url.split('?').next().unwrap_or(expanded_url);
    clean
        .trim_end_matches('/')
        .ends_with(&format!("/status/{qid}"))
}

pub(crate) fn merge_quoted_tweet(mut outer: Tweet, quoted: Tweet) -> Tweet {
    let q_text = quoted.text.as_deref().map(str::trim).unwrap_or("");
    let q_author = quoted
        .screen_name
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|s| format!("@{s}"))
        .or_else(|| quoted.name.clone().filter(|s| !s.is_empty()));
    let quote_block = match (
        q_author.as_deref(),
        !q_text.is_empty(),
        !quoted.media.is_empty(),
    ) {
        (Some(who), true, _) => Some(format!("引用 {who}：\n{q_text}")),
        (None, true, _) => Some(format!("引用：\n{q_text}")),
        (Some(who), false, true) => Some(format!("引用 {who}")),
        _ => None,
    };
    if let Some(block) = quote_block {
        let base = outer.text.as_deref().map(str::trim).unwrap_or("");
        outer.text = Some(if base.is_empty() {
            block
        } else {
            format!("{base}\n\n{block}")
        });
    }
    if outer.media.is_empty() && !outer.has_attachments && !quoted.media.is_empty() {
        outer.media = quoted.media;
        outer.has_attachments = true;
    }
    outer
}

#[cfg(test)]
mod tests {
    use super::auth::{cookie_value, normalize_cookie};
    use super::graphql::{RestTweet, graphql_auth_rejected, tweet_from_graphql};
    use super::media::{media_items, rewrite_photo_url};
    use super::syndication::{SyndicationTweet, syndication_token};
    use super::*;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn parse_status_urls() {
        assert_eq!(
            parse_tweet_id(&url("https://x.com/foo/status/1234567890")),
            Some(1234567890)
        );
        assert_eq!(
            parse_tweet_id(&url("https://twitter.com/i/web/status/99")),
            Some(99)
        );
        assert_eq!(
            parse_tweet_id(&url("https://x.com/i/status/42?s=20")),
            Some(42)
        );
        assert_eq!(
            parse_tweet_id(&url(
                "https://twitter.com/user/status/1110439106041929729/photo/1"
            )),
            Some(1110439106041929729)
        );
        assert_eq!(parse_tweet_id(&url("https://x.com/foo")), None);
        assert!(
            XExtractor::new(
                feedbot_site_common::testing::no_http(),
                XQueryIds::default()
            )
            .matches(&url("https://x.com/a/status/1"))
        );
        assert!(
            !XExtractor::new(
                feedbot_site_common::testing::no_http(),
                XQueryIds::default()
            )
            .matches(&url("https://x.com/foo"))
        );
    }

    #[test]
    fn syndication_token_matches_embed() {
        assert_eq!(syndication_token(1110439106041929729), "2owjpclbr6f");
    }

    #[test]
    fn photo_url_name_query_and_suffix() {
        let orig =
            rewrite_photo_url("https://pbs.twimg.com/media/CfwfpnJWwAEXwe3.jpg", true).unwrap();
        assert!(orig.as_str().ends_with(":orig"));
        let large = rewrite_photo_url(
            "https://pbs.twimg.com/media/abc?format=jpg&name=small",
            false,
        )
        .unwrap();
        assert!(large.as_str().contains("name=large"));
        assert!(large.as_str().contains("format=jpg"));
    }

    #[test]
    fn syndication_photo_fixture() {
        let body: SyndicationTweet = serde_json::from_value(serde_json::json!({
            "text": "hello\nworld",
            "possibly_sensitive": true,
            "user": { "name": "Eden", "screen_name": "edent" },
            "mediaDetails": [{
                "type": "photo",
                "media_url_https": "https://pbs.twimg.com/media/CfwfpnJWwAEXwe3.jpg"
            }]
        }))
        .unwrap();
        let tweet = body.into_tweet();
        assert!(tweet.nsfw);
        assert_eq!(tweet.media.len(), 1);
        assert_eq!(tweet.media[0].kind, MediaKind::Photo);
        let items = media_items(&tweet, 1, true);
        assert_eq!(items.len(), 1);
        assert_eq!(
            title_from_text(tweet.text.as_deref().unwrap()).as_deref(),
            Some("hello")
        );
    }

    #[test]
    fn video_picks_highest_mp4() {
        let body: SyndicationTweet = serde_json::from_value(serde_json::json!({
            "text": "vid",
            "mediaDetails": [{
                "type": "video",
                "video_info": {
                    "variants": [
                        { "content_type": "application/x-mpegURL", "url": "https://v.twimg.com/a.m3u8" },
                        { "bitrate": 256000, "content_type": "video/mp4", "url": "https://v.twimg.com/lo.mp4" },
                        { "bitrate": 2176000, "content_type": "video/mp4", "url": "https://v.twimg.com/hi.mp4" }
                    ]
                }
            }]
        }))
        .unwrap();
        let tweet = body.into_tweet();
        assert_eq!(tweet.media[0].kind, MediaKind::Video);
        assert_eq!(tweet.media[0].url, "https://v.twimg.com/hi.mp4");
    }

    #[test]
    fn gif_is_animation() {
        let body: SyndicationTweet = serde_json::from_value(serde_json::json!({
            "mediaDetails": [{
                "type": "animated_gif",
                "video_info": {
                    "variants": [
                        { "bitrate": 0, "content_type": "video/mp4", "url": "https://v.twimg.com/g.mp4" }
                    ]
                }
            }]
        }))
        .unwrap();
        let tweet = body.into_tweet();
        assert_eq!(tweet.media[0].kind, MediaKind::Animation);
    }

    #[test]
    fn rest_extended_entities() {
        let body: RestTweet = serde_json::from_value(serde_json::json!({
            "full_text": "pics",
            "possibly_sensitive": false,
            "user": { "name": "A", "screen_name": "a" },
            "extended_entities": {
                "media": [
                    { "type": "photo", "media_url_https": "https://pbs.twimg.com/media/a.jpg" },
                    { "type": "photo", "media_url_https": "https://pbs.twimg.com/media/b.jpg" },
                    { "type": "photo", "media_url_https": "https://pbs.twimg.com/media/c.jpg" }
                ]
            }
        }))
        .unwrap();
        let tweet = body.into_tweet();
        let items = select_pages(media_items(&tweet, 9, true), Some((2, 3)));
        assert_eq!(items.len(), 2);
        assert!(items[0].id.ends_with("_p1"));
    }

    #[test]
    fn tombstone_and_no_media() {
        let tomb: SyndicationTweet = serde_json::from_value(serde_json::json!({
            "__typename": "Tombstone"
        }))
        .unwrap();
        assert!(tomb.is_tombstone());
        let empty: SyndicationTweet = serde_json::from_value(serde_json::json!({
            "text": "no pics"
        }))
        .unwrap();
        assert!(empty.into_tweet().media.is_empty());
    }

    #[test]
    fn page_filter() {
        let items = vec!['a', 'b', 'c', 'd'];
        assert_eq!(select_pages(items.clone(), None), items);
        assert_eq!(select_pages(items.clone(), Some((2, 3))), vec!['b', 'c']);
        assert!(select_pages(items, Some((10, 12))).is_empty());
    }

    #[test]
    fn cookie_normalize() {
        assert_eq!(normalize_cookie(" abc123 "), "auth_token=abc123");
        assert_eq!(
            normalize_cookie("auth_token=aaa; ct0=bbb"),
            "auth_token=aaa; ct0=bbb"
        );
        assert_eq!(
            normalize_cookie("auth_token=aaa\nct0=bbb"),
            "auth_token=aaa; ct0=bbb"
        );
        assert_eq!(
            normalize_cookie("Cookie: auth_token=aaa; ct0=bbb"),
            "auth_token=aaa; ct0=bbb"
        );
        assert_eq!(normalize_cookie("aaa\nbbb"), "auth_token=aaa; ct0=bbb");
        assert_eq!(
            normalize_cookie("auth_token\taaa\t.x.com\nct0\tbbb\t.x.com"),
            "auth_token=aaa; ct0=bbb"
        );
        assert_eq!(cookie_value("auth_token=aaa; ct0=bbb", "ct0"), Some("bbb"));
        assert_eq!(cookie_value("foo; ct0=abc", "ct0"), Some("abc"));
    }

    #[test]
    fn graphql_tweet_fixture() {
        let json = serde_json::json!({
            "data": {
                "tweetResult": {
                    "result": {
                        "__typename": "Tweet",
                        "legacy": {
                            "full_text": "pics",
                            "possibly_sensitive": true,
                            "extended_entities": {
                                "media": [
                                    { "type": "photo", "media_url_https": "https://pbs.twimg.com/media/a.jpg" },
                                    { "type": "photo", "media_url_https": "https://pbs.twimg.com/media/b.jpg" }
                                ]
                            }
                        },
                        "core": {
                            "user_results": {
                                "result": {
                                    "legacy": { "name": "A", "screen_name": "a" }
                                }
                            }
                        }
                    }
                }
            }
        });
        let tweet = tweet_from_graphql(&json).unwrap();
        assert!(tweet.nsfw);
        assert_eq!(tweet.screen_name.as_deref(), Some("a"));
        assert_eq!(tweet.media.len(), 2);
        assert_eq!(tweet.media[0].kind, MediaKind::Photo);
        assert!(tweet.engagement.is_none());
    }

    #[test]
    fn graphql_engagement_counts() {
        let json = serde_json::json!({
            "data": {
                "tweetResult": {
                    "result": {
                        "__typename": "Tweet",
                        "legacy": {
                            "full_text": "pics",
                            "favorite_count": 320,
                            "retweet_count": 18,
                            "reply_count": 41,
                            "extended_entities": {
                                "media": [
                                    { "type": "photo", "media_url_https": "https://pbs.twimg.com/media/a.jpg" }
                                ]
                            }
                        },
                        "views": { "count": "12345" }
                    }
                }
            }
        });
        let tweet = tweet_from_graphql(&json).unwrap();
        let e = tweet.engagement.expect("engagement");
        assert_eq!(e.views, Some(12345));
        assert_eq!(e.likes, Some(320));
        assert_eq!(e.shares, Some(18));
        assert_eq!(e.comments, Some(41));
    }

    #[test]
    fn syndication_engagement_camel_case_and_missing() {
        let full: SyndicationTweet = serde_json::from_value(serde_json::json!({
            "text": "hi",
            "favoriteCount": 320,
            "retweetCount": 18,
            "conversationCount": 41,
            "viewCount": 12345,
            "mediaDetails": [{
                "type": "photo",
                "media_url_https": "https://pbs.twimg.com/media/a.jpg"
            }]
        }))
        .unwrap();
        let e = full.into_tweet().engagement.expect("engagement");
        assert_eq!(e.views, Some(12345));
        assert_eq!(e.likes, Some(320));
        assert_eq!(e.shares, Some(18));
        assert_eq!(e.comments, Some(41));

        let likes_only: SyndicationTweet = serde_json::from_value(serde_json::json!({
            "text": "hi",
            "favoriteCount": 7,
            "mediaDetails": [{
                "type": "photo",
                "media_url_https": "https://pbs.twimg.com/media/a.jpg"
            }]
        }))
        .unwrap();
        let e = likes_only.into_tweet().engagement.expect("likes only");
        assert_eq!(e.views, None);
        assert_eq!(e.likes, Some(7));
        assert_eq!(e.shares, None);
        assert_eq!(e.comments, None);
    }

    #[test]
    fn graphql_auth_error_codes() {
        let json = serde_json::json!({
            "errors": [{ "code": 215, "message": "Bad Authentication data." }]
        });
        assert!(graphql_auth_rejected(&json));
        let csrf = serde_json::json!({
            "errors": [{ "code": 353, "message": "This request requires a matching csrf cookie and header." }]
        });
        assert!(graphql_auth_rejected(&csrf));
        assert!(!graphql_auth_rejected(&serde_json::json!({ "data": {} })));
    }

    #[test]
    fn spoiler_option_unset_plus_minus() {
        use feedbot_core::options::{OptionValues, merge_layers};
        let spec = XExtractor::new(
            feedbot_site_common::testing::no_http(),
            XQueryIds::default(),
        )
        .options();
        assert!(spec.get("sp").is_some());
        let unset = merge_layers(spec, &OptionValues::new(), &[]).unwrap();
        assert!(unset.get("sp").is_none());
        let plus = merge_layers(spec, &OptionValues::new(), &["+sp".into()]).unwrap();
        assert!(plus.flag("sp"));
        let minus = merge_layers(spec, &OptionValues::new(), &["-sp".into()]).unwrap();
        assert_eq!(minus.get("sp"), Some(&OptionValue::Flag(false)));
    }

    mod flow {
        use super::*;
        use feedbot_core::extract::MediaSource;
        use feedbot_core::options::OptionValues;
        use feedbot_site_common::testing::{FakeHttp, request};
        use serde_json::json;

        const SYNDICATION: &str = "cdn.syndication.twimg.com/tweet-result";
        const URL: &str = "https://twitter.com/a/status/20";
        const COOKIE: &str = "auth_token=aaaaaaaaaa; ct0=bbbbbbbbbb";

        fn graphql_route() -> String {
            let id = XQueryIds::default().tweet_result_by_rest_id;
            format!("x.com/i/api/graphql/{id}/TweetResultByRestId")
        }

        fn syndication() -> serde_json::Value {
            json!({
                "text": "hello",
                "user": { "name": "Eden", "screen_name": "edent" },
                "mediaDetails": [{
                    "type": "photo",
                    "media_url_https": "https://pbs.twimg.com/media/s.jpg"
                }]
            })
        }

        fn graphql() -> serde_json::Value {
            json!({ "data": { "tweetResult": { "result": {
                "__typename": "Tweet",
                "legacy": { "full_text": "pics", "extended_entities": { "media": [
                    { "type": "photo", "media_url_https": "https://pbs.twimg.com/media/a.jpg" },
                    { "type": "photo", "media_url_https": "https://pbs.twimg.com/media/b.jpg" }
                ] } },
                "core": { "user_results": { "result": {
                    "legacy": { "name": "A", "screen_name": "a" }
                } } }
            } } } })
        }

        fn options(ext: &XExtractor, tokens: &[&str]) -> OptionValues {
            let tokens: Vec<String> = tokens.iter().map(|t| t.to_string()).collect();
            ext.resolve_options(&OptionValues::new(), &tokens).unwrap()
        }

        fn photo_url(extracted: &Extracted, idx: usize) -> String {
            match &extracted.items[idx].source {
                MediaSource::Direct { url, .. } => url.to_string(),
                other => panic!("{other:?}"),
            }
        }

        #[tokio::test]
        async fn anonymous_uses_syndication() {
            let http = Arc::new(FakeHttp::new().json(SYNDICATION, syndication()));
            let ext = XExtractor::new(http.clone(), Default::default());
            let req = request("x", URL, options(&ext, &[]), None);
            let extracted = ext.extract(&http.ctx(), &req).await.unwrap();
            assert_eq!(extracted.author.as_deref(), Some("Eden"));
            assert_eq!(
                extracted.canonical_url.as_str(),
                "https://x.com/i/status/20"
            );
            assert!(photo_url(&extracted, 0).starts_with("https://pbs.twimg.com/media/s"));
            let query = http.last(SYNDICATION).url.query().unwrap().to_string();
            assert!(query.starts_with("id=20&"), "{query}");
        }

        #[tokio::test]
        async fn text_only_posts_preserve_metadata() {
            let text = "First line\nSecond line";
            let public = json!({
                "text": text,
                "user": { "name": "A", "screen_name": "a" },
                "favorite_count": 3,
                "quoted_tweet": { "__typename": "Tombstone" },
            });
            let mut authenticated = graphql();
            let result = authenticated
                .pointer_mut("/data/tweetResult/result")
                .unwrap();
            result["legacy"] = json!({ "full_text": "First line", "favorite_count": 3 });
            result["note_tweet"] = json!({ "note_tweet_results": { "result": { "text": text } } });

            for (route, body, cookie) in [
                (SYNDICATION.to_string(), public, None),
                (graphql_route(), authenticated, Some(COOKIE)),
            ] {
                let http = Arc::new(FakeHttp::new().json(&route, body));
                let ext = XExtractor::new(http.clone(), Default::default());
                let req = request("x", URL, options(&ext, &[]), cookie);
                let extracted = ext.extract(&http.ctx(), &req).await.unwrap();
                assert_eq!(extracted.title.as_deref(), Some("First line"));
                assert_eq!(extracted.author.as_deref(), Some("A"));
                assert_eq!(extracted.description.as_deref(), Some(text));
                assert_eq!(extracted.engagement.unwrap().likes, Some(3));
                assert!(extracted.items.is_empty());
                assert_eq!(http.urls().len(), 1);
            }
        }

        #[tokio::test]
        async fn empty_tombstone_and_unsupported_media_are_not_text_posts() {
            for body in [
                json!({}),
                json!({ "text": " \n " }),
                json!({ "__typename": "TweetTombstone", "text": "Not available" }),
                json!({ "text": "Has media", "mediaDetails": [{ "type": "unsupported" }] }),
            ] {
                let http = Arc::new(FakeHttp::new().json(SYNDICATION, body));
                let ext = XExtractor::new(http.clone(), Default::default());
                let req = request("x", URL, options(&ext, &[]), None);
                let err = ext.extract(&http.ctx(), &req).await.unwrap_err();
                assert!(matches!(err, ExtractError::Failed(_)), "{err:?}");
            }
        }

        #[tokio::test]
        async fn logged_in_uses_graphql_with_page_range() {
            let http = Arc::new(FakeHttp::new().json(&graphql_route(), graphql()));
            let ext = XExtractor::new(http.clone(), Default::default());
            let req = request("x", URL, options(&ext, &["+p:2"]), Some(COOKIE));
            let extracted = ext.extract(&http.ctx(), &req).await.unwrap();
            assert_eq!(extracted.items.len(), 1);
            assert!(photo_url(&extracted, 0).starts_with("https://pbs.twimg.com/media/b"));
            let sent = http.last(&graphql_route());
            assert_eq!(sent.headers["x-csrf-token"], "bbbbbbbbbb");
            assert_eq!(http.urls().len(), 1);

            let req = request("x", URL, options(&ext, &["+p:3"]), Some(COOKIE));
            let err = ext.extract(&http.ctx(), &req).await.unwrap_err();
            assert!(matches!(err, ExtractError::Failed(_)), "{err:?}");
        }

        #[tokio::test]
        async fn graphql_failure_falls_back_unless_auth() {
            let http = Arc::new(
                FakeHttp::new()
                    .status(&graphql_route(), 500, "")
                    .json(SYNDICATION, syndication()),
            );
            let ext = XExtractor::new(http.clone(), Default::default());
            let req = request("x", URL, options(&ext, &[]), Some(COOKIE));
            let extracted = ext.extract(&http.ctx(), &req).await.unwrap();
            assert_eq!(extracted.author.as_deref(), Some("Eden"));

            let http = Arc::new(FakeHttp::new().status(&graphql_route(), 401, ""));
            let ext = XExtractor::new(http.clone(), Default::default());
            let err = ext.extract(&http.ctx(), &req).await.unwrap_err();
            assert!(matches!(err, ExtractError::AuthRequired(_)), "{err:?}");

            let http = Arc::new(FakeHttp::new().status(&graphql_route(), 302, ""));
            let ext = XExtractor::new(http.clone(), Default::default());
            let err = ext.extract(&http.ctx(), &req).await.unwrap_err();
            assert!(matches!(err, ExtractError::AuthRequired(_)), "{err:?}");
            assert!(!http.last(&graphql_route()).follow_redirects);
        }

        #[tokio::test]
        async fn auth_check_and_advance_reject_csrf_and_inconclusive_responses() {
            let user_route = format!(
                "x.com/i/api/graphql/{}/UserByScreenName",
                XQueryIds::default().user_by_screen_name
            );
            let cred = feedbot_core::auth::Credential {
                extractor_id: "x".into(),
                method: feedbot_core::auth::AuthMethod::Cookie,
                payload: COOKIE.as_bytes().to_vec(),
                expires_at: None,
            };

            let csrf_body = serde_json::json!({
                "errors": [{ "code": 353, "message": "This request requires a matching csrf cookie and header." }]
            })
            .to_string();
            let http = Arc::new(FakeHttp::new().status(&user_route, 403, csrf_body));
            let ext = XExtractor::new(http, Default::default());
            let auth = ext.auth().unwrap();
            assert_eq!(
                auth.check(&cred).await.unwrap(),
                feedbot_core::auth::CredentialStatus::Invalid
            );
            let mut session = feedbot_core::auth::AuthSession::default();
            assert!(
                auth.advance(
                    &mut session,
                    feedbot_core::auth::AuthInput::Text(COOKIE.into())
                )
                .await
                .is_err()
            );

            for status in [404, 500] {
                let http = Arc::new(FakeHttp::new().status(&user_route, status, ""));
                let ext = XExtractor::new(http, Default::default());
                let auth = ext.auth().unwrap();
                assert_eq!(
                    auth.check(&cred).await.unwrap(),
                    feedbot_core::auth::CredentialStatus::Unknown
                );
                let mut session = feedbot_core::auth::AuthSession::default();
                assert!(
                    auth.advance(
                        &mut session,
                        feedbot_core::auth::AuthInput::Text(COOKIE.into())
                    )
                    .await
                    .is_err()
                );
            }
        }

        #[test]
        fn host_aliases_match_and_rewrite_symmetrically() {
            let ext = XExtractor::new(
                feedbot_site_common::testing::no_http(),
                XQueryIds::default(),
            );
            for raw in [
                "https://www.x.com/foo/status/123",
                "https://m.twitter.com/foo/status/123",
                "https://mobile.x.com/foo/status/123",
                "https://fxtwitter.com/foo/status/123",
                "https://www.fxtwitter.com/foo/status/123",
                "https://vxtwitter.com/foo/status/123",
                "https://fixupx.com/foo/status/123",
                "https://fixvx.com/foo/status/123",
            ] {
                let u = url(raw);
                assert!(ext.matches(&u), "should match {raw}");
                let rewritten = ext.rewrite_url(&u).unwrap();
                assert_eq!(rewritten.host_str(), Some("twitter.com"));
            }
        }

        #[tokio::test]
        async fn tco_expansion_media_strip_and_quote_tweet_inheritance() {
            let syn_body = json!({
                "text": "看看这个 https://t.co/doc1 https://t.co/qt99",
                "user": { "name": "Alice", "screen_name": "alice" },
                "entities": {
                    "urls": [
                        { "url": "https://t.co/doc1", "expanded_url": "https://rust-lang.org" },
                        { "url": "https://t.co/qt99", "expanded_url": "https://x.com/bob/status/99" }
                    ]
                },
                "quoted_tweet": {
                    "id_str": "99",
                    "text": "原推照片 https://t.co/pic1",
                    "user": { "name": "Bob", "screen_name": "bob" },
                    "mediaDetails": [{
                        "type": "photo",
                        "url": "https://t.co/pic1",
                        "media_url_https": "https://pbs.twimg.com/media/quoted.jpg"
                    }]
                }
            });
            let http = Arc::new(FakeHttp::new().json(SYNDICATION, syn_body));
            let ext = XExtractor::new(http.clone(), Default::default());
            let extracted = ext
                .extract(
                    &http.ctx(),
                    &request(
                        "x",
                        "https://fxtwitter.com/alice/status/20",
                        options(&ext, &[]),
                        None,
                    ),
                )
                .await
                .unwrap();
            assert_eq!(
                extracted.description.as_deref(),
                Some("看看这个 https://rust-lang.org\n\n引用 @bob：\n原推照片")
            );
            assert_eq!(extracted.items.len(), 1);
            assert!(photo_url(&extracted, 0).contains("quoted.jpg"));

            // GraphQL path: outer tweet has its own media + quotes another tweet.
            let gql_body = json!({
                "data": {
                    "tweetResult": {
                        "result": {
                            "__typename": "Tweet",
                            "core": { "user_results": { "result": { "legacy": { "name": "A", "screen_name": "a" } } } },
                            "legacy": {
                                "full_text": "外层带图 https://t.co/ext1 https://t.co/m_own",
                                "quoted_status_id_str": "88",
                                "entities": {
                                    "urls": [{ "url": "https://t.co/ext1", "expanded_url": "https://example.org" }]
                                },
                                "extended_entities": {
                                    "media": [{
                                        "type": "photo",
                                        "url": "https://t.co/m_own",
                                        "media_url_https": "https://pbs.twimg.com/media/own.jpg"
                                    }]
                                }
                            },
                            "quoted_status_result": {
                                "result": {
                                    "__typename": "Tweet",
                                    "rest_id": "88",
                                    "core": { "user_results": { "result": { "legacy": { "name": "B", "screen_name": "b" } } } },
                                    "legacy": {
                                        "full_text": "被引用文字",
                                        "extended_entities": {
                                            "media": [{
                                                "type": "photo",
                                                "media_url_https": "https://pbs.twimg.com/media/other.jpg"
                                            }]
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            });
            let http_gql = Arc::new(FakeHttp::new().json(&graphql_route(), gql_body));
            let ext_gql = XExtractor::new(http_gql.clone(), Default::default());
            let extracted_gql = ext_gql
                .extract(
                    &http_gql.ctx(),
                    &request("x", URL, options(&ext_gql, &[]), Some(COOKIE)),
                )
                .await
                .unwrap();
            assert_eq!(
                extracted_gql.description.as_deref(),
                Some("外层带图 https://example.org\n\n引用 @b：\n被引用文字")
            );
            assert_eq!(extracted_gql.items.len(), 1);
            assert!(photo_url(&extracted_gql, 0).contains("own.jpg"));
        }

        #[test]
        fn syndication_video_variant_accepts_type_and_src_aliases() {
            let body: SyndicationTweet = serde_json::from_value(serde_json::json!({
                "video": {
                    "variants": [
                        { "type": "video/mp4", "src": "https://v.twimg.com/alias.mp4", "bitrate": 100 }
                    ]
                }
            }))
            .unwrap();
            let tweet = body.into_tweet();
            assert_eq!(tweet.media.len(), 1);
            assert_eq!(tweet.media[0].url, "https://v.twimg.com/alias.mp4");
        }

        #[test]
        fn graphql_extracts_author_from_core_fallback_and_photo_encodes_query() {
            let gql = serde_json::json!({
                "data": { "tweetResult": { "result": {
                    "__typename": "Tweet",
                    "core": { "user_results": { "result": {
                        "core": { "name": "CoreName", "screen_name": "core_user" }
                    } } },
                    "legacy": { "full_text": "hello" }
                } } }
            });
            let tweet = tweet_from_graphql(&gql).unwrap();
            assert_eq!(tweet.name.as_deref(), Some("CoreName"));
            assert_eq!(tweet.screen_name.as_deref(), Some("core_user"));

            let encoded = rewrite_photo_url(
                "https://pbs.twimg.com/media/abc?format=jpg&tag=a%20b&name=small",
                true,
            )
            .unwrap();
            let pairs: Vec<(String, String)> = encoded
                .query_pairs()
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
            assert_eq!(
                pairs,
                vec![
                    ("format".into(), "jpg".into()),
                    ("tag".into(), "a b".into()),
                    ("name".into(), "orig".into()),
                ]
            );
        }
    }
}
