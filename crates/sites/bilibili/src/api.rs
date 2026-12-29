//! Request plumbing (headers, buvid, JSON envelope) and per-target extract methods.

use super::auth::{cookie_has_value, join_pairs, map_bili_code, merge_cookies};
use super::content::{article_from_api, audio_from_api, live_from_room};
use super::dynamic::{
    OpusProjection, apply_opus, dynamic_from_item, embedded_url, needs_opus, opus_from_item,
    pictures_from_dynamic, source_id,
};
use super::links::{av_digits, is_bvid, parse_target, parse_video_page};
use super::video::extracted_from_view;
use super::wbi::{self, WbiKey};
use super::{BilibiliExtractor, BilibiliTarget};
use feedbot_core::extract::{ExtractCtx, ExtractError, Extracted, HttpRequest};
use feedbot_core::options::OptionValue;
use http::{HeaderMap, HeaderValue, header};
use serde_json::Value;
use std::collections::BTreeMap;
use std::time::Instant;
use url::Url;

use feedbot_site_common::{BROWSER_UA, is_digits, json_str, json_u64, select_pages};

const ACCEPT: &str = "application/json, text/plain, */*";
const ACCEPT_LANGUAGE: &str = "zh-CN,zh;q=0.9,en;q=0.8";
const OPUS_FEATURES: &str = "itemOpusStyle,opusBigCover,onlyfansVote,endFooterHidden,decorationCard,onlyfansAssetsV2,ugcDelete,onlyfansQaCard,commentsNewVersion";

impl BilibiliExtractor {
    pub(super) async fn extract_video(
        &self,
        ctx: &ExtractCtx,
        bvid: Option<&str>,
        aid: Option<&str>,
        url_page: Option<usize>,
        cookie: Option<&str>,
        options: &feedbot_core::options::OptionValues,
    ) -> Result<Extracted, ExtractError> {
        let mut params = Vec::new();
        if let Some(v) = bvid.filter(|s| is_bvid(s)) {
            params.push(("bvid".into(), v.to_string()));
        } else if let Some(v) = bvid.and_then(av_digits).or(aid.map(str::to_string)) {
            params.push(("aid".into(), v));
        } else if let Some(v) = bvid {
            if is_bvid(v) {
                params.push(("bvid".into(), v.to_string()));
            } else if let Some(n) = av_digits(v) {
                params.push(("aid".into(), n));
            } else {
                return Err(ExtractError::Unsupported);
            }
        } else {
            return Err(ExtractError::Unsupported);
        }
        let view = self
            .api_json(
                ctx,
                &self.api_base,
                "/x/web-interface/view",
                &params,
                cookie,
            )
            .await?;
        let data = view
            .get("data")
            .cloned()
            .ok_or_else(|| ExtractError::Failed("视频详情缺少 data".into()))?;
        extracted_from_view(self, ctx, data, url_page, cookie, options).await
    }

    pub(super) async fn extract_bangumi(
        &self,
        ctx: &ExtractCtx,
        id: &str,
        cookie: Option<&str>,
        options: &feedbot_core::options::OptionValues,
    ) -> Result<Extracted, ExtractError> {
        let digits = id
            .get(2..)
            .filter(|s| is_digits(s))
            .ok_or(ExtractError::Unsupported)?;
        let key = if id.len() >= 2 && id[..2].eq_ignore_ascii_case("ss") {
            "season_id"
        } else {
            "ep_id"
        };
        let root = self
            .api_json(
                ctx,
                &self.api_base,
                "/pgc/view/web/season",
                &[(key.into(), digits.into())],
                cookie,
            )
            .await?;
        let bvid = bangumi_episode_bvid(&root, key, digits)?;
        let mut extracted = self
            .extract_video(ctx, Some(&bvid), None, None, cookie, options)
            .await?;
        if extracted.origin_label.is_none() {
            extracted.origin_label = Some("原番");
        }
        Ok(extracted)
    }

    pub(super) async fn extract_live(
        &self,
        ctx: &ExtractCtx,
        room: &str,
        cookie: Option<&str>,
    ) -> Result<Extracted, ExtractError> {
        let root = self
            .api_json(
                ctx,
                &self.live_api_base,
                "/xlive/web-room/v1/index/getInfoByRoom",
                &[("room_id".into(), room.into())],
                cookie,
            )
            .await?;
        live_from_room(room, &root, &media_headers(cookie)?)
    }

