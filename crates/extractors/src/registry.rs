use feedbot_core::{Extractor, ExtractorLookup, HttpClient, Ytdlp};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use url::Url;

use feedbot_bilibili::{BilibiliEndpoints, BilibiliExtractor};
use feedbot_netease::{NeteaseEndpoints, NeteaseExtractor};
use feedbot_pixiv::PixivExtractor;
use feedbot_rss::RssExtractor;
use feedbot_site_common::NoYtdlp;
use feedbot_x::{XExtractor, XQueryIds};
use feedbot_youtube::YoutubeExtractor;

use crate::normalize;

/// Minimum Jaro-Winkler similarity for a fuzzy platform-name match.
const FUZZY_THRESHOLD: f64 = 0.85;
/// Lower threshold for "did you mean ...?" hints on unknown platform errors.
const SUGGEST_THRESHOLD: f64 = 0.72;

/// Shared dependencies injected into every site extractor and auth provider.
#[derive(Clone)]
pub struct ExtractorSites {
    pub http: Arc<dyn HttpClient>,
    pub ytdlp: Arc<dyn Ytdlp>,
    pub bilibili: BilibiliEndpoints,
    pub netease: NeteaseEndpoints,
    pub x: XQueryIds,
    /// Largest file the bot can upload; extractors that can choose a quality
    /// pick one that fits. Shared with the worker so runtime 413 fallbacks take
    /// effect immediately.
    pub max_upload_bytes: Option<Arc<AtomicU64>>,
}

pub struct ExtractorRegistry {
    extractors: Vec<Arc<dyn Extractor>>,
    alias_index: BTreeMap<String, usize>,
}

impl ExtractorRegistry {
    /// Registry with default endpoints and a stand-alone HTTP client, for tests
    /// and tools. yt-dlp is not available: YouTube extraction fails.
    pub fn builtin() -> Self {
        Self::with_sites(ExtractorSites {
            http: crate::default_http(),
            ytdlp: Arc::new(NoYtdlp),
            bilibili: BilibiliEndpoints::default(),
            netease: NeteaseEndpoints::default(),
            x: XQueryIds::default(),
            max_upload_bytes: None,
        })
    }

    pub fn with_sites(sites: ExtractorSites) -> Self {
        let mut extractors: Vec<Arc<dyn Extractor>> = vec![
            Arc::new(PixivExtractor::new(sites.http.clone())),
            Arc::new(XExtractor::new(sites.http.clone(), sites.x)),
            Arc::new(YoutubeExtractor::new(sites.ytdlp)),
            Arc::new(BilibiliExtractor::new(
                sites.bilibili,
                sites.http.clone(),
                sites.max_upload_bytes,
            )),
            Arc::new(NeteaseExtractor::new(sites.netease, sites.http)),
            Arc::new(RssExtractor::new()),
        ];
        extractors.sort_by_key(|e| std::cmp::Reverse(e.priority()));
        let mut alias_index = BTreeMap::new();
        for (idx, extractor) in extractors.iter().enumerate() {
            alias_index.insert(extractor.id().to_ascii_lowercase(), idx);
            for alias in extractor.aliases() {
                alias_index.insert(alias.to_ascii_lowercase(), idx);
            }
        }
        Self {
            extractors,
            alias_index,
        }
    }

    pub fn resolve_name(&self, name: &str) -> Option<Arc<dyn Extractor>> {
        let key = name.trim().to_ascii_lowercase();
        if key.is_empty() {
            return None;
        }
        if let Some(idx) = self.alias_index.get(&key) {
            return self.extractors.get(*idx).cloned();
        }
        self.fuzzy_match(&key, FUZZY_THRESHOLD, 3)
            .map(|idx| self.extractors[idx].clone())
    }

    pub fn suggest_name(&self, name: &str) -> Option<String> {
        let key = name.trim().to_ascii_lowercase();
        if key.is_empty() {
            return None;
        }
        self.fuzzy_match(&key, SUGGEST_THRESHOLD, 2)
            .map(|idx| self.extractors[idx].id().to_string())
    }

    fn fuzzy_match(&self, key: &str, threshold: f64, min_key_len: usize) -> Option<usize> {
        if key.chars().count() < min_key_len {
            return None;
        }
        self.alias_index
            .iter()
            .filter(|(alias, _)| alias.chars().count() >= 3)
            .map(|(alias, idx)| (strsim::jaro_winkler(key, alias), *idx))
            .filter(|(score, _)| *score >= threshold)
            .max_by(|a, b| a.0.total_cmp(&b.0).then_with(|| b.1.cmp(&a.1)))
            .map(|(_, idx)| idx)
    }

    /// Canonical form of `url`: lowercase host, the owning site's
    /// [`Extractor::rewrite_url`], no tracking parameters. Used for matching,
    /// de-duplication, and stored subscription sources.
    pub fn canonicalize(&self, url: &Url) -> Url {
        normalize::canonicalize(url, &self.extractors)
    }

