//! Generic RSS 2.0 / Atom 1.0 subscription source (`priority = -100`).
//!
//! Only `/sub` accepts RSS/Atom feed URLs. `matches(url)` returns `true` only
//! for item URLs currently in the bounded in-memory cache populated by `feed`,
//! so arbitrary web links in group chats never trigger this extractor, while
//! feed items pointing to Pixiv, X, YouTube, Bilibili, or NetEase automatically
//! dispatch to their higher-priority native extractors.

use async_trait::async_trait;
use feedbot_core::extract::{
    ExtractCtx, ExtractError, ExtractRequest, Extracted, Extractor, FeedEntry, FeedPage,
    HttpRequest, MediaItem, MediaKind, MediaSource,
};
use feedbot_core::options::{OPT_SILENT, OPT_SPOILER, OptionSpec};
use feedbot_core::{Present, SiteMeta};
use feedbot_site_common::{BROWSER_UA, is_safe_redirect_url, last_path_segment};
use http::header::{ACCEPT, USER_AGENT};
use http::{HeaderMap, HeaderValue};
use indexmap::IndexMap;
use std::collections::HashSet;
use std::sync::Mutex;
use url::Url;

const FEED_LIMIT: usize = 30;
const CACHE_CAPACITY: usize = 512;
const SUMMARY_MAX_CHARS: usize = 1200;
const MAX_ENCLOSURES_PER_ITEM: usize = 10;
const ACCEPT_FEED: &str =
    "application/rss+xml, application/atom+xml, application/xml, text/xml;q=0.9, */*;q=0.5";

const SPEC: OptionSpec = OptionSpec {
    options: &[OPT_SPOILER, OPT_SILENT],
};

const META: SiteMeta = SiteMeta {
    id: "rss",
    name: "RSS / Atom",
    aliases: &["atom", "feed"],
    // Lowest priority so native platform extractors always win on item links.
    priority: -100,
    kinds: &["RSS 2.0 / Atom 订阅推送（附件媒体、文章摘要、多平台链接自动路由）"],
    examples: &[],
    feed_examples: &[
        "example.com/feed.xml",
        "example.com/rss",
        "github.com/{owner}/{repo}/releases.atom",
    ],
};

#[derive(Debug, Clone)]
struct CachedRssItem {
    key: String,
    url: Url,
    title: Option<String>,
    author: Option<String>,
    author_url: Option<Url>,
    summary: Option<String>,
    attachments: Vec<(MediaKind, Url)>,
}

pub struct RssExtractor {
    cache: Mutex<IndexMap<String, CachedRssItem>>,
}

impl Default for RssExtractor {
    fn default() -> Self {
        Self::new()
    }
}

impl RssExtractor {
    pub fn new() -> Self {
        Self {
            cache: Mutex::new(IndexMap::new()),
        }
    }

    fn remember(&self, items: &[CachedRssItem]) {
        let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        for item in items {
            let key = cache_url_key(&item.url);
            if guard.contains_key(&key) {
                guard.shift_remove(&key);
            } else if guard.len() >= CACHE_CAPACITY {
                guard.shift_remove_index(0);
            }
            guard.insert(key, item.clone());
        }
    }

    fn lookup(&self, url: &Url) -> Option<CachedRssItem> {
        let key = cache_url_key(url);
        let guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        guard.get(&key).cloned()
    }
}

#[async_trait]
impl Extractor for RssExtractor {
    fn meta(&self) -> SiteMeta {
        META
    }

    fn matches(&self, url: &Url) -> bool {
        matches!(url.scheme(), "http" | "https") && self.lookup(url).is_some()
    }

    fn present(&self) -> Present {
        Present::Clip { origin: "原文" }
    }