    pub(super) async fn extract_dynamic(
        &self,
        ctx: &ExtractCtx,
        id: &str,
        cookie: Option<&str>,
        options: &feedbot_core::options::OptionValues,
    ) -> Result<Extracted, ExtractError> {
        let root = self
            .api_json(
                ctx,
                &self.api_base,
                "/x/polymer/web-dynamic/v1/detail",
                &[
                    ("id".into(), id.into()),
                    ("features".into(), OPUS_FEATURES.into()),
                ],
                cookie,
            )
            .await?;
        let item = root
            .pointer("/data/item")
            .filter(|v| !v.is_null())
            .cloned()
            .ok_or_else(|| ExtractError::Failed("动态不存在".into()))?;
        let mut extracted = dynamic_from_item(id, &item, &media_headers(cookie)?)?;
        let source_item = item.get("orig").filter(|v| !v.is_null()).unwrap_or(&item);
        let source_dynamic = source_item
            .pointer("/modules/module_dynamic")
            .unwrap_or(&Value::Null);
        if needs_opus(&item)
            && let Ok(opus) = self
                .fetch_opus(ctx, source_id(source_item, id), cookie)
                .await
        {
            apply_opus(&mut extracted, opus, &item);
        }
        let mut used_nested = false;
        if pictures_from_dynamic(source_dynamic).is_empty()
            && let Some(url) =
                embedded_url(source_dynamic.pointer("/major").unwrap_or(&Value::Null))
            && let Ok(parsed) = Url::parse(&url)
            && let Some(target) = parse_target(&parsed)
            && let Ok(nested) = self
                .extract_nested(ctx, target, parse_video_page(&parsed), cookie, options)
                .await
        {
            used_nested = true;
            if extracted.title.as_deref().is_none_or(str::is_empty) {
                extracted.title = nested.title;
            }
            if extracted.description.as_deref().is_none_or(str::is_empty) {
                extracted.description = nested.description;
            }
            if (extracted.engagement.is_none()
                || json_str(&item, "/type") == Some("DYNAMIC_TYPE_LIVE_RCMD"))
                && nested.engagement.is_some()
            {
                extracted.engagement = nested.engagement;
            }
            if !nested.items.is_empty() {
                extracted.items = nested.items;
            }
        }
        if !used_nested
            && !extracted.items.is_empty()
            && let Some(OptionValue::IntRange { start, end }) = options.get("p")
        {
            extracted.items = select_pages(extracted.items, Some((*start, *end)));
            if extracted.items.is_empty() {
                return Err(ExtractError::Failed("没有符合条件的页".into()));
            }
        }
        Ok(extracted)
    }

    pub(super) async fn extract_nested(
        &self,
        ctx: &ExtractCtx,
        target: BilibiliTarget,
        url_page: Option<usize>,
        cookie: Option<&str>,
        options: &feedbot_core::options::OptionValues,
    ) -> Result<Extracted, ExtractError> {
        match target {
            BilibiliTarget::Video(id) => {
                self.extract_video(ctx, Some(&id), None, url_page, cookie, options)
                    .await
            }
            BilibiliTarget::Bangumi(id) => self.extract_bangumi(ctx, &id, cookie, options).await,
            BilibiliTarget::Live(room) => self.extract_live(ctx, &room, cookie).await,
            BilibiliTarget::Audio(id) => self.extract_audio(ctx, &id, cookie).await,
            BilibiliTarget::Article(id) => self.extract_article(ctx, &id, cookie, options).await,
            BilibiliTarget::Dynamic(_) => Err(ExtractError::Unsupported),
        }
    }

    pub(super) async fn fetch_opus(
        &self,
        ctx: &ExtractCtx,
        id: &str,
        cookie: Option<&str>,
    ) -> Result<OpusProjection, ExtractError> {
        let root = self
            .api_json(
                ctx,
                &self.api_base,
                "/x/polymer/web-dynamic/v1/opus/detail",
                &[
                    ("id".into(), id.into()),
                    ("features".into(), OPUS_FEATURES.into()),
                    ("timezone_offset".into(), "-480".into()),
                ],
                cookie,
            )
            .await?;
        let item = root
            .pointer("/data/item")
            .ok_or_else(|| ExtractError::Failed("Opus 详情缺少 item".into()))?;
        Ok(opus_from_item(item))
    }

    pub(super) async fn extract_audio(
        &self,
        ctx: &ExtractCtx,
        id: &str,
        cookie: Option<&str>,
    ) -> Result<Extracted, ExtractError> {
        let sid = id.trim_start_matches(|c: char| !c.is_ascii_digit());
        let song = self
            .api_json(
                ctx,
                &self.www_base,
                "/audio/music-service-c/web/song/info",
                &[("sid".into(), sid.into())],
                cookie,
            )
            .await?;
        let stream = self
            .api_json(
                ctx,
                &self.www_base,
                "/audio/music-service-c/web/url",
                &[
                    ("sid".into(), sid.into()),
                    ("quality".into(), "2".into()),
                    ("privilege".into(), "2".into()),
                ],
                cookie,
            )
            .await?;
        audio_from_api(sid, &song, &stream, media_headers(cookie)?, self.cdn)
    }