    /// Canonical form of a subscribable source URL: applies [`Self::canonicalize`]
    /// and the owning site's [`Extractor::rewrite_feed_url`] so equivalent feed
    /// URLs map to one `source_ref`.
    pub fn canonicalize_feed(&self, url: &Url) -> Url {
        let canonical = self.canonicalize(url);
        self.extractors
            .iter()
            .find(|e| e.feed_matches(&canonical) || e.feed_matches(url))
            .and_then(|e| {
                e.rewrite_feed_url(&canonical)
                    .or_else(|| e.rewrite_feed_url(url))
            })
            .unwrap_or(canonical)
    }

    pub fn match_url(&self, url: &Url) -> Option<Arc<dyn Extractor>> {
        if !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        let canonical = self.canonicalize(url);
        self.extractors
            .iter()
            .find(|e| e.matches(&canonical) || e.matches(url))
            .cloned()
    }

    /// Extractor that can poll `url` as a subscription source.
    pub fn match_feed(&self, url: &Url) -> Option<Arc<dyn Extractor>> {
        if !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        let canonical = self.canonicalize(url);
        self.extractors
            .iter()
            .find(|e| e.feed_matches(&canonical) || e.feed_matches(url))
            .cloned()
    }

    /// Exact match on [`Extractor::id`]; use for ids read back from storage.
    pub fn by_id(&self, id: &str) -> Option<Arc<dyn Extractor>> {
        self.extractors.iter().find(|e| e.id() == id).cloned()
    }

    pub fn all(&self) -> &[Arc<dyn Extractor>] {
        &self.extractors
    }
}