    fn options(&self) -> &'static OptionSpec {
        &SPEC
    }

    fn feed_matches(&self, url: &Url) -> bool {
        is_rss_feed_url(url)
    }

    async fn feed_page(
        &self,
        ctx: &ExtractCtx,
        req: &ExtractRequest,
    ) -> Result<FeedPage, ExtractError> {
        if !is_safe_redirect_url(&req.url) {
            return Err(ExtractError::Unsupported);
        }
        let mut headers = HeaderMap::new();
        headers.insert(USER_AGENT, HeaderValue::from_static(BROWSER_UA));
        headers.insert(ACCEPT, HeaderValue::from_static(ACCEPT_FEED));
        let resp = ctx
            .http
            .fetch(HttpRequest::get(req.url.clone(), headers))
            .await?;
        match resp.status {
            200..=299 => {}
            429 | 500..=599 => return Err(ExtractError::Network(format!("HTTP {}", resp.status))),
            s => return Err(ExtractError::Failed(format!("HTTP {s}"))),
        }
        if !is_safe_redirect_url(&resp.final_url) {
            return Err(ExtractError::Failed("RSS 重定向目标地址不受支持".into()));
        }
        let xml = String::from_utf8_lossy(&resp.body);
        let parsed = parse_feed_xml(&xml, &resp.final_url)?;
        self.remember(&parsed.items);
        let entries = parsed
            .items
            .into_iter()
            .map(|item| FeedEntry {
                key: item.key,
                url: item.url,
            })
            .collect();
        Ok(FeedPage {
            title: parsed.title,
            entries,
        })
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
        _ctx: &ExtractCtx,
        req: &ExtractRequest,
    ) -> Result<Extracted, ExtractError> {
        let cached = self.lookup(&req.url).ok_or(ExtractError::Unsupported)?;
        let mut headers = HeaderMap::new();
        headers.insert(USER_AGENT, HeaderValue::from_static(BROWSER_UA));
        let items: Vec<MediaItem> = cached
            .attachments
            .into_iter()
            .enumerate()
            .map(|(idx, (kind, url))| {
                let filename = last_path_segment(&url);
                MediaItem {
                    id: format!("rss_{}_{idx}", cached.key),
                    kind,
                    source: MediaSource::Direct {
                        url,
                        headers: headers.clone(),
                    },
                    filename,
                    cover: None,
                }
            })
            .collect();
        Ok(Extracted {
            extractor_id: "rss".into(),
            canonical_url: cached.url,
            title: cached.title,
            author: cached.author,
            author_url: cached.author_url,
            description: cached.summary,
            tags: Vec::new(),
            nsfw: false,
            ai: false,
            is_live: false,
            origin_label: Some("原文"),
            engagement: None,
            items,
        })
    }
}

fn cache_url_key(url: &Url) -> String {
    let mut normalized = url.clone();
    normalized.set_fragment(None);
    if let Some(host) = normalized.host_str().map(str::to_ascii_lowercase) {
        let _ = normalized.set_host(Some(&host));
    }
    normalized.into()
}

fn is_rss_feed_url(url: &Url) -> bool {
    if !is_safe_redirect_url(url) {
        return false;
    }
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    if host == "rsshub.app" || host.starts_with("rsshub.") || host.starts_with("rss.") {
        return url.path().trim_matches('/').len() > 1;
    }
    let path = url.path().trim_end_matches('/').to_ascii_lowercase();
    if path.ends_with(".rss")
        || path.ends_with(".xml")
        || path.ends_with(".atom")
        || path.ends_with("/rss")
        || path.ends_with("/rss2")
        || path.ends_with("/feed")
        || path.ends_with("/feeds")
        || path.ends_with("/atom")
        || path.contains("/feeds/")
        || path.contains("/rss/")
        || path.contains("/rsshub/")
    {
        return true;
    }
    url.query_pairs().any(|(k, v)| {
        matches!(k.to_ascii_lowercase().as_str(), "format" | "feed" | "type")
            && matches!(
                v.to_ascii_lowercase().as_str(),
                "rss" | "rss2" | "atom" | "xml"
            )
    })
}

struct ParsedFeed {
    title: Option<String>,
    items: Vec<CachedRssItem>,
}