    pub(super) async fn extract_article(
        &self,
        ctx: &ExtractCtx,
        id: &str,
        cookie: Option<&str>,
        options: &feedbot_core::options::OptionValues,
    ) -> Result<Extracted, ExtractError> {
        let cv = id.trim_start_matches(|c: char| !c.is_ascii_digit());
        let root = self
            .api_json(
                ctx,
                &self.api_base,
                "/x/article/viewinfo",
                &[
                    ("id".into(), cv.into()),
                    ("mobi_app".into(), "pc".into()),
                    ("from".into(), "web".into()),
                ],
                cookie,
            )
            .await?;
        let mut extracted = article_from_api(cv, &root, &media_headers(cookie)?)?;
        if !extracted.items.is_empty()
            && let Some(OptionValue::IntRange { start, end }) = options.get("p")
        {
            extracted.items = select_pages(extracted.items, Some((*start, *end)));
            if extracted.items.is_empty() {
                return Err(ExtractError::Failed("没有符合条件的页".into()));
            }
        }
        Ok(extracted)
    }

    pub(super) async fn api_json(
        &self,
        ctx: &ExtractCtx,
        base: &str,
        path: &str,
        params: &[(String, String)],
        cookie: Option<&str>,
    ) -> Result<Value, ExtractError> {
        self.request_json(ctx, base, path, params, cookie, false)
            .await
    }

    /// [`Self::api_json`] with a WBI-signed query.
    pub(super) async fn wbi_json(
        &self,
        ctx: &ExtractCtx,
        base: &str,
        path: &str,
        params: &[(String, String)],
        cookie: Option<&str>,
    ) -> Result<Value, ExtractError> {
        self.request_json(ctx, base, path, params, cookie, true)
            .await
    }

    /// One retry after a -352 risk check, with a fresh buvid (and WBI key).
    async fn request_json(
        &self,
        ctx: &ExtractCtx,
        base: &str,
        path: &str,
        params: &[(String, String)],
        cookie: Option<&str>,
        signed: bool,
    ) -> Result<Value, ExtractError> {
        self.ensure_buvid(ctx, false).await;
        for attempt in 0..2 {
            let headers = self.request_headers(cookie)?;
            let url = if signed {
                let mixin = self.wbi_mixin(ctx, cookie, attempt > 0).await?;
                let mut url = build_url(base, path, &[])?;
                url.set_query(Some(&wbi::signed_query(params, &mixin, wbi::now_secs())));
                url
            } else {
                build_url(base, path, params)?
            };
            let resp = ctx.http.fetch(HttpRequest::get(url, headers)).await?;
            check_http_status(resp.status)?;
            let value: Value = serde_json::from_slice(&resp.body)
                .map_err(|e| ExtractError::Failed(e.to_string()))?;
            let code = value
                .get("code")
                .and_then(Value::as_i64)
                .ok_or_else(|| ExtractError::Failed("Bilibili 响应缺少 code".into()))?;
            if code == -352 && attempt == 0 {
                self.ensure_buvid(ctx, true).await;
                continue;
            }
            return map_bili_code(code, value);
        }
        Err(ExtractError::Failed(
            "Bilibili 风控校验失败，请稍后重试".into(),
        ))
    }

    /// Cached WBI mixin key; refetched after [`wbi::KEY_TTL`] or when `force`.
    async fn wbi_mixin(
        &self,
        ctx: &ExtractCtx,
        cookie: Option<&str>,
        force: bool,
    ) -> Result<String, ExtractError> {
        if !force {
            let guard = self.wbi_key.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(key) = guard
                .as_ref()
                .filter(|k| k.fetched.elapsed() < wbi::KEY_TTL)
            {
                return Ok(key.mixin.clone());
            }
        }
        let url = build_url(&self.api_base, "/x/web-interface/nav", &[])?;
        let resp = ctx
            .http
            .fetch(HttpRequest::get(url, self.request_headers(cookie)?))
            .await?;
        check_http_status(resp.status)?;
        let mixin = serde_json::from_slice::<Value>(&resp.body)
            .ok()
            .and_then(|nav| wbi::mixin_from_nav(&nav))
            .ok_or_else(|| ExtractError::Failed("Bilibili 未返回 WBI 签名密钥".into()))?;
        *self.wbi_key.lock().unwrap_or_else(|e| e.into_inner()) = Some(WbiKey {
            mixin: mixin.clone(),
            fetched: Instant::now(),
        });
        Ok(mixin)
    }

    pub(super) async fn ensure_buvid(&self, ctx: &ExtractCtx, force: bool) {
        {
            let mut guard = self.device_cookie.lock().unwrap_or_else(|e| e.into_inner());
            if !force
                && guard
                    .as_deref()
                    .is_some_and(|c| cookie_has_value(c, "buvid3"))
            {
                return;
            }
            if force {
                *guard = None;
            }
        }
        let Ok(url) = Url::parse(&format!("{}/x/frontend/finger/spi", self.api_base)) else {
            return;
        };
        let Ok(headers) = browser_headers(None) else {
            return;
        };
        let Ok(resp) = ctx.http.fetch(HttpRequest::get(url, headers)).await else {
            return;
        };
        let Ok(value) = serde_json::from_slice::<Value>(&resp.body) else {
            return;
        };
        let Some(buvid3) = json_str(&value, "/data/b_3").filter(|s| !s.is_empty()) else {
            return;
        };
        let buvid4 = json_str(&value, "/data/b_4").filter(|s| !s.is_empty());
        let mut pairs = BTreeMap::new();
        pairs.insert("buvid3".into(), buvid3.to_string());
        if let Some(v) = buvid4 {
            pairs.insert("buvid4".into(), v.to_string());
        }
        let joined = join_pairs(&pairs);
        *self.device_cookie.lock().unwrap_or_else(|e| e.into_inner()) = Some(joined);
    }

