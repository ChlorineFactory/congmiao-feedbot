//! Caption layouts, independent of the chat platform. A site picks a
//! [`Present`] variant through [`crate::Extractor::present`]; only a layout
//! that fits none of them implements [`Caption`]. The bot renders the blocks
//! (HTML, UTF-16 limits) and turns actions into buttons.

use crate::{Engagement, Extracted};
use url::Url;

/// 0-based index of the first item in a send group, plus how many items are being sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptionPage {
    pub index: usize,
    pub total: usize,
}

impl CaptionPage {
    pub fn single(total: usize) -> Self {
        Self { index: 0, total }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Span {
    /// Visible text that may be truncated to fit the caption budget.
    Plain(String),
    /// Bold visible text that may be truncated to fit the caption budget.
    Bold(String),
    /// Visible text that is kept only if the whole string fits.
    Atom(String),
    Link {
        href: String,
        text: String,
    },
}

impl Span {
    pub fn plain(s: impl Into<String>) -> Self {
        Self::Plain(s.into())
    }

    pub fn bold(s: impl Into<String>) -> Self {
        Self::Bold(s.into())
    }

    pub fn atom(s: impl Into<String>) -> Self {
        Self::Atom(s.into())
    }

    pub fn link(href: impl Into<String>, text: impl Into<String>) -> Self {
        Self::Link {
            href: href.into(),
            text: text.into(),
        }
    }

    pub fn visible(&self) -> &str {
        match self {
            Self::Plain(s) | Self::Bold(s) | Self::Atom(s) => s,
            Self::Link { text, .. } => text,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    Line(Vec<Span>),
    Expandable(String),
    /// Like [`Self::Expandable`], but leftover text is dropped and the caption
    /// gets a `简介过长` note instead of a follow-up message.
    ExpandableClip(String),
}

impl Block {
    pub fn plain_text(&self) -> String {
        match self {
            Self::Line(spans) => spans.iter().map(Span::visible).collect::<Vec<_>>().join(""),
            Self::Expandable(s) | Self::ExpandableClip(s) => s.clone(),
        }
    }
}

/// A link button. The chat platform turns this into its own keyboard widget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaAction {
    Url { label: &'static str, href: Url },
}

/// Layout selected by a site. [`Present::Custom`] is the escape hatch.
#[derive(Clone, Copy)]
pub enum Present {
    /// Title link, author, expandable description.
    Default,
    /// NSFW/AI badges, title link, page index, tags, expandable description.
    Gallery,
    /// Stats, expandable body, and an origin button such as `原帖`.
    Post {
        origin: &'static str,
    },
    /// Title, stats, clipped description, and an origin button such as `原片`.
    Clip {
        origin: &'static str,
    },
    Custom(&'static dyn Caption),
}

pub trait Caption: Send + Sync {
    fn blocks(&self, extracted: &Extracted, page: CaptionPage) -> Vec<Block>;
    fn actions(&self, extracted: &Extracted) -> Vec<MediaAction> {
        let _ = extracted;
        Vec::new()
    }
}

pub fn blocks(style: Present, extracted: &Extracted, page: CaptionPage) -> Vec<Block> {
    match style {
        Present::Default => default_blocks(extracted),
        Present::Gallery => gallery_blocks(extracted, page),
        Present::Post { origin } => post_blocks(extracted, origin, page),
        Present::Clip { origin } => clip_blocks(extracted, origin, page),
        Present::Custom(caption) => caption.blocks(extracted, page),
    }
}

pub fn actions(style: Present, extracted: &Extracted) -> Vec<MediaAction> {
    match style {
        Present::Post { origin } | Present::Clip { origin } => link_actions(extracted, origin),
        Present::Custom(caption) => caption.actions(extracted),
        Present::Default | Present::Gallery => Vec::new(),
    }
}

fn default_blocks(extracted: &Extracted) -> Vec<Block> {
    let url = extracted.canonical_url.as_str();
    let title = extracted
        .title
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(url);
    let mut spans = vec![Span::link(url, title)];
    if let Some(author) = extracted.author.as_deref().filter(|s| !s.is_empty()) {
        spans.push(Span::atom(" / "));
        match extracted.author_url.as_ref() {
            Some(author_url) => spans.push(Span::link(author_url.as_str(), author)),
            None => spans.push(Span::plain(author)),
        }
    }
    let mut out = vec![Block::Line(spans)];
    if let Some(desc) = trimmed(&extracted.description) {
        out.push(Block::Expandable(desc.to_string()));
    }
    out
}

fn gallery_blocks(extracted: &Extracted, page: CaptionPage) -> Vec<Block> {
    let mut spans = Vec::new();
    let mut badges = Vec::new();
    if extracted.nsfw {
        badges.push("#NSFW");
    }
    if extracted.ai {
        badges.push("#AI");
    }
    if !badges.is_empty() {
        spans.push(Span::plain(badges.join(" ")));
        spans.push(Span::atom(" "));
    }

    let url = extracted.canonical_url.as_str();
    let title = extracted
        .title
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(url);
    spans.push(Span::link(url, title));

    if let Some(author) = extracted.author.as_deref().filter(|s| !s.is_empty()) {
        spans.push(Span::atom(" / "));
        match extracted.author_url.as_ref() {
            Some(author_url) => spans.push(Span::link(author_url.as_str(), author)),
            None => spans.push(Span::plain(author)),
        }
    }

    if page.total > 1 && page.index > 0 {
        spans.push(Span::atom(format!(" {}/{}", page.index + 1, page.total)));
    }

    let mut out = vec![Block::Line(spans)];
    if let Some(tags) = tag_line(&extracted.tags) {
        out.push(Block::Expandable(tags));
    }
    if let Some(desc) = trimmed(&extracted.description) {
        out.push(Block::Expandable(desc.to_string()));
    }
    out
}

fn origin_of(extracted: &Extracted, fallback: &'static str) -> &'static str {
    extracted.origin_label.unwrap_or(fallback)
}

fn post_blocks(extracted: &Extracted, origin: &'static str, page: CaptionPage) -> Vec<Block> {
    let mut out = Vec::new();
    if let Some(line) = post_header(extracted, origin_of(extracted, origin), page) {
        out.push(Block::Line(line));
    }
    if let Some(stats_text) = stats_line_for(extracted.engagement.as_ref(), extracted.is_live) {
        out.push(Block::Line(vec![Span::plain(stats_text)]));
    }
    if let Some(desc) = trimmed(&extracted.description) {
        out.push(Block::Expandable(desc.to_string()));
    }
    out
}

fn clip_blocks(extracted: &Extracted, origin: &'static str, page: CaptionPage) -> Vec<Block> {
    let mut out = Vec::new();
    let label = origin_of(extracted, origin);
    let has_title = extracted
        .title
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    if let Some(line) = clip_header(extracted, page) {
        out.push(Block::Line(line));
    }
    if let Some(meta) = clip_meta(extracted, label, has_title, page) {
        out.push(Block::Line(meta));
    }
    if let Some(desc) = trimmed(&extracted.description) {
        out.push(Block::ExpandableClip(desc.to_string()));
    }
    out
}

fn post_header(
    extracted: &Extracted,
    origin: &'static str,
    page: CaptionPage,
) -> Option<Vec<Span>> {
    let mut spans = Vec::new();
    let album_mode = page.total > 1;
    let author = extracted
        .author
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if extracted.nsfw {
        spans.push(Span::plain("#NSFW"));
    }

    if album_mode {
        if !spans.is_empty() {
            spans.push(Span::atom(" "));
        }
        if let Some(author) = author {
            match extracted.author_url.as_ref() {
                Some(url) => spans.push(Span::link(url.as_str(), author)),
                None => spans.push(Span::bold(author)),
            }
            spans.push(Span::atom(" · "));
        }
        spans.push(Span::link(extracted.canonical_url.as_str(), origin));
        if page.index > 0 {
            spans.push(Span::atom(format!(" {}/{}", page.index + 1, page.total)));
        }
    } else if let Some(author) = author {
        if !spans.is_empty() {
            spans.push(Span::atom(" "));
        }
        spans.push(Span::bold(author));
    }

    if spans.is_empty() { None } else { Some(spans) }
}

fn clip_header(extracted: &Extracted, page: CaptionPage) -> Option<Vec<Span>> {
    let mut spans = Vec::new();
    let album_mode = page.total > 1;
    if extracted.nsfw {
        spans.push(Span::plain("#NSFW"));
    }
    if let Some(title) = extracted
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !spans.is_empty() {
            spans.push(Span::atom(" "));
        }
        if album_mode {
            spans.push(Span::link(extracted.canonical_url.as_str(), title));
            if page.index > 0 {
                spans.push(Span::atom(format!(" {}/{}", page.index + 1, page.total)));
            }
        } else {
            spans.push(Span::bold(title));
        }
    }
    if spans.is_empty() { None } else { Some(spans) }
}

fn clip_meta(
    extracted: &Extracted,
    origin: &'static str,
    has_title: bool,
    page: CaptionPage,
) -> Option<Vec<Span>> {
    let mut spans = Vec::new();
    let album_mode = page.total > 1;
    if let Some(author) = extracted
        .author
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if album_mode && let Some(url) = extracted.author_url.as_ref() {
            spans.push(Span::link(url.as_str(), author));
        } else {
            spans.push(Span::plain(author));
        }
    }
    if album_mode && !has_title {
        if !spans.is_empty() {
            spans.push(Span::atom(" · "));
        }
        spans.push(Span::link(extracted.canonical_url.as_str(), origin));
        if page.index > 0 {
            spans.push(Span::atom(format!(" {}/{}", page.index + 1, page.total)));
        }
    }
    if let Some(stats_text) = stats_line_for(extracted.engagement.as_ref(), extracted.is_live) {
        if !spans.is_empty() {
            spans.push(Span::atom(" · "));
        }
        spans.push(Span::plain(stats_text));
    }
    if spans.is_empty() { None } else { Some(spans) }
}

fn link_actions(extracted: &Extracted, origin: &'static str) -> Vec<MediaAction> {
    let label = origin_of(extracted, origin);
    let mut row = Vec::new();
    if let Some(url) = extracted.author_url.as_ref() {
        row.push(MediaAction::Url {
            label: "作者",
            href: url.clone(),
        });
    }
    row.push(MediaAction::Url {
        label,
        href: extracted.canonical_url.clone(),
    });
    row
}

fn tag_line(tags: &[String]) -> Option<String> {
    let line = tags
        .iter()
        .filter(|t| !t.is_empty())
        .map(|t| format!("#{t}"))
        .collect::<Vec<_>>()
        .join(" ");
    if line.is_empty() { None } else { Some(line) }
}

fn trimmed(text: &Option<String>) -> Option<&str> {
    text.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

pub fn stats_line(engagement: Option<&Engagement>) -> Option<String> {
    stats_line_for(engagement, false)
}

pub fn stats_line_for(engagement: Option<&Engagement>, is_live: bool) -> Option<String> {
    let mut parts = Vec::new();
    if is_live {
        match engagement.and_then(|e| e.views) {
            Some(n) => parts.push(format!("直播中 · 在线 {}", format_count(n))),
            None => parts.push("直播中".into()),
        }
        if let Some(e) = engagement {
            if let Some(n) = e.likes {
                parts.push(format!("点赞 {}", format_count(n)));
            }
            if let Some(n) = e.shares {
                parts.push(format!("分享 {}", format_count(n)));
            }
            if let Some(n) = e.comments {
                parts.push(format!("评论 {}", format_count(n)));
            }
        }
        return Some(parts.join(" · "));
    }
    let e = engagement?;
    if let Some(n) = e.views {
        parts.push(format!("浏览 {}", format_count(n)));
    }
    if let Some(n) = e.likes {
        parts.push(format!("点赞 {}", format_count(n)));
    }
    if let Some(n) = e.shares {
        parts.push(format!("分享 {}", format_count(n)));
    }
    if let Some(n) = e.comments {
        parts.push(format!("评论 {}", format_count(n)));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" · "))
    }
}

pub fn format_count(n: u64) -> String {
    if n >= 100_000_000 {
        one_decimal(n as f64 / 100_000_000.0, "亿")
    } else if n >= 10_000 {
        one_decimal(n as f64 / 10_000.0, "万")
    } else {
        n.to_string()
    }
}

fn one_decimal(v: f64, unit: &str) -> String {
    let s = format!("{v:.1}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    format!("{s}{unit}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MediaItem, MediaKind, MediaSource};
    use http::HeaderMap;

    fn item() -> MediaItem {
        MediaItem {
            id: "p".into(),
            kind: MediaKind::Photo,
            source: MediaSource::Direct {
                url: Url::parse("https://example.com/p.png").unwrap(),
                headers: HeaderMap::new(),
            },
            filename: None,
            cover: None,
        }
    }

    fn extracted() -> Extracted {
        Extracted {
            extractor_id: "pixiv".into(),
            canonical_url: Url::parse("https://example.com/a").unwrap(),
            title: Some("T".into()),
            author: Some("bob".into()),
            author_url: Some(Url::parse("https://example.com/u/1").unwrap()),
            description: Some("hello".into()),
            tags: vec!["cat".into()],
            nsfw: true,
            ai: true,
            is_live: false,
            origin_label: None,
            engagement: Some(Engagement {
                views: Some(12_345),
                likes: Some(320),
                shares: Some(18),
                comments: Some(41),
            }),
            items: vec![item(), item()],
        }
    }

    #[test]
    fn gallery_keeps_badges_tags_and_page() {
        let page = CaptionPage {
            index: 1,
            total: 12,
        };
        let blocks = blocks(Present::Gallery, &extracted(), page);
        assert!(blocks[0].plain_text().starts_with("#NSFW #AI "));
        assert!(blocks[0].plain_text().contains("T"));
        assert!(blocks[0].plain_text().contains(" / bob"));
        assert!(blocks[0].plain_text().contains(" 2/12"));
        assert!(matches!(blocks[1], Block::Expandable(ref s) if s == "#cat"));
        assert!(matches!(blocks[2], Block::Expandable(ref s) if s == "hello"));
        assert!(actions(Present::Gallery, &extracted()).is_empty());
    }

    #[test]
    fn post_skips_title_and_uses_origin_button() {
        let blocks = blocks(
            Present::Post { origin: "原帖" },
            &extracted(),
            CaptionPage::single(1),
        );
        let text = blocks
            .iter()
            .map(Block::plain_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("#NSFW bob"));
        assert!(text.contains("浏览 1.2万 · 点赞 320 · 分享 18 · 评论 41"));
        assert!(!text.contains(" / bob"));
        assert!(matches!(blocks.last(), Some(Block::Expandable(_))));
        let actions = actions(Present::Post { origin: "原帖" }, &extracted());
        assert_eq!(actions.len(), 2);
        assert!(matches!(
            &actions[1],
            MediaAction::Url {
                label: "原帖", ..
            }
        ));
    }

    #[test]
    fn post_and_clip_albums_embed_author_and_origin_links_and_live_overrides_label() {
        let mut ex = extracted();
        let album = blocks(
            Present::Post { origin: "原帖" },
            &ex,
            CaptionPage { index: 1, total: 4 },
        );
        assert_eq!(album[0].plain_text(), "#NSFW bob · 原帖 2/4");

        ex.is_live = true;
        ex.origin_label = Some("直播间");
        let live_blocks = blocks(
            Present::Clip { origin: "原片" },
            &ex,
            CaptionPage::single(1),
        );
        assert!(
            live_blocks[1]
                .plain_text()
                .contains("bob · 直播中 · 在线 1.2万")
        );
        let live_actions = actions(Present::Clip { origin: "原片" }, &ex);
        assert!(matches!(
            live_actions.last(),
            Some(MediaAction::Url {
                label: "直播间",
                ..
            })
        ));
    }

    #[test]
    fn clip_uses_clipped_description_and_origin_button() {
        let blocks = blocks(
            Present::Clip { origin: "原片" },
            &extracted(),
            CaptionPage::single(1),
        );
        assert!(matches!(blocks.last(), Some(Block::ExpandableClip(_))));
        let actions = actions(Present::Clip { origin: "原片" }, &extracted());
        assert!(matches!(
            actions.last(),
            Some(MediaAction::Url {
                label: "原片", ..
            })
        ));
    }

    #[test]
    fn default_is_title_author_description() {
        let blocks = blocks(Present::Default, &extracted(), CaptionPage::single(4));
        assert!(matches!(blocks[0], Block::Line(_)));
        assert!(!blocks[0].plain_text().contains("#NSFW"));
        assert!(!blocks[0].plain_text().contains("1/4"));
        assert!(matches!(blocks[1], Block::Expandable(_)));
    }

    #[test]
    fn format_count_uses_wan_and_yi() {
        assert_eq!(format_count(320), "320");
        assert_eq!(format_count(10_000), "1万");
        assert_eq!(format_count(12_345), "1.2万");
        assert_eq!(format_count(100_000_000), "1亿");
    }

    #[test]
    fn stats_omit_missing_and_do_not_invent_zero() {
        let stats = |views, likes| {
            stats_line(Some(&Engagement {
                views,
                likes,
                shares: None,
                comments: None,
            }))
        };
        assert_eq!(
            stats(Some(12_345), Some(320)),
            Some("浏览 1.2万 · 点赞 320".into())
        );
        assert_eq!(stats(None, Some(7)), Some("点赞 7".into()));
        assert!(stats_line(None).is_none());
        assert!(stats_line(Some(&Engagement::default())).is_none());
    }
}
