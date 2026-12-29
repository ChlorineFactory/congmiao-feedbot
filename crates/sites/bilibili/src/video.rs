//! Videos and bangumi episodes: view metadata and play streams.

use super::api::media_headers;
use super::links::parse_https_url;
use super::{BilibiliCdn, BilibiliExtractor};
use feedbot_core::extract::{
    DownloadSource, Engagement, ExtractCtx, ExtractError, Extracted, MediaItem, MediaKind,
    MediaSource,
};
use feedbot_core::options::OptionValue;
use http::{HeaderMap, HeaderValue, header};
use serde_json::Value;
use url::Url;

use feedbot_site_common::{json_str, json_u64, media_filename_stem, select_pages};

const MAX_VIDEO_PARTS: usize = 10;

#[derive(Debug, Clone)]
struct VideoPage {
    page_num: usize,
    cid: String,
    part: String,
}

fn pages_from_view(data: &Value) -> Result<Vec<VideoPage>, ExtractError> {
    if let Some(arr) = data
        .get("pages")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        let mut out = Vec::with_capacity(arr.len());
        for (idx, p) in arr.iter().enumerate() {
            let Some(cid) = json_u64(p, "/cid") else {
                continue;
            };
            let page_num = json_u64(p, "/page")
                .and_then(|n| usize::try_from(n).ok())
                .filter(|&n| n >= 1)
                .unwrap_or(idx + 1);
            let part = json_str(p, "/part").unwrap_or("").trim().to_string();
            out.push(VideoPage {
                page_num,
                cid: cid.to_string(),
                part,
            });
        }
        if !out.is_empty() {
            return Ok(out);
        }
    }
    let cid = json_u64(data, "/cid")
        .ok_or_else(|| ExtractError::Failed("视频详情缺少 cid".into()))?
        .to_string();
    Ok(vec![VideoPage {
        page_num: 1,
        cid,
        part: String::new(),
    }])
}

fn format_part_title(main_title: Option<&str>, page_num: usize, part: &str) -> Option<String> {
    let has_distinct_part = !part.is_empty() && Some(part) != main_title;
    match (main_title, has_distinct_part) {
        (Some(main), true) => Some(format!("{main} (P{page_num} {part})")),
        (Some(main), false) => Some(format!("{main} (P{page_num})")),
        (None, true) => Some(format!("P{page_num} {part}")),
        (None, false) => Some(format!("P{page_num}")),
    }
}