    pub(super) fn request_headers(&self, account: Option<&str>) -> Result<HeaderMap, ExtractError> {
        let device = self
            .device_cookie
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let merged = merge_cookies(account, device.as_deref());
        browser_headers(merged.as_deref())
    }
}

pub(super) fn media_headers(_cookie: Option<&str>) -> Result<HeaderMap, ExtractError> {
    // Never forward session cookies to CDN/image hosts.
    browser_headers(None)
}

fn check_http_status(status: u16) -> Result<(), ExtractError> {
    match status {
        200..=299 => Ok(()),
        412 => Err(ExtractError::Failed(
            "Bilibili 风控校验失败（HTTP 412），请稍后重试或使用 /login bili 更新登录状态".into(),
        )),
        429 | 500..=599 => Err(ExtractError::Network(format!("HTTP {status}"))),
        _ => Err(ExtractError::Failed(format!("HTTP {status}"))),
    }
}

pub(super) fn browser_headers(cookie: Option<&str>) -> Result<HeaderMap, ExtractError> {
    let mut headers = HeaderMap::new();
    headers.insert(header::USER_AGENT, HeaderValue::from_static(BROWSER_UA));
    headers.insert(header::ACCEPT, HeaderValue::from_static(ACCEPT));
    headers.insert(
        header::ACCEPT_LANGUAGE,
        HeaderValue::from_static(ACCEPT_LANGUAGE),
    );
    headers.insert(
        header::ORIGIN,
        HeaderValue::from_static("https://www.bilibili.com"),
    );
    headers.insert(
        header::REFERER,
        HeaderValue::from_static("https://www.bilibili.com/"),
    );
    if let Some(c) = cookie.filter(|s| !s.is_empty()) {
        let value = HeaderValue::from_str(c)
            .map_err(|_| ExtractError::Failed("cookie 含有非法字符".into()))?;
        headers.insert(header::COOKIE, value);
    }
    Ok(headers)
}

pub(super) fn build_url(
    base: &str,
    path: &str,
    params: &[(String, String)],
) -> Result<Url, ExtractError> {
    let mut url =
        Url::parse(&format!("{base}{path}")).map_err(|e| ExtractError::Failed(e.to_string()))?;
    {
        let mut q = url.query_pairs_mut();
        for (k, v) in params {
            q.append_pair(k, v);
        }
    }
    Ok(url)
}

fn bangumi_episode_bvid(root: &Value, key: &str, digits: &str) -> Result<String, ExtractError> {
    let main_episodes = root
        .pointer("/result/episodes")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let section_episodes = root
        .pointer("/result/section")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|sec| sec.get("episodes").and_then(Value::as_array))
        .flatten();
    let mut all_episodes = main_episodes.iter().chain(section_episodes);
    let episode = if key == "ep_id" {
        all_episodes
            .find(|e| json_u64(e, "/id").map(|n| n.to_string()) == Some(digits.into()))
            .ok_or_else(|| ExtractError::Failed("未找到指定番剧分集".into()))?
    } else {
        all_episodes
            .next()
            .ok_or_else(|| ExtractError::Failed("番剧没有分集".into()))?
    };
    json_str(episode, "/bvid")
        .map(str::to_string)
        .ok_or_else(|| ExtractError::Failed("番剧缺少 bvid".into()))
}

#[cfg(test)]
mod tests {
    use crate::{BilibiliCdn, BilibiliEndpoints, BilibiliExtractor};
    use feedbot_core::extract::{ExtractError, Extractor, MediaSource};
    use feedbot_core::options::OptionValues;
    use feedbot_site_common::testing::{FakeHttp, request};
    use serde_json::json;
    use std::sync::Arc;

    const SPI: &str = "api.bilibili.com/x/frontend/finger/spi";
    const NAV: &str = "api.bilibili.com/x/web-interface/nav";
    const SPACE: &str = "api.bilibili.com/x/polymer/web-dynamic/v1/feed/space";

    fn base() -> FakeHttp {
        FakeHttp::new()
            .json(
                SPI,
                json!({ "code": 0, "data": { "b_3": "B3", "b_4": "B4" } }),
            )
            .json(
                NAV,
                json!({ "code": -101, "data": { "wbi_img": {
                "img_url": "https://i0.hdslb.com/bfs/wbi/7cd084941338484aae1ad9425b84077c.png",
                "sub_url": "https://i0.hdslb.com/bfs/wbi/4932caff0ff746eab6f01bf08b70ac45.png"
            } } }),
            )
    }