fn parse_feed_xml(raw_xml: &str, base_url: &Url) -> Result<ParsedFeed, ExtractError> {
    let xml = strip_xml_comments(raw_xml);
    let trimmed = xml.trim_start_matches('\u{feff}').trim();
    if !trimmed.contains("<rss")
        && !trimmed.contains("<feed")
        && !trimmed.contains("<RDF")
        && !trimmed.contains("<rdf:RDF")
        && !trimmed.contains("<channel")
    {
        return Err(ExtractError::Failed(
            "响应不是有效的 RSS 或 Atom XML".into(),
        ));
    }

    let is_atom =
        find_open_tag(trimmed, "feed").is_some() && find_open_tag(trimmed, "rss").is_none();
    let item_tag = if is_atom && find_open_tag(trimmed, "entry").is_some() {
        "entry"
    } else if find_open_tag(trimmed, "item").is_some() {
        "item"
    } else {
        "entry"
    };

    let first_item_pos = find_open_tag(trimmed, item_tag)
        .map(|(start, _)| start)
        .unwrap_or(trimmed.len());
    let header = &trimmed[..first_item_pos];

    let feed_title = extract_tag_raw(header, &["title"])
        .map(|raw| clean_xml_text(&raw, false))
        .filter(|s| !s.is_empty());
    let feed_site_url = extract_link_url(header, base_url);

    let mut items = Vec::new();
    for block in extract_all_blocks(trimmed, item_tag) {
        if items.len() >= FEED_LIMIT {
            break;
        }
        let Some(mut item_url) =
            extract_link_url(block, base_url).or_else(|| extract_guid_permalink(block, base_url))
        else {
            continue;
        };
        item_url.set_fragment(None);
        if !is_safe_redirect_url(&item_url) {
            continue;
        }
        let key = extract_tag_raw(block, &["guid", "id"])
            .map(|raw| clean_xml_text(&raw, false))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| item_url.to_string());
        let title = extract_tag_raw(block, &["title"])
            .map(|raw| clean_xml_text(&raw, false))
            .filter(|s| !s.is_empty());
        let author = extract_author(block).or_else(|| feed_title.clone());
        let summary = extract_tag_raw(
            block,
            &["description", "summary", "content:encoded", "content"],
        )
        .map(|raw| truncate_summary(&clean_xml_text(&raw, true)))
        .filter(|s| !s.is_empty());
        let attachments = extract_attachments(block, base_url);

        items.push(CachedRssItem {
            key,
            url: item_url,
            title,
            author,
            author_url: feed_site_url.clone(),
            summary,
            attachments,
        });
    }

    Ok(ParsedFeed {
        title: feed_title,
        items,
    })
}

fn strip_xml_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while !rest.is_empty() {
        let next_comment = rest.find("<!--");
        let next_cdata = rest.find("<![CDATA[");
        match (next_comment, next_cdata) {
            (Some(c), Some(cd)) if cd < c => {
                out.push_str(&rest[..cd + 9]);
                let after = &rest[cd + 9..];
                if let Some(end) = after.find("]]>") {
                    out.push_str(&after[..end + 3]);
                    rest = &after[end + 3..];
                } else {
                    out.push_str(after);
                    break;
                }
            }
            (Some(c), _) => {
                out.push_str(&rest[..c]);
                let after = &rest[c + 4..];
                if let Some(end) = after.find("-->") {
                    rest = &after[end + 3..];
                } else {
                    break;
                }
            }
            (None, _) => {
                out.push_str(rest);
                break;
            }
        }
    }
    out
}

/// Find `<tag>` or `<tag ...>` (case-insensitive ASCII tag match), skipping CDATA.
/// Returns `(tag_open_index, after_gt_index, is_self_closing)`.
fn find_open_tag(s: &str, tag: &str) -> Option<(usize, usize)> {
    find_open_tag_full(s, tag).map(|(start, end, _)| (start, end))
}

