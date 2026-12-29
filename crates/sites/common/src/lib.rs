//! Helpers shared by the site crates: JSON and credential access, URL
//! helpers, short-link expansion, QR rendering, and (with the `testing`
//! feature) fakes for whole `extract` / `feed` runs.

pub mod qr;
#[cfg(feature = "testing")]
pub mod testing;

pub use qr::render_qr_png;

use feedbot_core::{
    ExtractError, ExtractRequest, HttpClient, HttpRequest, MediaError, Ytdlp, YtdlpSpec,
    extract::HttpMethod,
};
use http::HeaderMap;
use serde_json::Value;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::Path;
use url::{Host, Url};

pub const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// Trimmed UTF-8 credential payload of the request, if any.
pub fn credential_text(req: &ExtractRequest) -> Option<&str> {
    let raw = std::str::from_utf8(&req.credential.as_ref()?.payload).ok()?;
    Some(raw.trim()).filter(|s| !s.is_empty())
}

/// Strip a leading `Cookie:` header name and wrapping quotes from pasted cookies.
pub fn strip_cookie_header(raw: &str) -> &str {
    let mut s = raw.trim();
    for prefix in ["Cookie:", "cookie:", "COOKIE:"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim();
            break;
        }
    }
    s.trim_matches(|c| matches!(c, '"' | '\'' | '“' | '”'))
        .trim()
}

pub fn json_str<'a>(v: &'a Value, pointer: &str) -> Option<&'a str> {
    v.pointer(pointer).and_then(Value::as_str)
}

pub fn json_u64(v: &Value, pointer: &str) -> Option<u64> {
    let v = v.pointer(pointer)?;
    v.as_u64()
        .or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok()))
        .or_else(|| {
            v.as_str()
                .map(str::trim)
                .filter(|s| is_digits(s))
                .and_then(|s| s.parse().ok())
        })
}

/// Lenient counter parse: integers, non-negative floats, or `"1,234"` strings.
pub fn json_count(v: Option<&Value>) -> Option<u64> {
    let v = v?;
    if let Some(n) = v.as_u64() {
        return Some(n);
    }
    if let Some(n) = v.as_i64() {
        return u64::try_from(n).ok();
    }
    if let Some(n) = v.as_f64()
        && n.is_finite()
        && n >= 0.0
    {
        return Some(n.trunc() as u64);
    }
    v.as_str()?.replace(',', "").trim().parse().ok()
}

pub fn trim_slash(s: &str) -> String {
    s.trim().trim_end_matches('/').to_string()
}

/// Non-empty and ASCII digits only (numeric ids from URLs and APIs).
pub fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

pub fn parse_url(s: &str) -> Result<Url, ExtractError> {
    Url::parse(s).map_err(|e| ExtractError::Failed(e.to_string()))
}

/// Last non-empty path segment, used as a download filename.
pub fn last_path_segment(url: &Url) -> Option<String> {
    url.path_segments()?
        .next_back()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Clean title text for use as the stem of a suggested media filename.
pub fn media_filename_stem(title: &str) -> String {
    let stem: String = title
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
            {
                '_'
            } else {
                ch
            }
        })
        .take(120)
        .collect();
    stem.trim_matches([' ', '.']).to_string()
}

/// Keep the 1-based inclusive page range `+p:start-end`.
pub fn select_pages<T>(mut items: Vec<T>, range: Option<(i64, i64)>) -> Vec<T> {
    let Some((start, end)) = range else {
        return items;
    };
    if items.is_empty() || start > end || end < 1 {
        return Vec::new();
    }
    let start = usize::try_from(start.max(1)).unwrap_or(usize::MAX);
    let end = usize::try_from(end).unwrap_or(usize::MAX);
    if start > items.len() {
        return Vec::new();
    }
    let end = end.min(items.len());
    items.drain(start - 1..end).collect()
}

/// `url` with its host replaced by `to` when the host is one of `from`.
pub fn rewrite_host(url: &Url, from: &[&str], to: &str) -> Option<Url> {
    let host = url.host_str()?.to_ascii_lowercase();
    if !from.contains(&host.as_str()) {
        return None;
    }
    let mut url = url.clone();
    url.set_host(Some(to)).ok()?;
    Some(url)
}