    fn extractor(http: &Arc<FakeHttp>) -> BilibiliExtractor {
        BilibiliExtractor::new(Default::default(), http.clone(), None)
    }

    #[tokio::test]
    async fn video_with_default_quality_backup_cdn_and_login() {
        let http = Arc::new(
            base()
                .json("api.bilibili.com/x/web-interface/view", json!({ "code": 0, "data": {
                    "bvid": "BV1xx411c7mD", "cid": 5, "title": "标题",
                    "owner": { "mid": 2, "name": "up" }
                } }))
                .json("api.bilibili.com/x/player/playurl", json!({ "code": 0, "data": { "dash": {
                    "video": [
                        { "baseUrl": "https://upos.example/1080.m4s", "height": 1080, "codecid": 7 },
                        {
                            "baseUrl": "https://upos.example/720.m4s",
                            "backupUrl": ["https://upos.example/720.m4s", "invalid", "//mirror.example/720.m4s"],
                            "backup_url": ["http://mirror.example/720.m4s", "https://mirror-two.example/720.m4s", "https://unused.example/720.m4s"],
                            "height": 720,
                            "codecid": 7
                        }
                    ],
                    "audio": [{
                        "baseUrl": "invalid",
                        "base_url": "https://upos.example/a.m4s",
                        "backup_url": ["//mirror.example/a.m4s"]
                    }]
                } } })),
        );
        let ext = BilibiliExtractor::new(
            BilibiliEndpoints {
                cdn: BilibiliCdn::BackupUrl,
                ..Default::default()
            },
            http.clone(),
            None,
        );
        let options = ext.resolve_options(&OptionValues::new(), &[]).unwrap();
        let req = request(
            "bilibili",
            "https://www.bilibili.com/video/BV1xx411c7mD",
            options,
            Some("SESSDATA=s"),
        );
        let extracted = ext.extract(&http.ctx(), &req).await.unwrap();

        assert_eq!(extracted.title.as_deref(), Some("标题"));
        let MediaSource::Streams {
            stream,
            audio: Some(audio),
            headers,
        } = &extracted.items[0].source
        else {
            panic!("{:?}", extracted.items[0].source);
        };
        assert_eq!(
            stream
                .urls
                .iter()
                .map(|url| url.as_str())
                .collect::<Vec<_>>(),
            [
                "https://mirror.example/720.m4s",
                "https://mirror-two.example/720.m4s",
                "https://upos.example/720.m4s",
            ]
        );
        assert_eq!(
            audio
                .urls
                .iter()
                .map(|url| url.as_str())
                .collect::<Vec<_>>(),
            ["https://mirror.example/a.m4s", "https://upos.example/a.m4s"]
        );
        assert!(!headers.contains_key(http::header::COOKIE));
        assert_eq!(headers[http::header::REFERER], "https://www.bilibili.com/");
        assert_eq!(headers[http::header::RANGE], "bytes=0-");
        let play = http.last("api.bilibili.com/x/player/playurl");
        assert!(!play.headers.contains_key(http::header::RANGE));
        assert!(play.url.query().unwrap().contains("cid=5"));
        assert!(play.url.query().unwrap().contains("qn=64"));
        let cookie = play.headers["cookie"].to_str().unwrap();
        assert!(
            cookie.contains("SESSDATA=s") && cookie.contains("buvid3=B3"),
            "{cookie}"
        );
    }

    #[tokio::test]
    async fn space_feed_is_signed_and_key_cached() {
        let http = Arc::new(base().json(
            SPACE,
            json!({ "code": 0, "data": { "items": [
            { "id_str": "300", "type": "DYNAMIC_TYPE_WORD",
              "modules": { "module_author": { "pub_ts": 3 } } }
        ] } }),
        ));
        let ext = extractor(&http);
        let req = request(
            "bilibili",
            "https://space.bilibili.com/2",
            OptionValues::new(),
            None,
        );
        for _ in 0..2 {
            let entries = ext.feed(&http.ctx(), &req).await.unwrap();
            assert_eq!(entries[0].url.as_str(), "https://t.bilibili.com/300");
        }
        let query = http.last(SPACE).url.query().unwrap().to_string();
        assert!(
            query.starts_with("features=itemOpusStyle&host_mid=2&wts="),
            "{query}"
        );
        assert!(query.contains("&w_rid="), "{query}");
        let paths: Vec<String> = http.urls().iter().map(|u| u.path().to_string()).collect();
        assert_eq!(paths.iter().filter(|p| p.ends_with("/nav")).count(), 1);
    }

    #[tokio::test]
    async fn risk_check_retries_once_with_fresh_keys() {
        let http = Arc::new(base().json(SPACE, json!({ "code": -352, "message": "风控校验失败" })));
        let ext = extractor(&http);
        let req = request(
            "bilibili",
            "https://space.bilibili.com/2/video",
            OptionValues::new(),
            None,
        );
        let err = ext.feed(&http.ctx(), &req).await.unwrap_err();
        assert!(
            matches!(&err, ExtractError::Failed(m) if m.contains("风控")),
            "{err:?}"
        );
        let paths: Vec<String> = http.urls().iter().map(|u| u.path().to_string()).collect();
        let count = |suffix: &str| paths.iter().filter(|p| p.ends_with(suffix)).count();
        assert_eq!((count("/spi"), count("/nav"), count("/space")), (2, 2, 2));
    }