pub(super) async fn extracted_from_view(
    this: &BilibiliExtractor,
    ctx: &ExtractCtx,
    data: Value,
    url_page: Option<usize>,
    cookie: Option<&str>,
    options: &feedbot_core::options::OptionValues,
) -> Result<Extracted, ExtractError> {
    let bvid = json_str(&data, "/bvid")
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ExtractError::Failed("视频详情缺少 bvid".into()))?
        .to_string();
    let all_pages = pages_from_view(&data)?;
    let total_pages = all_pages.len();
    let selected = match options.get("p") {
        Some(OptionValue::IntRange { start, end }) => {
            let pages = select_pages(all_pages, Some((*start, *end)));
            if pages.is_empty() {
                return Err(ExtractError::Failed("没有符合条件的视频分 P".into()));
            }
            if pages.len() > MAX_VIDEO_PARTS {
                return Err(ExtractError::Failed(format!(
                    "多 P 视频单次最多提取 {MAX_VIDEO_PARTS} 个分集，请用 +p:起-止 缩小范围"
                )));
            }
            pages
        }
        _ => {
            if let Some(want) = url_page {
                let page = all_pages
                    .into_iter()
                    .find(|p| p.page_num == want)
                    .ok_or_else(|| {
                        ExtractError::Failed(format!("视频共 {total_pages} P，不存在第 {want} P"))
                    })?;
                vec![page]
            } else {
                vec![
                    all_pages
                        .into_iter()
                        .next()
                        .ok_or_else(|| ExtractError::Failed("视频详情缺少 cid".into()))?,
                ]
            }
        }
    };

    let audio_only = options.flag("a");
    let height = quality_height(options);
    let qn = qn_for(height);
    let main_title = json_str(&data, "/title")
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if total_pages == 1 && selected.len() == 1 && !audio_only {
        let play = this
            .api_json(
                ctx,
                &this.api_base,
                "/x/player/playurl",
                &[
                    ("bvid".into(), bvid.clone()),
                    ("cid".into(), selected[0].cid.clone()),
                    ("qn".into(), qn.into()),
                    ("fnval".into(), "4048".into()),
                    ("fourk".into(), "1".into()),
                ],
                cookie,
            )
            .await?;
        return video_from_view_play(
            &bvid,
            &data,
            play.get("data").unwrap_or(&Value::Null),
            height,
            this.max_upload_bytes(),
            cookie,
            this.cdn,
        );
    }

    let cover = json_str(&data, "/pic").and_then(parse_https_url);
    let max_bytes = this.max_upload_bytes();
    let mut items = Vec::with_capacity(selected.len());
    for page in &selected {
        let play = this
            .api_json(
                ctx,
                &this.api_base,
                "/x/player/playurl",
                &[
                    ("bvid".into(), bvid.clone()),
                    ("cid".into(), page.cid.clone()),
                    ("qn".into(), qn.into()),
                    ("fnval".into(), "4048".into()),
                    ("fourk".into(), "1".into()),
                ],
                cookie,
            )
            .await?;
        let play_data = play.get("data").unwrap_or(&Value::Null);
        let mut headers = media_headers(cookie)?;
        headers.insert(header::RANGE, HeaderValue::from_static("bytes=0-"));
        let item_id = if total_pages > 1 {
            format!("{bvid}_p{}", page.page_num)
        } else {
            bvid.clone()
        };
        if audio_only {
            let source = audio_play_source(play_data, this.cdn, headers)
                .ok_or_else(|| ExtractError::Failed("没有可用的音频地址".into()))?;
            let label = if total_pages > 1 {
                format_part_title(main_title, page.page_num, &page.part)
            } else {
                main_title.map(str::to_string)
            };
            let stem = media_filename_stem(label.as_deref().unwrap_or_default());
            let filename = if stem.is_empty() {
                format!("bilibili-{item_id}.m4a")
            } else {
                format!("{stem}.m4a")
            };
            items.push(MediaItem {
                id: item_id,
                kind: MediaKind::Audio,
                source,
                filename: Some(filename),
                cover: cover.clone(),
            });
        } else {
            let source = play_source(play_data, height, max_bytes, this.cdn, headers)
                .ok_or_else(|| ExtractError::Failed("没有可用的视频地址".into()))?;
            let filename = if total_pages > 1 {
                format!("bilibili-{bvid}-p{}.mp4", page.page_num)
            } else {
                format!("bilibili-{bvid}.mp4")
            };
            items.push(MediaItem {
                id: item_id,
                kind: MediaKind::Video,
                source,
                filename: Some(filename),
                cover: cover.clone(),
            });
        }
    }

    let title = if total_pages > 1 {
        if selected.len() == 1 {
            format_part_title(main_title, selected[0].page_num, &selected[0].part)
        } else {
            let first = selected.first().map(|p| p.page_num).unwrap_or(1);
            let last = selected.last().map(|p| p.page_num).unwrap_or(first);
            Some(match main_title {
                Some(main) => format!("{main} (P{first}-P{last})"),
                None => format!("P{first}-P{last}"),
            })
        }
    } else {
        main_title.map(str::to_string)
    };

    let canonical_raw = if total_pages > 1 && selected.len() == 1 {
        format!(
            "https://www.bilibili.com/video/{bvid}?p={}",
            selected[0].page_num
        )
    } else {
        format!("https://www.bilibili.com/video/{bvid}")
    };
    let owner_mid = json_u64(&data, "/owner/mid");
    Ok(Extracted {
        extractor_id: "bilibili".into(),
        canonical_url: Url::parse(&canonical_raw)
            .map_err(|e| ExtractError::Failed(e.to_string()))?,
        title,
        author: json_str(&data, "/owner/name").map(str::to_string),
        author_url: owner_mid
            .and_then(|n| Url::parse(&format!("https://space.bilibili.com/{n}")).ok()),
        description: json_str(&data, "/desc")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        tags: Vec::new(),
        nsfw: false,
        ai: false,
        is_live: false,
        origin_label: audio_only.then_some("原曲"),
        engagement: Engagement::packed(
            json_u64(&data, "/stat/view"),
            json_u64(&data, "/stat/like"),
            json_u64(&data, "/stat/share"),
            json_u64(&data, "/stat/reply"),
        ),
        items,
    })
}

pub(super) fn quality_height(options: &feedbot_core::options::OptionValues) -> u32 {
    match options.get("q") {
        Some(OptionValue::Enum(q)) => q.parse().unwrap_or(720),
        _ => 720,
    }
}

pub(super) fn qn_for(height: u32) -> &'static str {
    match height {
        1080.. => "80",
        720..=1079 => "64",
        480..=719 => "32",
        _ => "16",
    }
}