fn find_open_tag_full(s: &str, tag: &str) -> Option<(usize, usize, bool)> {
    let bytes = s.as_bytes();
    let tag_bytes = tag.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let Some(rel) = s[i..].find('<') else {
            break;
        };
        let pos = i + rel;
        if s[pos..].starts_with("<![CDATA[") {
            if let Some(end) = s[pos + 9..].find("]]>") {
                i = pos + 9 + end + 3;
                continue;
            }
            break;
        }
        let after_lt = pos + 1;
        if after_lt + tag_bytes.len() <= bytes.len()
            && bytes[after_lt..after_lt + tag_bytes.len()].eq_ignore_ascii_case(tag_bytes)
        {
            let next_byte = bytes.get(after_lt + tag_bytes.len()).copied();
            if matches!(next_byte, Some(b'>' | b'/' | b' ' | b'\t' | b'\r' | b'\n'))
                && let Some(gt_end) = find_tag_gt(&s[after_lt..])
            {
                let close_idx = after_lt + gt_end;
                let tag_header = &s[pos..close_idx];
                let self_closing = tag_header.trim_end_matches('>').trim_end().ends_with('/');
                return Some((pos, close_idx, self_closing));
            }
        }
        i = pos + 1;
    }
    None
}

/// Find the closing `>` of a tag header, respecting `'...'` and `"..."` attributes.
fn find_tag_gt(s: &str) -> Option<usize> {
    let mut quote: Option<u8> = None;
    for (idx, b) in s.bytes().enumerate() {
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some(idx + 1),
            None => {}
        }
    }
    None
}

fn find_close_tag(s: &str, tag: &str) -> Option<(usize, usize)> {
    let bytes = s.as_bytes();
    let tag_bytes = tag.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let Some(rel) = s[i..].find('<') else {
            break;
        };
        let pos = i + rel;
        if s[pos..].starts_with("<![CDATA[") {
            if let Some(end) = s[pos + 9..].find("]]>") {
                i = pos + 9 + end + 3;
                continue;
            }
            break;
        }
        if bytes.get(pos + 1) == Some(&b'/') {
            let name_start = pos + 2;
            if name_start + tag_bytes.len() <= bytes.len()
                && bytes[name_start..name_start + tag_bytes.len()].eq_ignore_ascii_case(tag_bytes)
            {
                let rest = &s[name_start + tag_bytes.len()..];
                let trimmed = rest.trim_start();
                if trimmed.starts_with('>') {
                    let ws = rest.len() - trimmed.len();
                    let end = name_start + tag_bytes.len() + ws + 1;
                    return Some((pos, end));
                }
            }
        }
        i = pos + 1;
    }
    None
}

fn extract_all_blocks<'a>(s: &'a str, tag: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut rest = s;
    while let Some((open_start, open_end, self_closing)) = find_open_tag_full(rest, tag) {
        if self_closing {
            rest = &rest[open_end..];
            continue;
        }
        let body_and_after = &rest[open_end..];
        let Some((close_rel, close_end_rel)) = find_close_tag(body_and_after, tag) else {
            break;
        };
        out.push(&body_and_after[..close_rel]);
        let _ = open_start;
        rest = &body_and_after[close_end_rel..];
    }
    out
}

fn extract_tag_raw(s: &str, candidates: &[&str]) -> Option<String> {
    for &tag in candidates {
        let mut rest = s;
        while let Some((_, open_end, self_closing)) = find_open_tag_full(rest, tag) {
            if self_closing {
                rest = &rest[open_end..];
                continue;
            }
            let after = &rest[open_end..];
            let Some((close_rel, close_end)) = find_close_tag(after, tag) else {
                break;
            };
            let raw = &after[..close_rel];
            if !raw.trim().is_empty() {
                return Some(raw.to_string());
            }
            rest = &after[close_end..];
        }
    }
    None
}

fn extract_author(block: &str) -> Option<String> {
    if let Some(dc) = extract_tag_raw(block, &["dc:creator"]) {
        let cleaned = clean_xml_text(&dc, false);
        if !cleaned.is_empty() {
            return Some(cleaned);
        }
    }
    let author_raw = extract_tag_raw(block, &["author"])?;
    if let Some(name) = extract_tag_raw(&author_raw, &["name"]) {
        let cleaned = clean_xml_text(&name, false);
        if !cleaned.is_empty() {
            return Some(cleaned);
        }
    }
    let cleaned = clean_xml_text(&author_raw, true);
    (!cleaned.is_empty()).then_some(cleaned)
}