fn is_safe_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    let is_cgnat = octets[0] == 100 && (octets[1] & 0b1100_0000) == 64;
    !(ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_unspecified()
        || ip.is_documentation()
        || ip.is_multicast()
        || is_cgnat
        || octets[0] == 0)
}

fn is_safe_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_safe_ipv4(v4);
    }
    !(ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_unique_local()
        || ip.is_unicast_link_local())
}

/// Reject non-HTTP(S) schemes, localhost names, and private/loopback/link-local IP literals.
pub fn is_safe_redirect_url(url: &Url) -> bool {
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    match url.host() {
        Some(Host::Domain(domain)) => {
            let lower = domain.to_ascii_lowercase();
            let host = lower.trim_end_matches('.');
            !host.is_empty()
                && host.contains('.')
                && host != "localhost"
                && !host.ends_with(".localhost")
                && !host.ends_with(".local")
                && !host.ends_with(".internal")
                && !host.ends_with(".lan")
                && !host.ends_with(".home.arpa")
        }
        Some(Host::Ipv4(ip)) => is_safe_ipv4(ip),
        Some(Host::Ipv6(ip)) => is_safe_ipv6(ip),
        None => false,
    }
}

/// Follow redirects manually hop-by-hop with SSRF validation on every `Location`.
pub async fn expand_redirects_safe(
    http: &dyn HttpClient,
    url: &Url,
    method: HttpMethod,
    max_hops: usize,
) -> Result<Url, ExtractError> {
    if !is_safe_redirect_url(url) {
        return Err(ExtractError::Failed("重定向目标地址不受支持".into()));
    }
    let mut current = url.clone();
    for _ in 0..max_hops {
        let req = match method {
            HttpMethod::Head => HttpRequest::head(current.clone(), HeaderMap::new()),
            _ => HttpRequest::get(current.clone(), HeaderMap::new()),
        }
        .without_redirects();
        let resp = http.fetch(req).await?;
        if (300..400).contains(&resp.status) {
            let Some(location) = resp
                .headers
                .get(http::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return Ok(current);
            };
            let next = current
                .join(location)
                .map_err(|e| ExtractError::Failed(e.to_string()))?;
            if !is_safe_redirect_url(&next) {
                return Err(ExtractError::Failed("重定向目标地址不受支持".into()));
            }
            current = next;
        } else {
            return Ok(current);
        }
    }
    Err(ExtractError::Failed("短链重定向次数过多".into()))
}

/// Follow a known URL shortener hop-by-hop safely; other URLs are returned unchanged.
pub async fn expand_shortlink(http: &dyn HttpClient, url: &Url) -> Result<Url, ExtractError> {
    if !is_shortener(url) {
        return Ok(url.clone());
    }
    expand_redirects_safe(http, url, HttpMethod::Head, 5).await
}

fn is_shortener(url: &Url) -> bool {
    matches!(
        url.host_str().unwrap_or("").to_ascii_lowercase().as_str(),
        "t.co"
            | "b23.tv"
            | "b23.wtf"
            | "bili2233.cn"
            | "bit.ly"
            | "tinyurl.com"
            | "xhslink.com"
            | "youtu.be"
            | "163cn.tv"
    )
}

/// `Ytdlp` for registries built without the CLI (tests, tools): every call
/// fails. The binary always injects a real `YtdlpCli`.
pub struct NoYtdlp;

impl NoYtdlp {
    fn unavailable() -> MediaError {
        MediaError::Ytdlp("未配置 yt-dlp".into())
    }
}

#[async_trait::async_trait]
impl Ytdlp for NoYtdlp {
    async fn probe_json(&self, _url: &Url, _cookies: Option<&str>) -> Result<Value, MediaError> {
        Err(Self::unavailable())
    }

    async fn probe_playlist(
        &self,
        _url: &Url,
        _cookies: Option<&str>,
        _limit: u32,
    ) -> Result<Value, MediaError> {
        Err(Self::unavailable())
    }