pub(crate) fn video_from_view_play(
    bvid: &str,
    data: &Value,
    play: &Value,
    target_height: u32,
    max_bytes: Option<u64>,
    cookie: Option<&str>,
    cdn: BilibiliCdn,
) -> Result<Extracted, ExtractError> {
    let mut headers = media_headers(cookie)?;
    headers.insert(header::RANGE, HeaderValue::from_static("bytes=0-"));
    let source = play_source(play, target_height, max_bytes, cdn, headers)
        .ok_or_else(|| ExtractError::Failed("没有可用的视频地址".into()))?;
    let cover = json_str(data, "/pic").and_then(parse_https_url);
    let owner_mid = json_u64(data, "/owner/mid");
    Ok(Extracted {
        extractor_id: "bilibili".into(),
        canonical_url: Url::parse(&format!("https://www.bilibili.com/video/{bvid}"))
            .map_err(|e| ExtractError::Failed(e.to_string()))?,
        title: json_str(data, "/title").map(str::to_string),
        author: json_str(data, "/owner/name").map(str::to_string),
        author_url: owner_mid
            .and_then(|n| Url::parse(&format!("https://space.bilibili.com/{n}")).ok()),
        description: json_str(data, "/desc")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        tags: Vec::new(),
        nsfw: false,
        ai: false,
        is_live: false,
        origin_label: None,
        engagement: Engagement::packed(
            json_u64(data, "/stat/view"),
            json_u64(data, "/stat/like"),
            json_u64(data, "/stat/share"),
            json_u64(data, "/stat/reply"),
        ),
        items: vec![MediaItem {
            id: bvid.into(),
            kind: MediaKind::Video,
            source,
            filename: Some(format!("bilibili-{bvid}.mp4")),
            cover,
        }],
    })
}

/// `max_bytes`: prefer the best stream whose estimated size (bandwidth ×
/// duration) fits, so the result needs no transcoding before upload.
pub(super) fn play_source(
    play: &Value,
    target_height: u32,
    max_bytes: Option<u64>,
    cdn: BilibiliCdn,
    headers: HeaderMap,
) -> Option<MediaSource> {
    if let Some(stream) = play
        .pointer("/durl/0")
        .and_then(|stream| stream_urls(stream, &["url"], cdn))
    {
        return Some(MediaSource::Streams {
            stream,
            audio: None,
            headers,
        });
    }
    let videos = play.pointer("/dash/video").and_then(Value::as_array)?;
    let (audio, audio_bandwidth) = play
        .pointer("/dash/audio")
        .and_then(Value::as_array)
        .and_then(|tracks| {
            tracks.iter().find_map(|entry| {
                let urls = stream_urls(entry, &["baseUrl", "base_url"], cdn)?;
                let bw = json_u64(entry, "/bandwidth").unwrap_or(0);
                Some((urls, bw))
            })
        })
        .map(|(urls, bw)| (Some(urls), bw))
        .unwrap_or((None, 0));
    let duration = json_u64(play, "/dash/duration")
        .or_else(|| json_u64(play, "/timelength").map(|ms| ms / 1000));
    let fits = |stream: &Value| match (max_bytes, duration, json_u64(stream, "/bandwidth")) {
        // 10 % headroom for container overhead and bitrate peaks.
        (Some(max), Some(secs), Some(bandwidth)) => {
            bandwidth
                .saturating_add(audio_bandwidth)
                .saturating_mul(secs)
                / 8
                <= max / 10 * 9
        }
        _ => false,
    };
    let usable: Vec<&Value> = videos
        .iter()
        .filter(|s| stream_urls(s, &["baseUrl", "base_url"], cdn).is_some())
        .collect();
    let selected = pick_video_stream(&usable, target_height, fits)?;
    let stream = stream_urls(selected, &["baseUrl", "base_url"], cdn)?;
    Some(MediaSource::Streams {
        stream,
        audio,
        headers,
    })
}

pub(super) fn audio_play_source(
    play: &Value,
    cdn: BilibiliCdn,
    headers: HeaderMap,
) -> Option<MediaSource> {
    if let Some((stream, _)) = play
        .pointer("/dash/audio")
        .and_then(Value::as_array)
        .and_then(|tracks| {
            tracks
                .iter()
                .filter_map(|entry| {
                    let urls = stream_urls(entry, &["baseUrl", "base_url"], cdn)?;
                    let bw = json_u64(entry, "/bandwidth").unwrap_or(0);
                    Some((urls, bw))
                })
                .max_by_key(|(_, bw)| *bw)
        })
    {
        return Some(MediaSource::Streams {
            stream,
            audio: None,
            headers,
        });
    }
    play.pointer("/durl/0")
        .and_then(|stream| stream_urls(stream, &["url"], cdn))
        .map(|stream| MediaSource::Streams {
            stream,
            audio: None,
            headers,
        })
}