    #[tokio::test]
    async fn bangumi_searches_sections_and_rejects_missing_ep_id() {
        let http = Arc::new(base().json(
            "api.bilibili.com/pgc/view/web/season",
            json!({
                "code": 0,
                "result": {
                    "episodes": [{ "id": 100, "bvid": "BV1xx411c7mD" }],
                    "section": [{ "episodes": [{ "id": 200, "bvid": "BV1yy411c7mD" }] }]
                }
            }),
        )
        .json(
            "api.bilibili.com/x/web-interface/view",
            json!({ "code": 0, "data": {
                "bvid": "BV1yy411c7mD", "cid": 9, "title": "特典",
                "owner": { "mid": 2, "name": "up" }
            } }),
        )
        .json(
            "api.bilibili.com/x/player/playurl",
            json!({ "code": 0, "data": { "durl": [{ "url": "https://upos.example/s.mp4" }] } }),
        ));
        let ext = extractor(&http);
        let found = ext
            .extract(
                &http.ctx(),
                &request(
                    "bilibili",
                    "https://www.bilibili.com/bangumi/play/ep200",
                    OptionValues::new(),
                    None,
                ),
            )
            .await
            .unwrap();
        assert_eq!(found.title.as_deref(), Some("特典"));

        let missing = ext
            .extract(
                &http.ctx(),
                &request(
                    "bilibili",
                    "https://www.bilibili.com/bangumi/play/ep999",
                    OptionValues::new(),
                    None,
                ),
            )
            .await
            .unwrap_err();
        assert!(matches!(missing, ExtractError::Failed(m) if m.contains("未找到指定番剧分集")));
    }