    async fn download(
        &self,
        _url: &Url,
        _dest: &Path,
        _spec: &YtdlpSpec,
    ) -> Result<(), MediaError> {
        Err(Self::unavailable())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use feedbot_core::extract::HttpResponse;
    use http::HeaderValue;
    use std::future::Future;
    use std::pin::pin;
    use std::sync::Mutex;
    use std::task::{Context, Poll, Waker};

    fn block_on_ready<F: Future>(fut: F) -> F::Output {
        let mut fut = pin!(fut);
        let mut cx = Context::from_waker(Waker::noop());
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(out) => out,
            Poll::Pending => panic!("test future should complete without yielding"),
        }
    }

    struct MockRedirectHttp {
        steps: Vec<(u16, Option<&'static str>)>,
        seen: Mutex<Vec<bool>>,
    }

    #[async_trait::async_trait]
    impl HttpClient for MockRedirectHttp {
        async fn fetch(&self, req: HttpRequest) -> Result<HttpResponse, ExtractError> {
            let mut seen = self.seen.lock().unwrap();
            let idx = seen.len();
            seen.push(req.follow_redirects);
            let (status, location) = self.steps[idx];
            let mut headers = HeaderMap::new();
            if let Some(loc) = location {
                headers.insert(http::header::LOCATION, HeaderValue::from_static(loc));
            }
            Ok(HttpResponse {
                status,
                headers,
                body: Bytes::new(),
                final_url: req.url,
            })
        }
    }

    #[test]
    fn select_pages_rejects_non_positive_ranges() {
        assert_eq!(select_pages(vec![1, 2, 3], Some((0, 0))), Vec::<i32>::new());
        assert_eq!(
            select_pages(vec![1, 2, 3], Some((-5, -1))),
            Vec::<i32>::new()
        );
        assert_eq!(select_pages(vec![1, 2, 3], Some((0, 2))), vec![1, 2]);
        assert_eq!(select_pages(vec![1, 2, 3], Some((2, 99))), vec![2, 3]);
    }

    #[test]
    fn safe_redirect_url_blocks_private_loopback_and_non_http() {
        assert!(is_safe_redirect_url(
            &Url::parse("https://www.bilibili.com/video/BV1xx411c7mD").unwrap()
        ));
        for blocked in [
            "http://127.0.0.1:3000/",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.1/",
            "http://100.64.0.1/",
            "http://[::1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://localhost/admin",
            "http://localhost./admin",
            "http://sub.localhost/admin",
            "http://netease-api:3000/login/status",
            "http://printer.local/",
            "http://metadata.google.internal/",
            "ftp://example.com/file",
        ] {
            assert!(
                !is_safe_redirect_url(&Url::parse(blocked).unwrap()),
                "expected {blocked} to be rejected"
            );
        }
    }

    #[test]
    fn expand_redirects_safe_follows_chain_and_blocks_ssrf_and_loops() {
        let ok_http = MockRedirectHttp {
            steps: vec![
                (302, Some("https://b23.tv/step2")),
                (301, Some("https://www.bilibili.com/video/BV1xx411c7mD")),
                (200, None),
            ],
            seen: Mutex::new(Vec::new()),
        };
        let out = block_on_ready(expand_shortlink(
            &ok_http,
            &Url::parse("https://b23.tv/abc").unwrap(),
        ))
        .unwrap();
        assert_eq!(out.as_str(), "https://www.bilibili.com/video/BV1xx411c7mD");
        assert!(ok_http.seen.lock().unwrap().iter().all(|follow| !*follow));

        let ssrf_http = MockRedirectHttp {
            steps: vec![(302, Some("http://127.0.0.1:3000/login/status"))],
            seen: Mutex::new(Vec::new()),
        };
        let err = block_on_ready(expand_redirects_safe(
            &ssrf_http,
            &Url::parse("https://163cn.tv/abc").unwrap(),
            HttpMethod::Head,
            5,
        ))
        .unwrap_err();
        assert!(matches!(err, ExtractError::Failed(m) if m.contains("不受支持")));

        let loop_http = MockRedirectHttp {
            steps: vec![
                (302, Some("https://163cn.tv/a")),
                (302, Some("https://163cn.tv/b")),
            ],
            seen: Mutex::new(Vec::new()),
        };
        let err = block_on_ready(expand_redirects_safe(
            &loop_http,
            &Url::parse("https://163cn.tv/start").unwrap(),
            HttpMethod::Head,
            2,
        ))
        .unwrap_err();
        assert!(matches!(err, ExtractError::Failed(m) if m.contains("次数过多")));
    }
}