fn stream_urls(
    stream: &Value,
    primary_fields: &[&str],
    cdn: BilibiliCdn,
) -> Option<DownloadSource> {
    let primary = primary_fields.iter().find_map(|&field| {
        stream
            .get(field)
            .and_then(Value::as_str)
            .and_then(parse_https_url)
    });
    let backups = ["backupUrl", "backup_url"]
        .into_iter()
        .filter_map(|field| stream.get(field).and_then(Value::as_array))
        .flatten()
        .filter_map(|value| value.as_str().and_then(parse_https_url));
    cdn.order(primary, backups)
}

/// Highest AVC stream within `target` height that `fits` the upload limit,
/// otherwise the highest AVC within `target` (transcoded later if too large),
/// falling back to non-AVC only when no AVC stream is available within `target`.
pub(super) fn pick_video_stream<'a>(
    streams: &[&'a Value],
    target: u32,
    fits: impl Fn(&Value) -> bool,
) -> Option<&'a Value> {
    let target = u64::from(target);
    let within = |s: &&&Value| json_u64(s, "/height").unwrap_or(u64::MAX) <= target;
    let avc = |s: &&&Value| {
        json_u64(s, "/codecid") == Some(7)
            || json_str(s, "/codecs").is_some_and(|c| c.starts_with("avc"))
    };
    let rank = |s: &&&Value| {
        (
            json_u64(s, "/height").unwrap_or_default(),
            json_u64(s, "/bandwidth").unwrap_or_default(),
        )
    };
    let min_rank = |s: &&&Value| {
        (
            json_u64(s, "/height").unwrap_or(u64::MAX),
            json_u64(s, "/bandwidth").unwrap_or(u64::MAX),
        )
    };
    streams
        .iter()
        .copied()
        .filter(|s| within(&s) && avc(&s) && fits(s))
        .max_by_key(|s| rank(&s))
        .or_else(|| {
            streams
                .iter()
                .copied()
                .filter(|s| within(&s) && avc(&s))
                .max_by_key(|s| rank(&s))
        })
        .or_else(|| {
            streams
                .iter()
                .copied()
                .filter(|s| within(&s) && fits(s))
                .max_by_key(|s| rank(&s))
        })
        .or_else(|| {
            streams
                .iter()
                .copied()
                .filter(|s| within(&s))
                .max_by_key(|s| rank(&s))
        })
        .or_else(|| {
            streams
                .iter()
                .copied()
                .filter(|s| avc(&s))
                .min_by_key(|s| min_rank(&s))
        })
        .or_else(|| streams.iter().copied().min_by_key(|s| min_rank(&s)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn dash_prefers_avc_and_higher_bandwidth_on_tie_and_skips_invalid_audio() {
        let avc_preferred = json!({
            "dash": {
                "duration": 100,
                "video": [
                    { "baseUrl": "https://upos.example/1080_avc_big.m4s", "height": 1080, "codecid": 7, "bandwidth": 8_000_000 },
                    { "baseUrl": "https://upos.example/1080_av1_fit.m4s", "height": 1080, "codecid": 13, "bandwidth": 2_000_000 }
                ],
                "audio": [
                    { "baseUrl": "invalid" },
                    { "baseUrl": "https://upos.example/audio.m4s", "bandwidth": 128_000 }
                ]
            }
        });
        let Some(MediaSource::Streams {
            stream,
            audio: Some(audio),
            ..
        }) = play_source(
            &avc_preferred,
            1080,
            Some(50_000_000),
            BilibiliCdn::BaseUrl,
            HeaderMap::new(),
        )
        else {
            panic!("expected streams");
        };
        assert_eq!(
            stream.urls[0].as_str(),
            "https://upos.example/1080_avc_big.m4s"
        );
        assert_eq!(audio.urls[0].as_str(), "https://upos.example/audio.m4s");

        let tied = json!({
            "dash": {
                "duration": 100,
                "video": [
                    { "baseUrl": "https://upos.example/720_a.m4s", "height": 720, "codecid": 7, "bandwidth": 1_000_000 },
                    { "baseUrl": "https://upos.example/720_b.m4s", "height": 720, "codecid": 7, "bandwidth": 2_000_000 },
                    { "baseUrl": "https://upos.example/720_c.m4s", "height": 720, "codecid": 7, "bandwidth": 1_500_000 }
                ],
                "audio": [{ "baseUrl": "https://upos.example/audio.m4s", "bandwidth": 128_000 }]
            }
        });
        let Some(MediaSource::Streams { stream, .. }) =
            play_source(&tied, 720, None, BilibiliCdn::BaseUrl, HeaderMap::new())
        else {
            panic!("expected 720p stream");
        };
        assert_eq!(stream.urls[0].as_str(), "https://upos.example/720_b.m4s");
    }
}
