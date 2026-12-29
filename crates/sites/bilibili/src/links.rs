//! Recognizing Bilibili links and turning them into a `BilibiliTarget`.

use super::BilibiliTarget;
use super::dynamic::normalize_asset;
use feedbot_core::extract::{ExtractCtx, ExtractError};
use feedbot_site_common::expand_shortlink;
use url::Url;

use feedbot_site_common::{is_digits, rewrite_host};

pub(super) fn parse_target(url: &Url) -> Option<BilibiliTarget> {
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    let segments: Vec<&str> = url
        .path_segments()
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect();
    if host == "live.bilibili.com" {
        return segments
            .iter()
            .find(|s| is_digits(s))
            .map(|s| BilibiliTarget::Live((*s).to_string()));
    }
    if host == "t.bilibili.com" {
        return segments
            .first()
            .filter(|id| is_digits(id))
            .map(|id| BilibiliTarget::Dynamic((*id).to_string()));
    }
    if !is_bilibili_host(&host) {
        return None;
    }
    for (index, segment) in segments.iter().enumerate() {
        let next = segments.get(index + 1).copied();
        match segment.to_ascii_lowercase().as_str() {
            "opus" | "dynamic" if next.is_some_and(is_digits) => {
                return Some(BilibiliTarget::Dynamic(next.unwrap().to_string()));
            }
            "video" if next.is_some_and(|id| is_bvid(id) || is_av(id)) => {
                return Some(BilibiliTarget::Video(next.unwrap().to_string()));
            }
            "play" if next.is_some_and(is_ep_ss) => {
                return Some(BilibiliTarget::Bangumi(next.unwrap().to_string()));
            }
            "audio" if next.is_some_and(is_au) => {
                return Some(BilibiliTarget::Audio(next.unwrap().to_string()));
            }
            "read"
                if next == Some("mobile")
                    && segments.get(index + 2).is_some_and(|id| is_digits(id)) =>
            {
                return Some(BilibiliTarget::Article(segments[index + 2].to_string()));
            }
            "read" if next == Some("mobile") => {
                let id = url
                    .query_pairs()
                    .find(|(n, _)| n == "id")
                    .map(|(_, v)| v.into_owned())
                    .filter(|s| is_digits(s))?;
                return Some(BilibiliTarget::Article(id));
            }
            "read" if next.is_some_and(is_cv) => {
                return Some(BilibiliTarget::Article(next.unwrap().to_string()));
            }
            _ => {}
        }
    }
    None
}

pub(super) fn is_bilibili_host(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    host == "bilibili.com" || host.ends_with(".bilibili.com")
}

pub(super) fn is_short_bili_host(host: &str) -> bool {
    matches!(
        host.to_ascii_lowercase().as_str(),
        "b23.tv" | "b23.wtf" | "bili2233.cn"
    )
}

/// Host aliases, and `b23.tv/{BV…|av…}` short links whose target is known
/// without a request; other short codes are expanded in `extract`.
pub(super) fn rewrite(url: &Url) -> Option<Url> {
    let host = url.host_str()?.to_ascii_lowercase();
    if is_short_bili_host(&host) {
        let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
        let [id] = segments.as_slice() else {
            return None;
        };
        if !(is_bvid(id) || is_av(id)) {
            return None;
        }
        let mut next = url.clone();
        next.set_host(Some("bilibili.com")).ok()?;
        next.set_path(&format!("/video/{id}"));
        return Some(next);
    }
    rewrite_host(url, &["m.bilibili.com", "www.bilibili.com"], "bilibili.com")
}

/// The rest of `s` after a two-letter ASCII `prefix`, case-insensitive.
/// Never slices inside a multi-byte character.
fn after_prefix<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..2)?;
    head.eq_ignore_ascii_case(prefix).then(|| &s[2..])
}

pub(super) fn is_bvid(s: &str) -> bool {
    s.len() == 12
        && after_prefix(s, "BV").is_some_and(|rest| rest.chars().all(|c| c.is_ascii_alphanumeric()))
}