impl ExtractorLookup for ExtractorRegistry {
    fn by_id(&self, id: &str) -> Option<Arc<dyn Extractor>> {
        ExtractorRegistry::by_id(self, id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn by_id_is_exact() {
        let registry = ExtractorRegistry::builtin();
        for e in registry.all() {
            assert_eq!(registry.by_id(e.id()).map(|f| f.id()), Some(e.id()));
        }
        // Aliases and near-misses resolve by name, but never by id.
        assert!(registry.resolve_name("pixi").is_some());
        assert!(registry.by_id("pixi").is_none());
        assert!(registry.by_id("Pixiv").is_none());
        assert!(registry.by_id("").is_none());
    }

    #[test]
    fn canonicalize_uses_site_rewrites() {
        let registry = ExtractorRegistry::builtin();
        let canon = |s: &str| registry.canonicalize(&Url::parse(s).unwrap()).to_string();
        assert_eq!(
            canon("https://youtu.be/abc123?si=1&t=5"),
            "https://youtube.com/watch?v=abc123&t=5"
        );
        assert_eq!(
            canon("https://music.youtube.com/watch?v=abc&si=xx"),
            "https://music.youtube.com/watch?v=abc"
        );
        assert_eq!(
            canon("https://X.com/foo/status/1?utm_source=t"),
            "https://twitter.com/foo/status/1"
        );
        assert_eq!(
            canon("https://www.pixiv.net/artworks/1"),
            "https://pixiv.net/artworks/1"
        );
        assert_eq!(
            canon("https://b23.tv/BV1xx411c7mD?share_source=copy"),
            "https://bilibili.com/video/BV1xx411c7mD"
        );
        // Opaque short codes need a request; `extract` expands them.
        assert_eq!(canon("https://b23.tv/AbCdEf1"), "https://b23.tv/AbCdEf1");
        assert_eq!(
            canon("https://example.com/a?z=1"),
            "https://example.com/a?z=1"
        );
    }

    #[test]
    fn multibyte_path_segments_do_not_panic() {
        let registry = ExtractorRegistry::builtin();
        for s in [
            "https://www.bilibili.com/video/中文",
            "https://www.bilibili.com/bangumi/play/中文",
            "https://b23.tv/中文",
        ] {
            let url = Url::parse(s).unwrap();
            let _ = registry.canonicalize(&url);
            let _ = registry.match_url(&url);
        }
    }

    #[test]
    fn names_and_feeds_resolve_to_sites() {
        let registry = ExtractorRegistry::builtin();
        for (id, names) in [
            ("youtube", &["youtube", "yt", "ytb", "ytbm"][..]),
            ("netease", &["netease", "ncm", "163", "网易云"]),
            ("bilibili", &["bilibili", "bili", "b站"]),
            ("pixiv", &["pixiv", "px"]),
            ("x", &["x", "twitter", "tw"]),
        ] {
            for name in names {
                assert_eq!(
                    registry.resolve_name(name).map(|e| e.id()),
                    Some(id),
                    "{name}"
                );
            }
        }
        assert_eq!(
            registry
                .match_feed(&Url::parse("https://m.bilibili.com/space/1").unwrap())
                .map(|e| e.id()),
            Some("bilibili")
        );
    }

    #[test]
    fn short_alias_fuzzy_false_positives_are_blocked_and_suggestions_work() {
        let registry = ExtractorRegistry::builtin();
        for bad in ["xt", "two", "p", "y", "b"] {
            assert!(registry.resolve_name(bad).is_none(), "matched {bad}");
        }
        assert_eq!(registry.resolve_name("pixxx").map(|e| e.id()), None);
        assert_eq!(registry.suggest_name("pixxx").as_deref(), Some("pixiv"));
        assert!(
            registry
                .match_url(&Url::parse("ftp://pixiv.net/artworks/1").unwrap())
                .is_none()
        );
        assert!(
            registry
                .match_feed(&Url::parse("file://x.com/jack").unwrap())
                .is_none()
        );
    }

    #[test]
    fn canonicalize_feed_unifies_equivalent_source_urls() {
        let registry = ExtractorRegistry::builtin();
        let feed = |s: &str| {
            registry
                .canonicalize_feed(&Url::parse(s).unwrap())
                .to_string()
        };

        for bili in [
            "https://space.bilibili.com/2",
            "https://space.bilibili.com/2/",
            "https://space.bilibili.com/2/dynamic",
            "https://m.bilibili.com/space/2",
            "https://www.bilibili.com/space/2",
        ] {
            assert_eq!(feed(bili), "https://space.bilibili.com/2", "{bili}");
        }
        for bili_v in [
            "https://space.bilibili.com/2/video",
            "https://space.bilibili.com/2/upload/video",
        ] {
            assert_eq!(
                feed(bili_v),
                "https://space.bilibili.com/2/video",
                "{bili_v}"
            );
        }
        for x in [
            "https://x.com/Jack",
            "https://x.com/jack/",
            "https://twitter.com/Jack/media",
        ] {
            assert_eq!(feed(x), "https://x.com/jack", "{x}");
        }
        for yt in [
            "https://youtube.com/@Jawed",
            "https://www.youtube.com/@jawed/videos",
        ] {
            assert_eq!(feed(yt), "https://www.youtube.com/@jawed/videos", "{yt}");
        }
        for px in [
            "https://www.pixiv.net/users/9",
            "https://pixiv.net/en/users/9/",
            "https://www.pixiv.net/member.php?id=9",
        ] {
            assert_eq!(feed(px), "https://pixiv.net/users/9", "{px}");
        }
        for ncm in [
            "https://music.163.com/#/playlist?id=9&userid=1",
            "https://music.163.com/playlist?id=9",
            "https://y.music.163.com/m/playlist?id=9",
        ] {
            assert_eq!(feed(ncm), "https://music.163.com/playlist?id=9", "{ncm}");
        }
    }

    #[tokio::test]
    async fn rss_routes_media_links_to_native_sites_and_keeps_chat_links_quiet() {
        use feedbot_core::options::OptionValues;
        use feedbot_site_common::testing::{FakeHttp, request};

        let rss_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <rss version="2.0">
          <channel>
            <title>聚合源</title>
            <item>
              <guid>1</guid>
              <title>B站视频</title>
              <link>https://www.bilibili.com/video/BV1xx411c7mD</link>
            </item>
            <item>
              <guid>2</guid>
              <title>独立博客文章</title>
              <link>https://blog.example.com/posts/hello</link>
            </item>
          </channel>
        </rss>"#;

        let http = Arc::new(FakeHttp::new().status("blog.example.com/feed.xml", 200, rss_xml));
        let registry = ExtractorRegistry::with_sites(ExtractorSites {
            http: http.clone(),
            ytdlp: Arc::new(NoYtdlp),
            bilibili: BilibiliEndpoints::default(),
            netease: NeteaseEndpoints::default(),
            x: XQueryIds::default(),
            max_upload_bytes: None,
        });

        let feed_url = Url::parse("https://blog.example.com/feed.xml").unwrap();
        let rss_ext = registry.match_feed(&feed_url).unwrap();
        assert_eq!(rss_ext.id(), "rss");

        // Before polling, arbitrary blog links never match in group chats.
        let blog_post = Url::parse("https://blog.example.com/posts/hello").unwrap();
        assert!(registry.match_url(&blog_post).is_none());

        let page = rss_ext
            .feed_page(
                &http.ctx(),
                &request("rss", feed_url.as_str(), OptionValues::new(), None),
            )
            .await
            .unwrap();
        assert_eq!(page.title.as_deref(), Some("聚合源"));
        assert_eq!(page.entries.len(), 2);

        // Polled item pointing to Bilibili routes to Bilibili (priority 50 > -100).
        assert_eq!(
            registry.match_url(&page.entries[0].url).map(|e| e.id()),
            Some("bilibili")
        );
        // Polled item pointing to an ordinary blog post routes to RSS.
        assert_eq!(
            registry.match_url(&page.entries[1].url).map(|e| e.id()),
            Some("rss")
        );
        // Unrelated blog links still return None.
        assert!(
            registry
                .match_url(&Url::parse("https://blog.example.com/posts/unpolled").unwrap())
                .is_none()
        );
    }
}