fn extract_link_url(scope: &str, base_url: &Url) -> Option<Url> {
    let mut rest = scope;
    let mut fallback_href: Option<Url> = None;
    while let Some((open_start, open_end, self_closing)) = find_open_tag_full(rest, "link") {
        let header = &rest[open_start..open_end];
        let rel = extract_attr(header, "rel").map(|r| r.to_ascii_lowercase());
        let is_skipped_rel = matches!(
            rel.as_deref(),
            Some("self" | "enclosure" | "replies" | "edit" | "hub" | "via")
        );
        if !is_skipped_rel && let Some(href_raw) = extract_attr(header, "href") {
            let href = decode_entities(&href_raw);
            if let Ok(url) = base_url.join(href.trim())
                && is_safe_redirect_url(&url)
            {
                if rel.as_deref().is_none_or(|r| r == "alternate") {
                    return Some(url);
                }
                if fallback_href.is_none() {
                    fallback_href = Some(url);
                }
            }
        }
        if self_closing {
            rest = &rest[open_end..];
            continue;
        }
        let after = &rest[open_end..];
        let Some((close_rel, close_end)) = find_close_tag(after, "link") else {
            break;
        };
        let body = clean_xml_text(&after[..close_rel], false);
        if !is_skipped_rel
            && !body.is_empty()
            && let Ok(url) = base_url.join(body.trim())
            && is_safe_redirect_url(&url)
        {
            return Some(url);
        }
        rest = &after[close_end..];
    }
    fallback_href
}

fn extract_guid_permalink(block: &str, base_url: &Url) -> Option<Url> {
    let (open_start, open_end, self_closing) = find_open_tag_full(block, "guid")?;
    if self_closing {
        return None;
    }
    let header = &block[open_start..open_end];
    if extract_attr(header, "isPermaLink").is_some_and(|v| v.eq_ignore_ascii_case("false")) {
        return None;
    }
    let after = &block[open_end..];
    let (close_rel, _) = find_close_tag(after, "guid")?;
    let text = clean_xml_text(&after[..close_rel], false);
    if !(text.starts_with("https://") || text.starts_with("http://")) {
        return None;
    }
    let url = base_url.join(text.trim()).ok()?;
    is_safe_redirect_url(&url).then_some(url)
}

fn extract_attachments(block: &str, base_url: &Url) -> Vec<(MediaKind, Url)> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for tag in ["enclosure", "media:content"] {
        let mut rest = block;
        while let Some((open_start, open_end, _)) = find_open_tag_full(rest, tag) {
            let header = &rest[open_start..open_end];
            if let Some(raw_url) = extract_attr(header, "url") {
                let decoded = decode_entities(&raw_url);
                if let Ok(url) = base_url.join(decoded.trim())
                    && is_safe_redirect_url(&url)
                {
                    let mime = extract_attr(header, "type").unwrap_or_default();
                    let medium = extract_attr(header, "medium").unwrap_or_default();
                    if let Some(kind) = classify_media_kind(&mime, &medium, &url)
                        && seen.insert(url.to_string())
                    {
                        out.push((kind, url));
                        if out.len() >= MAX_ENCLOSURES_PER_ITEM {
                            return out;
                        }
                    }
                }
            }
            rest = &rest[open_end..];
        }
    }
    out
}

fn classify_media_kind(mime: &str, medium: &str, url: &Url) -> Option<MediaKind> {
    let mime = mime.trim().to_ascii_lowercase();
    let medium = medium.trim().to_ascii_lowercase();
    if mime == "image/gif" {
        return Some(MediaKind::Animation);
    }
    if mime.starts_with("image/") || medium == "image" {
        return Some(MediaKind::Photo);
    }
    if mime.starts_with("video/") || medium == "video" {
        return Some(MediaKind::Video);
    }
    if mime.starts_with("audio/") || medium == "audio" {
        return Some(MediaKind::Audio);
    }
    if !mime.is_empty() && !mime.starts_with("application/octet-stream") {
        return None;
    }
    let ext = url
        .path()
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())?;
    match ext.as_str() {
        "jpg" | "jpeg" | "png" | "webp" => Some(MediaKind::Photo),
        "gif" => Some(MediaKind::Animation),
        "mp4" | "mov" | "webm" | "m4v" => Some(MediaKind::Video),
        "mp3" | "m4a" | "aac" | "flac" | "ogg" | "opus" | "wav" => Some(MediaKind::Audio),
        _ => None,
    }
}