    #[tokio::test]
    async fn dynamic_with_embedded_video_and_cover_extracts_nested_video() {
        let http = Arc::new(
            base()
                .json(
                    "api.bilibili.com/x/polymer/web-dynamic/v1/detail",
                    json!({
                        "code": 0,
                        "data": {
                            "item": {
                                "id_str": "555",
                                "type": "DYNAMIC_TYPE_FORWARD",
                                "modules": {
                                    "module_author": { "name": "转发者", "mid": 1 },
                                    "module_dynamic": { "desc": { "text": "转发评论" } }
                                },
                                "orig": {
                                    "id_str": "444",
                                    "modules": {
                                        "module_author": { "name": "原作者", "mid": 2 },
                                        "module_dynamic": {
                                            "desc": { "text": "正文" },
                                            "major": {
                                                "archive": {
                                                    "bvid": "BV1xx411c7mD",
                                                    "cover": "https://i0.hdslb.com/cover.jpg",
                                                    "title": "视频标题"
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }),
                )
                .json(
                    "api.bilibili.com/x/web-interface/view",
                    json!({ "code": 0, "data": {
                        "bvid": "BV1xx411c7mD", "cid": 5, "title": "视频标题",
                        "owner": { "mid": 2, "name": "原作者" }
                    } }),
                )
                .json(
                    "api.bilibili.com/x/player/playurl",
                    json!({ "code": 0, "data": { "durl": [{ "url": "https://upos.example/v.mp4" }] } }),
                ),
        );
        let ext = extractor(&http);
        let req = request(
            "bilibili",
            "https://www.bilibili.com/opus/555",
            OptionValues::new(),
            None,
        );
        let extracted = ext.extract(&http.ctx(), &req).await.unwrap();
        assert_eq!(extracted.items.len(), 1);
        assert_eq!(
            extracted.items[0].kind,
            feedbot_core::extract::MediaKind::Video
        );
        assert!(
            extracted
                .description
                .as_deref()
                .is_some_and(|d| d.contains("转发评论") && d.contains("转发自 原作者"))
        );
    }

    #[tokio::test]
    async fn dynamic_live_rcmd_extracts_room_and_falls_back_to_card_cover() {
        let live_content = json!({
            "type": 1,
            "live_play_info": {
                "room_id": 654321,
                "title": "直播间标题",
                "cover": "https://i0.hdslb.com/bfs/live/card.jpg"
            }
        })
        .to_string();
        let detail_body = json!({
            "code": 0,
            "data": {
                "item": {
                    "id_str": "888",
                    "type": "DYNAMIC_TYPE_LIVE_RCMD",
                    "modules": {
                        "module_author": { "name": "主播", "mid": 3 },
                        "module_stat": { "like": { "count": 0 } },
                        "module_dynamic": {
                            "major": {
                                "type": "MAJOR_TYPE_LIVE_RCMD",
                                "live_rcmd": { "content": live_content }
                            }
                        }
                    }
                }
            }
        });

        let http_ok = Arc::new(
            base()
                .json(
                    "api.bilibili.com/x/polymer/web-dynamic/v1/detail",
                    detail_body.clone(),
                )
                .json(
                    "api.live.bilibili.com/xlive/web-room/v1/index/getInfoByRoom",
                    json!({
                        "code": 0,
                        "data": {
                            "room_info": {
                                "uid": 3,
                                "title": "实时直播标题",
                                "description": "直播简介",
                                "online": 500,
                                "cover": "https://i0.hdslb.com/bfs/live/room.jpg"
                            },
                            "anchor_info": { "base_info": { "uname": "主播" } }
                        }
                    }),
                ),
        );
        let ext_ok = extractor(&http_ok);
        let req = request(
            "bilibili",
            "https://t.bilibili.com/888",
            OptionValues::new(),
            None,
        );
        let extracted = ext_ok.extract(&http_ok.ctx(), &req).await.unwrap();
        assert_eq!(
            extracted.canonical_url.as_str(),
            "https://live.bilibili.com/654321"
        );
        assert_eq!(extracted.title.as_deref(), Some("直播间标题"));
        assert_eq!(extracted.description.as_deref(), Some("直播简介"));
        assert_eq!(extracted.engagement.as_ref().unwrap().views, Some(500));
        assert_eq!(extracted.items.len(), 1);
        assert_eq!(extracted.items[0].id, "live_654321");

        // When live room API fails, dynamic card cover & title still survive.
        let http_fallback = Arc::new(
            base()
                .json(
                    "api.bilibili.com/x/polymer/web-dynamic/v1/detail",
                    detail_body,
                )
                .status(
                    "api.live.bilibili.com/xlive/web-room/v1/index/getInfoByRoom",
                    500,
                    "",
                ),
        );
        let ext_fb = extractor(&http_fallback);
        let fallback = ext_fb.extract(&http_fallback.ctx(), &req).await.unwrap();
        assert_eq!(fallback.title.as_deref(), Some("直播间标题"));
        assert_eq!(fallback.items.len(), 1);
        assert_eq!(fallback.items[0].id, "live_888");
    }

    #[tokio::test]
    async fn forwarded_live_rcmd_preserves_forward_text_and_extracts_live_cover() {
        let live_content = json!({
            "type": 1,
            "live_play_info": {
                "room_id": 654321,
                "title": "开播标题",
                "cover": "https://i0.hdslb.com/bfs/live/card.jpg"
            }
        })
        .to_string();
        let http = Arc::new(
            base()
                .json(
                    "api.bilibili.com/x/polymer/web-dynamic/v1/detail",
                    json!({
                        "code": 0,
                        "data": {
                            "item": {
                                "id_str": "889",
                                "type": "DYNAMIC_TYPE_FORWARD",
                                "modules": {
                                    "module_author": { "name": "转发者", "mid": 1 },
                                    "module_dynamic": { "desc": { "text": "快来围观" } }
                                },
                                "orig": {
                                    "id_str": "888",
                                    "type": "DYNAMIC_TYPE_LIVE_RCMD",
                                    "modules": {
                                        "module_author": { "name": "主播", "mid": 3 },
                                        "module_dynamic": {
                                            "major": {
                                                "type": "MAJOR_TYPE_LIVE_RCMD",
                                                "live_rcmd": { "content": live_content }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }),
                )
                .json(
                    "api.live.bilibili.com/xlive/web-room/v1/index/getInfoByRoom",
                    json!({
                        "code": 0,
                        "data": {
                            "room_info": {
                                "uid": 3,
                                "title": "开播标题",
                                "cover": "https://i0.hdslb.com/bfs/live/room.jpg"
                            },
                            "anchor_info": { "base_info": { "uname": "主播" } }
                        }
                    }),
                ),
        );
        let ext = extractor(&http);
        let req = request(
            "bilibili",
            "https://t.bilibili.com/889",
            OptionValues::new(),
            None,
        );
        let extracted = ext.extract(&http.ctx(), &req).await.unwrap();
        assert_eq!(
            extracted.canonical_url.as_str(),
            "https://www.bilibili.com/opus/889"
        );
        assert_eq!(extracted.title.as_deref(), Some("开播标题"));
        assert!(
            extracted
                .description
                .as_deref()
                .is_some_and(|d| d.contains("快来围观"))
        );
        assert_eq!(extracted.items.len(), 1);
        assert_eq!(extracted.items[0].id, "live_654321");
    }

    #[tokio::test]
    async fn multi_part_video_url_param_range_audio_and_part_cap() {
        let pages: Vec<serde_json::Value> = (1..=12)
            .map(|n| json!({ "cid": 100 + n, "page": n, "part": format!("第{n}讲") }))
            .collect();
        let http = Arc::new(
            base()
                .json(
                    "api.bilibili.com/x/web-interface/view",
                    json!({
                        "code": 0,
                        "data": {
                            "bvid": "BV1xx411c7mD",
                            "cid": 101,
                            "title": "Rust 教程",
                            "pic": "https://i0.hdslb.com/cover.jpg",
                            "owner": { "mid": 2, "name": "UP主" },
                            "pages": pages
                        }
                    }),
                )
                .json(
                    "api.bilibili.com/x/player/playurl",
                    json!({
                        "code": 0,
                        "data": {
                            "dash": {
                                "video": [{ "baseUrl": "https://upos.example/v.m4s", "height": 720, "codecid": 7 }],
                                "audio": [
                                    { "baseUrl": "https://upos.example/a_low.m4s", "bandwidth": 64_000 },
                                    { "baseUrl": "https://upos.example/a_hi.m4s", "bandwidth": 192_000 }
                                ]
                            }
                        }
                    }),
                ),
        );
        let ext = extractor(&http);

        // `?p=3` selects part 3 with isolated canonical URL and part title.
        let p3 = ext
            .extract(
                &http.ctx(),
                &request(
                    "bilibili",
                    "https://www.bilibili.com/video/BV1xx411c7mD?p=3",
                    ext.resolve_options(&OptionValues::new(), &[]).unwrap(),
                    None,
                ),
            )
            .await
            .unwrap();
        assert_eq!(
            p3.canonical_url.as_str(),
            "https://www.bilibili.com/video/BV1xx411c7mD?p=3"
        );
        assert_eq!(p3.title.as_deref(), Some("Rust 教程 (P3 第3讲)"));
        assert_eq!(p3.items.len(), 1);
        assert_eq!(p3.items[0].id, "BV1xx411c7mD_p3");
        assert!(
            http.last("api.bilibili.com/x/player/playurl")
                .url
                .query()
                .unwrap()
                .contains("cid=103")
        );

        // `+p:2-3` overrides `?p=` and extracts 2 parts.
        let range = ext
            .extract(
                &http.ctx(),
                &request(
                    "bilibili",
                    "https://www.bilibili.com/video/BV1xx411c7mD?p=1",
                    ext.resolve_options(&OptionValues::new(), &["+p:2-3".into()])
                        .unwrap(),
                    None,
                ),
            )
            .await
            .unwrap();
        assert_eq!(range.title.as_deref(), Some("Rust 教程 (P2-P3)"));
        assert_eq!(range.items.len(), 2);

        // `+a` extracts highest-bitrate DASH audio track as `.m4a` with `原曲` label.
        let audio = ext
            .extract(
                &http.ctx(),
                &request(
                    "bilibili",
                    "https://www.bilibili.com/video/BV1xx411c7mD?p=2",
                    ext.resolve_options(&OptionValues::new(), &["+a".into()])
                        .unwrap(),
                    None,
                ),
            )
            .await
            .unwrap();
        assert_eq!(audio.origin_label, Some("原曲"));
        assert_eq!(audio.items[0].kind, feedbot_core::extract::MediaKind::Audio);
        assert_eq!(
            audio.items[0].filename.as_deref(),
            Some("Rust 教程 (P2 第2讲).m4a")
        );
        let MediaSource::Streams {
            stream,
            audio: None,
            ..
        } = &audio.items[0].source
        else {
            panic!("{:?}", audio.items[0].source);
        };
        assert_eq!(stream.urls[0].as_str(), "https://upos.example/a_hi.m4s");

        // `+p:1-11` exceeds the 10-part cap.
        let over_cap = ext
            .extract(
                &http.ctx(),
                &request(
                    "bilibili",
                    "https://www.bilibili.com/video/BV1xx411c7mD",
                    ext.resolve_options(&OptionValues::new(), &["+p:1-11".into()])
                        .unwrap(),
                    None,
                ),
            )
            .await
            .unwrap_err();
        assert!(matches!(over_cap, ExtractError::Failed(m) if m.contains("最多提取 10 个")));
    }

    #[tokio::test]
    async fn dynamic_photo_page_selection_filters_images() {
        let http = Arc::new(base().json(
            "api.bilibili.com/x/polymer/web-dynamic/v1/detail",
            json!({
                "code": 0,
                "data": {
                    "item": {
                        "id_str": "700",
                        "modules": {
                            "module_author": { "name": "画师", "mid": 9 },
                            "module_dynamic": {
                                "desc": { "text": "九宫格" },
                                "major": {
                                    "draw": {
                                        "items": [
                                            { "src": "https://i0.hdslb.com/1.jpg" },
                                            { "src": "https://i0.hdslb.com/2.jpg" },
                                            { "src": "https://i0.hdslb.com/3.jpg" }
                                        ]
                                    }
                                }
                            }
                        }
                    }
                }
            }),
        ));
        let ext = extractor(&http);
        let opts = ext
            .resolve_options(&OptionValues::new(), &["+p:2".into()])
            .unwrap();
        let extracted = ext
            .extract(
                &http.ctx(),
                &request("bilibili", "https://t.bilibili.com/700", opts, None),
            )
            .await
            .unwrap();
        assert_eq!(extracted.items.len(), 1);
        assert_eq!(extracted.items[0].id, "700_1");
    }
}