pub(super) fn is_av(s: &str) -> bool {
    after_prefix(s, "av").is_some_and(is_digits)
}

pub(super) fn is_ep_ss(s: &str) -> bool {
    after_prefix(s, "ep")
        .or_else(|| after_prefix(s, "ss"))
        .is_some_and(is_digits)
}

pub(super) fn is_au(s: &str) -> bool {
    after_prefix(s, "au").is_some_and(is_digits)
}

pub(super) fn is_cv(s: &str) -> bool {
    after_prefix(s, "cv").is_some_and(is_digits)
}

pub(super) fn av_digits(s: &str) -> Option<String> {
    if is_av(s) {
        Some(s[2..].to_string())
    } else if is_digits(s) {
        Some(s.to_string())
    } else {
        None
    }
}

pub(super) async fn expand_if_short(ctx: &ExtractCtx, url: &Url) -> Result<Url, ExtractError> {
    if is_short_bili_host(url.host_str().unwrap_or("")) {
        expand_shortlink(ctx.http.as_ref(), url).await
    } else {
        Ok(url.clone())
    }
}

pub(super) fn parse_https_url(s: &str) -> Option<Url> {
    Url::parse(&normalize_asset(s)?).ok()
}

/// 1-based `?p=N` multi-part video selector from a Bilibili video URL.
pub(super) fn parse_video_page(url: &Url) -> Option<usize> {
    url.query_pairs()
        .find(|(k, _)| k == "p")
        .and_then(|(_, v)| v.parse::<usize>().ok())
        .filter(|&p| p >= 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BilibiliExtractor;
    use feedbot_core::extract::{Extractor, HttpClient, HttpMethod, HttpRequest, HttpResponse};
    use feedbot_site_common::NoYtdlp;
    use http::HeaderMap;
    use std::sync::Arc;

    const SHORT_URL: &str = "https://bili2233.cn/a1B2c3D";

    struct ShortLinkHttp;

    #[async_trait::async_trait]
    impl HttpClient for ShortLinkHttp {
        async fn fetch(&self, request: HttpRequest) -> Result<HttpResponse, ExtractError> {
            assert!(matches!(request.method, HttpMethod::Head));
            assert!(!request.follow_redirects);
            let mut headers = HeaderMap::new();
            let status = if request.url.as_str() == SHORT_URL {
                headers.insert(
                    http::header::LOCATION,
                    http::HeaderValue::from_static("https://www.bilibili.com/video/BV1xx411c7mD"),
                );
                302
            } else {
                assert_eq!(
                    request.url.as_str(),
                    "https://www.bilibili.com/video/BV1xx411c7mD"
                );
                200
            };
            Ok(HttpResponse {
                status,
                headers,
                body: Default::default(),
                final_url: request.url,
            })
        }
    }

    #[tokio::test]
    async fn expands_bili2233_short_link_to_video() {
        let http = Arc::new(ShortLinkHttp);
        let extractor = BilibiliExtractor::new(Default::default(), http.clone(), None);
        let url = Url::parse(SHORT_URL).unwrap();
        assert!(extractor.matches(&url));
        assert!(extractor.rewrite_url(&url).is_none());

        let ctx = ExtractCtx::new(http, Arc::new(NoYtdlp));
        let target_url = expand_if_short(&ctx, &url).await.unwrap();
        assert_eq!(
            parse_target(&target_url),
            Some(BilibiliTarget::Video("BV1xx411c7mD".into()))
        );
    }

    #[test]
    fn rejects_empty_and_non_digit_ids() {
        assert_eq!(av_digits(""), None);
        assert_eq!(
            parse_target(&Url::parse("https://www.bilibili.com/read/mobile?id=").unwrap()),
            None
        );
        assert_eq!(
            parse_target(&Url::parse("https://www.bilibili.com/read/mobile?id=abc").unwrap()),
            None
        );
        assert_eq!(
            parse_target(&Url::parse("https://www.bilibili.com/read/mobile?id=42").unwrap()),
            Some(BilibiliTarget::Article("42".into()))
        );
    }
}