fn extract_attr(tag_header: &str, attr_name: &str) -> Option<String> {
    let inner = tag_header
        .trim_start_matches('<')
        .trim_end_matches('>')
        .trim_end_matches('/');
    // Skip the element name itself.
    let mut rest = inner
        .split_once(char::is_whitespace)
        .map(|(_, r)| r)
        .unwrap_or("");
    while !rest.is_empty() {
        rest = rest.trim_start();
        let Some(eq_idx) = rest.find('=') else {
            break;
        };
        let key = rest[..eq_idx].trim();
        // If `key` contains whitespace, skip past the bare attribute before it.
        let key = key.rsplit(char::is_whitespace).next().unwrap_or(key);
        let after_eq = rest[eq_idx + 1..].trim_start();
        let (val, next_rest) = if let Some(quoted) = after_eq.strip_prefix('"') {
            let end = quoted.find('"')?;
            (&quoted[..end], &quoted[end + 1..])
        } else if let Some(quoted) = after_eq.strip_prefix('\'') {
            let end = quoted.find('\'')?;
            (&quoted[..end], &quoted[end + 1..])
        } else {
            let end = after_eq.find(char::is_whitespace).unwrap_or(after_eq.len());
            (&after_eq[..end], &after_eq[end..])
        };
        if key.eq_ignore_ascii_case(attr_name) {
            return Some(val.to_string());
        }
        rest = next_rest;
    }
    None
}

/// Unwrap `<![CDATA[...]]>` segments while XML-entity-decoding non-CDATA text,
/// then optionally strip HTML markup and decode HTML entities.
fn clean_xml_text(raw: &str, strip_html: bool) -> String {
    let mut stage1 = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(cd) = rest.find("<![CDATA[") {
        stage1.push_str(&decode_entities(&rest[..cd]));
        let after = &rest[cd + 9..];
        if let Some(end) = after.find("]]>") {
            stage1.push_str(&after[..end]);
            rest = &after[end + 3..];
        } else {
            stage1.push_str(after);
            rest = "";
            break;
        }
    }
    stage1.push_str(&decode_entities(rest));

    let text = if strip_html {
        html_to_plain_text(&stage1)
    } else {
        decode_entities(&strip_html_tags(&stage1))
    };
    normalize_whitespace(&text, strip_html)
}

fn html_to_plain_text(html: &str) -> String {
    let stripped = strip_html_tags(html);
    decode_entities(&stripped)
}

fn strip_html_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(lt) = rest.find('<') {
        out.push_str(&rest[..lt]);
        let candidate = &rest[lt + 1..];
        let looks_like_tag = candidate
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || matches!(b, b'/' | b'!'));
        if !looks_like_tag {
            out.push('<');
            rest = candidate;
            continue;
        }
        let Some(gt) = find_tag_gt(candidate) else {
            out.push('<');
            rest = candidate;
            continue;
        };
        let tag_body = candidate[..gt - 1].trim();
        let lower_name = tag_body
            .trim_start_matches('/')
            .split(|c: char| c.is_whitespace() || c == '/')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        let is_closing = tag_body.starts_with('/');
        if matches!(
            lower_name.as_str(),
            "br" | "p" | "div" | "blockquote" | "h1" | "h2" | "h3" | "h4"
        ) || (!is_closing && matches!(lower_name.as_str(), "li" | "tr"))
        {
            out.push('\n');
        }
        rest = &candidate[gt..];
    }
    out.push_str(rest);
    out
}

fn normalize_whitespace(s: &str, preserve_paragraphs: bool) -> String {
    if !preserve_paragraphs {
        return s.split_whitespace().collect::<Vec<_>>().join(" ");
    }
    let mut lines = Vec::new();
    let mut blank_pending = false;
    for raw_line in s.lines() {
        let line = raw_line.split_whitespace().collect::<Vec<_>>().join(" ");
        if line.is_empty() {
            if !lines.is_empty() {
                blank_pending = true;
            }
        } else {
            if blank_pending {
                lines.push(String::new());
                blank_pending = false;
            }
            lines.push(line);
        }
    }
    lines.join("\n")
}

fn truncate_summary(s: &str) -> String {
    if s.chars().count() <= SUMMARY_MAX_CHARS {
        s.to_string()
    } else {
        let head: String = s.chars().take(SUMMARY_MAX_CHARS - 1).collect();
        format!("{head}…")
    }
}

fn decode_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        if let Some((ch, skip)) = take_entity(after) {
            out.push(ch);
            rest = &after[skip..];
        } else {
            out.push('&');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

fn take_entity(after: &str) -> Option<(char, usize)> {
    let end = after.find(';')?;
    if end > 12 {
        return None;
    }
    let body = &after[..end];
    let skip = end + 1;
    let ch = match body {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" | "#39" => '\'',
        "nbsp" => ' ',
        "mdash" => '—',
        "ndash" => '–',
        "hellip" => '…',
        other => {
            if let Some(hex) = other
                .strip_prefix("#x")
                .or_else(|| other.strip_prefix("#X"))
            {
                char::from_u32(u32::from_str_radix(hex, 16).ok()?)?
            } else {
                let dec = other.strip_prefix('#')?;
                char::from_u32(dec.parse().ok()?)?
            }
        }
    };
    Some((ch, skip))
}

#[cfg(test)]
mod tests {
    use super::*;
    use feedbot_core::options::OptionValues;
    use feedbot_site_common::testing::{FakeHttp, request};
    use std::sync::Arc;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn feed_matches_rss_atom_routes_and_blocks_private_hosts() {
        let ext = RssExtractor::new();
        for valid in [
            "https://blog.rust-lang.org/feed.xml",
            "https://example.com/rss",
            "https://example.com/blog/feed/",
            "https://github.com/rust-lang/rust/releases.atom",
            "https://rsshub.app/telegram/channel/awesome",
            "https://example.com/index.php?format=rss",
        ] {
            assert!(ext.feed_matches(&url(valid)), "should match {valid}");
        }
        for rejected in [
            "https://example.com/post/123",
            "http://127.0.0.1:8080/feed.xml",
            "http://localhost/rss",
            "http://192.168.1.1/feed.xml",
            "http://netease-api:3000/rss.xml",
        ] {
            assert!(!ext.feed_matches(&url(rejected)), "must reject {rejected}");
        }
        // Uncached webpage URLs never match `extract` in group chats.
        assert!(!ext.matches(&url("https://blog.rust-lang.org/2026/01/01/hello.html")));
    }

    #[tokio::test]
    async fn parses_rss2_cdata_html_enclosures_and_extracts_cached_item() {
        let rss_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <rss version="2.0" xmlns:dc="http://purl.org/dc/elements/1.1/">
          <channel>
            <title><![CDATA[Rust 官方博客]]></title>
            <link>https://blog.rust-lang.org/</link>
            <item>
              <title><![CDATA[Rust 1.98 &amp; 新特性]]></title>
              <link>https://blog.rust-lang.org/2026/12/rust-1.98.html</link>
              <guid isPermaLink="false">rust-1-98</guid>
              <dc:creator><![CDATA[Release Team]]></dc:creator>
              <description>&lt;p&gt;第一段：1 &amp;lt; 2&lt;/p&gt;&lt;p&gt;第二段内容&lt;/p&gt;</description>
              <enclosure url="https://blog.rust-lang.org/images/cover.png" type="image/png" length="1234" />
              <enclosure url="http://127.0.0.1/evil.png" type="image/png" />
            </item>
          </channel>
        </rss>"#;

        let http = Arc::new(FakeHttp::new().status("blog.rust-lang.org/feed.xml", 200, rss_xml));
        let ext = RssExtractor::new();
        let feed_req = request(
            "rss",
            "https://blog.rust-lang.org/feed.xml",
            OptionValues::new(),
            None,
        );
        let page = ext.feed_page(&http.ctx(), &feed_req).await.unwrap();
        assert_eq!(page.title.as_deref(), Some("Rust 官方博客"));
        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.entries[0].key, "rust-1-98");
        assert_eq!(
            page.entries[0].url.as_str(),
            "https://blog.rust-lang.org/2026/12/rust-1.98.html"
        );

        // Now cached: `matches` is true for the polled item URL, false for others.
        assert!(ext.matches(&page.entries[0].url));
        assert!(!ext.matches(&url("https://blog.rust-lang.org/other.html")));

        let item_req = request(
            "rss",
            page.entries[0].url.as_str(),
            OptionValues::new(),
            None,
        );
        let extracted = ext.extract(&http.ctx(), &item_req).await.unwrap();
        assert_eq!(extracted.title.as_deref(), Some("Rust 1.98 & 新特性"));
        assert_eq!(extracted.author.as_deref(), Some("Release Team"));
        assert_eq!(
            extracted.author_url.as_ref().map(Url::as_str),
            Some("https://blog.rust-lang.org/")
        );
        assert_eq!(
            extracted.description.as_deref(),
            Some("第一段：1 < 2\n\n第二段内容")
        );
        assert_eq!(extracted.origin_label, Some("原文"));
        // SSRF enclosure (127.0.0.1) was dropped; valid PNG enclosure kept.
        assert_eq!(extracted.items.len(), 1);
        assert_eq!(extracted.items[0].kind, MediaKind::Photo);
    }

    #[tokio::test]
    async fn parses_atom_feed_with_relative_links_and_author_name() {
        let atom_xml = r#"<?xml version="1.0" encoding="utf-8"?>
        <feed xmlns="http://www.w3.org/2005/Atom">
          <title>GitHub Releases</title>
          <link rel="self" href="https://github.com/org/repo/releases.atom"/>
          <link rel="alternate" type="text/html" href="https://github.com/org/repo/releases"/>
          <entry>
            <id>tag:github.com,2008:Repository/1/v2.3.0</id>
            <title>v2.3.0</title>
            <link rel="alternate" type="text/html" href="/org/repo/releases/tag/v2.3.0"/>
            <author><name>maintainer</name></author>
            <content type="html">&lt;ul&gt;&lt;li&gt;新增 RSS 订阅&lt;/li&gt;&lt;li&gt;多图相册美化&lt;/li&gt;&lt;/ul&gt;</content>
          </entry>
        </feed>"#;

        let http =
            Arc::new(FakeHttp::new().status("github.com/org/repo/releases.atom", 200, atom_xml));
        let ext = RssExtractor::new();
        let page = ext
            .feed_page(
                &http.ctx(),
                &request(
                    "rss",
                    "https://github.com/org/repo/releases.atom",
                    OptionValues::new(),
                    None,
                ),
            )
            .await
            .unwrap();
        assert_eq!(page.title.as_deref(), Some("GitHub Releases"));
        assert_eq!(
            page.entries[0].url.as_str(),
            "https://github.com/org/repo/releases/tag/v2.3.0"
        );

        let extracted = ext
            .extract(
                &http.ctx(),
                &request(
                    "rss",
                    page.entries[0].url.as_str(),
                    OptionValues::new(),
                    None,
                ),
            )
            .await
            .unwrap();
        assert_eq!(extracted.title.as_deref(), Some("v2.3.0"));
        assert_eq!(extracted.author.as_deref(), Some("maintainer"));
        assert_eq!(
            extracted.author_url.as_ref().map(Url::as_str),
            Some("https://github.com/org/repo/releases")
        );
        assert_eq!(
            extracted.description.as_deref(),
            Some("新增 RSS 订阅\n多图相册美化")
        );
    }
}
