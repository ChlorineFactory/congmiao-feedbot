//! Turning extracted media items into local files ready for upload.

use super::media_failure_kind;
use crate::app::{App, MediaTools};
use feedbot_core::extract::{MediaItem, MediaKind, MediaSource};
use feedbot_core::{
    MediaError, MediaInfo, MediaProcessor, PhotoEncoding, PhotoFormat, PhotoInfo, TranscodeSpec,
    YtdlpSpec,
};
use http::HeaderMap;
use std::path::{Path, PathBuf};
use tokio::task::JoinSet;
use tracing::{Instrument, debug, warn};

const TELEGRAM_PHOTO_MAX_BYTES: u64 = 10_000_000;
const TELEGRAM_PHOTO_MAX_EDGE_SUM: u64 = 10_000;
const TELEGRAM_PHOTO_MAX_ASPECT: u64 = 20;
const TELEGRAM_THUMB_MAX_BYTES: u64 = 200_000;
const TELEGRAM_THUMB_MAX_EDGE: u32 = 320;

pub(super) fn telegram_photo_max_bytes(tools: &MediaTools) -> u64 {
    TELEGRAM_PHOTO_MAX_BYTES
        .min(tools.max_photo_bytes)
        .min(tools.max_upload_bytes())
}

pub(super) async fn prepare_all(
    app: &App,
    items: Vec<MediaItem>,
    dir: &Path,
    force_document: bool,
) -> anyhow::Result<(Vec<PreparedMedia>, Vec<String>)> {
    let total = items.len();
    let mut set = JoinSet::new();
    for (idx, item) in items.into_iter().enumerate() {
        let tools = app.pipeline.media.clone();
        let dir = dir.to_path_buf();
        set.spawn(
            async move {
                let _permit = tools.limit.clone().acquire_owned().await?;
                let outcome = prepare_one(idx, item, &tools, &dir, force_document).await;
                anyhow::Ok((idx, outcome))
            }
            .in_current_span(),
        );
    }

    let mut prepared = Vec::new();
    let mut skipped = Vec::new();
    let mut first_error: Option<(usize, MediaError)> = None;
    while let Some(joined) = set.join_next().await {
        let (idx, outcome) = joined.map_err(|e| anyhow::anyhow!("download task: {e}"))??;
        match outcome {
            Ok(PrepareOutcome::Ready(item)) => prepared.push(item),
            Ok(PrepareOutcome::Skip(reason)) => skipped.push((idx, reason)),
            Err(e) => {
                warn!(
                    item_index = idx + 1,
                    cause = media_failure_kind(&e),
                    "media item preparation failed"
                );
                skipped.push((idx, format!("第 {} 项失败：{e}", idx + 1)));
                if first_error.as_ref().is_none_or(|(i, _)| idx < *i) {
                    first_error = Some((idx, e));
                }
            }
        }
    }
    // If nothing could be prepared, surface the error so the job is retried
    // (download errors) or reported, instead of sending an empty result.
    if prepared.is_empty()
        && total > 0
        && let Some((_, e)) = first_error
    {
        return Err(e.into());
    }
    prepared.sort_by_key(|p| p.idx);
    skipped.sort_by_key(|(idx, _)| *idx);
    Ok((prepared, skipped.into_iter().map(|(_, r)| r).collect()))
}

enum PrepareOutcome {
    Ready(PreparedMedia),
    Skip(String),
}

pub(super) struct PreparedMedia {
    pub(super) idx: usize,
    pub(super) kind: MediaKind,
    pub(super) path: PathBuf,
    pub(super) filename: Option<String>,
    pub(super) cacheable: bool,
    pub(super) probe: Option<MediaInfo>,
    pub(super) cover: Option<PathBuf>,
    pub(super) thumbnail: Option<PathBuf>,
}

async fn prepare_one(
    idx: usize,
    item: MediaItem,
    tools: &MediaTools,
    dir: &Path,
    force_document: bool,
) -> Result<PrepareOutcome, MediaError> {
    let MediaTools {
        downloader,
        processor: media,
        ytdlp,
        ..
    } = tools;
    let max_upload_bytes = tools.max_upload_bytes();
    let item_index = idx + 1;
    let mut thumb_url = item.cover.clone();
    let cover_headers = source_public_headers(&item.source);
    let (mut path, mut filename, mut kind) = match item.source {
        MediaSource::Direct { url, headers } => {
            debug!(item_index, kind = ?item.kind, "downloading media file");
            let path = dir.join(safe_name(item.filename.as_deref(), idx));
            downloader.to_file(&url, &headers, &path).await?;
            (path, item.filename, item.kind)
        }
        MediaSource::Streams {
            stream,
            audio,
            headers,
        } => {
            debug!(
                item_index,
                kind = ?item.kind,
                separate_audio = audio.is_some(),
                "downloading media streams"
            );
            if let Some(audio) = audio {
                let vpath = dir.join(format!("{idx}_v.bin"));
                let apath = dir.join(format!("{idx}_a.bin"));
                let out = dir.join(format!("{idx}_out.mp4"));
                tokio::try_join!(
                    downloader.to_file_with_fallback(&stream, &headers, &vpath),
                    downloader.to_file_with_fallback(&audio, &headers, &apath),
                )?;
                debug!(item_index, "remuxing downloaded streams");
                media.remux(&[vpath, apath], &out).await?;
                (out, Some("video.mp4".into()), MediaKind::Video)
            } else {
                let path = dir.join(safe_name(item.filename.as_deref(), idx));
                downloader
                    .to_file_with_fallback(&stream, &headers, &path)
                    .await?;
                (path, item.filename, item.kind)
            }
        }
        MediaSource::UgoiraZip {
            zip,
            headers,
            frames,
        } => {
            debug!(
                item_index,
                frames = frames.len(),
                "downloading ugoira archive"
            );
            let zip_path = dir.join(format!("{idx}_ugoira.zip"));
            let work = dir.join(format!("{idx}_ugoira"));
            tokio::fs::create_dir_all(&work)
                .await
                .map_err(|e| MediaError::Io(e.to_string()))?;
            let out = dir.join(format!("{idx}_ugoira.mp4"));
            downloader.to_file(&zip, &headers, &zip_path).await?;
            debug!(item_index, "encoding ugoira animation");
            media.ugoira_to_mp4(&zip_path, &frames, &work, &out).await?;
            (out, Some("ugoira.mp4".into()), MediaKind::Animation)
        }
        MediaSource::YtDlp {
            url,
            audio_only,
            max_height,
            thumbnail,
            cookies,
        } => {
            debug!(
                item_index,
                audio_only,
                ?max_height,
                "downloading with yt-dlp"
            );
            let (ext, kind) = if audio_only {
                ("m4a", MediaKind::Audio)
            } else {
                ("mp4", MediaKind::Video)
            };
            let dest = dir.join(format!("{idx}.{ext}"));
            ytdlp
                .download(
                    &url,
                    &dest,
                    &YtdlpSpec {
                        audio_only,
                        max_height,
                        cookies,
                        max_bytes: Some(max_upload_bytes),
                    },
                )
                .await?;
            if thumbnail.is_some() {
                thumb_url = thumbnail;
            }
            let name = item
                .filename
                .unwrap_or_else(|| if audio_only { "audio.m4a" } else { "video.mp4" }.into());
            (dest, Some(name), kind)
        }
    };

    let mut cover = None;
    let mut thumbnail = None;
    if let Some(url) = thumb_url {
        let raw_cover = dir.join(format!("{idx}_cover.raw"));
        match downloader.to_file(&url, &cover_headers, &raw_cover).await {
            Ok(_) => {
                if kind == MediaKind::Video {
                    let cover_dir = dir.join(format!("cover-{idx}"));
                    let max_bytes = telegram_photo_max_bytes(tools);
                    match prepare_video_cover(&raw_cover, &cover_dir, media.as_ref(), max_bytes)
                        .await
                    {
                        Ok(Some(prepared_cover)) => {
                            cover = Some(prepared_cover);
                        }
                        Ok(None) => {
                            warn!(
                                item_index,
                                "downloaded video cover could not be normalized to Telegram photo limits"
                            );
                        }
                        Err(error) => {
                            warn!(
                                item_index,
                                cause = media_failure_kind(&error),
                                "video cover normalization failed"
                            );
                        }
                    }
                }
                let thumb_dir = dir.join(format!("thumb-{idx}"));
                match prepare_thumbnail(
                    &raw_cover,
                    &thumb_dir,
                    media.as_ref(),
                    TELEGRAM_THUMB_MAX_BYTES,
                )
                .await
                {
                    Ok(Some(prepared_thumb)) => {
                        thumbnail = Some(prepared_thumb);
                    }
                    Ok(None) => {
                        warn!(
                            item_index,
                            "downloaded cover could not be normalized to Telegram thumbnail limits"
                        );
                    }
                    Err(error) => {
                        warn!(
                            item_index,
                            cause = media_failure_kind(&error),
                            "cover thumbnail normalization failed"
                        );
                    }
                }
            }
            Err(error) => {
                warn!(
                    item_index,
                    cause = media_failure_kind(&error),
                    "failed to download media cover"
                );
            }
        }
    }

    let mut size = file_size(&path).await?;
    let mut cacheable = true;
    if kind == MediaKind::Photo {
        if force_document {
            debug!(item_index, "delivering original photo as document (+doc)");
            kind = MediaKind::Document;
        } else {
            let work_dir = dir.join(format!("photo-{idx}"));
            let max_bytes = telegram_photo_max_bytes(tools);
            match prepare_photo(&path, size, &work_dir, media.as_ref(), max_bytes).await {
                Ok(Some((photo_path, photo_size))) => {
                    if photo_path != path {
                        debug!(
                            item_index,
                            original_bytes = size,
                            output_bytes = photo_size,
                            "re-encoded photo"
                        );
                        filename = photo_path
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned());
                        path = photo_path;
                    }
                    size = photo_size;
                }
                Ok(None) => {
                    debug!(item_index, "photo requires document delivery");
                    kind = MediaKind::Document;
                }
                Err(error) => {
                    warn!(
                        item_index,
                        cause = media_failure_kind(&error),
                        "photo preparation failed; keeping original"
                    );
                    kind = MediaKind::Document;
                    cacheable = false;
                }
            }
        }
    }

    if matches!(kind, MediaKind::Video | MediaKind::Animation) && size > max_upload_bytes {
        debug!(
            item_index,
            bytes = size,
            limit_bytes = max_upload_bytes,
            "transcoding media to fit upload limit"
        );
        let tc = dir.join(format!("{idx}_tc.mp4"));
        let spec = TranscodeSpec {
            max_bytes: max_upload_bytes.saturating_sub(1024 * 1024).max(1),
            ..TranscodeSpec::default()
        };
        if let Err(e) = media.transcode(&path, &tc, &spec).await {
            warn!(
                item_index,
                cause = media_failure_kind(&e),
                "skipping media after transcode failure"
            );
            return Ok(PrepareOutcome::Skip(format!(
                "第 {} 项转码失败：{e}",
                idx + 1
            )));
        }
        path = tc;
        filename = Some("video.mp4".into());
        kind = MediaKind::Video;
        size = file_size(&path).await.unwrap_or(size);
    }

    let mut audio_probe = if kind == MediaKind::Audio {
        media.probe(&path).await.ok()
    } else {
        None
    };
    let audio_has_motion_video = audio_probe
        .as_ref()
        .and_then(|info| info.video_codec.as_deref())
        .is_some_and(|codec| !matches!(codec, "mjpeg" | "png" | "webp" | "bmp"));

    if kind == MediaKind::Audio && (size > max_upload_bytes || audio_has_motion_video) {
        debug!(
            item_index,
            bytes = size,
            limit_bytes = max_upload_bytes,
            strip_video = audio_has_motion_video,
            "transcoding audio to fit upload limit or strip video track"
        );
        let tc = dir.join(format!("{idx}_tc.m4a"));
        let target_bytes = max_upload_bytes.saturating_sub(512 * 1024).max(1);
        if let Err(e) = media.transcode_audio(&path, &tc, target_bytes).await {
            warn!(
                item_index,
                cause = media_failure_kind(&e),
                "skipping audio after transcode failure"
            );
            return Ok(PrepareOutcome::Skip(format!(
                "第 {} 项音频转码失败：{e}",
                idx + 1
            )));
        }
        path = tc;
        filename = Some(replace_extension(filename.as_deref(), "m4a", "audio.m4a"));
        size = file_size(&path).await.unwrap_or(size);
        audio_probe = media.probe(&path).await.ok();
    }

    if size > max_upload_bytes {
        warn!(
            item_index,
            bytes = size,
            limit_bytes = max_upload_bytes,
            "skipping media over upload limit"
        );
        return Ok(PrepareOutcome::Skip(format!(
            "第 {} 项超过上传上限（{size} 字节）",
            idx + 1
        )));
    }

    let probe = match kind {
        MediaKind::Audio => audio_probe,
        MediaKind::Video | MediaKind::Animation => media.probe(&path).await.ok(),
        MediaKind::Photo | MediaKind::Document => None,
    };
    if thumbnail.is_none() && kind == MediaKind::Video {
        let thumb = dir.join(format!("{idx}_thumb.jpg"));
        if media.thumbnail(&path, &thumb).await.is_ok()
            && file_size(&thumb)
                .await
                .is_ok_and(|s| s > 0 && s <= TELEGRAM_THUMB_MAX_BYTES)
        {
            thumbnail = Some(thumb);
        }
    }

    debug!(item_index, ?kind, bytes = size, "media ready for delivery");
    Ok(PrepareOutcome::Ready(PreparedMedia {
        idx,
        kind,
        path,
        filename,
        cacheable,
        probe,
        cover,
        thumbnail,
    }))
}

fn source_public_headers(source: &MediaSource) -> HeaderMap {
    let raw = match source {
        MediaSource::Direct { headers, .. }
        | MediaSource::Streams { headers, .. }
        | MediaSource::UgoiraZip { headers, .. } => headers,
        MediaSource::YtDlp { .. } => return HeaderMap::new(),
    };
    let mut clean = raw.clone();
    clean.remove(http::header::COOKIE);
    clean.remove(http::header::AUTHORIZATION);
    clean.remove(http::header::RANGE);
    clean
}

async fn prepare_video_cover(
    original: &Path,
    work_dir: &Path,
    media: &dyn MediaProcessor,
    max_bytes: u64,
) -> Result<Option<PathBuf>, MediaError> {
    let size = file_size(original).await?;
    let Some((prepared, _)) = prepare_photo(original, size, work_dir, media, max_bytes).await?
    else {
        return Ok(None);
    };
    let has_image_ext = prepared
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("jpg")
                || ext.eq_ignore_ascii_case("jpeg")
                || ext.eq_ignore_ascii_case("png")
        });
    if has_image_ext {
        return Ok(Some(prepared));
    }
    let name = match media.probe_photo(&prepared).await? {
        Some(info) if matches!(info.format, PhotoFormat::Png) => "cover.png",
        _ => "cover.jpg",
    };
    tokio::fs::create_dir_all(work_dir)
        .await
        .map_err(|e| MediaError::Io(e.to_string()))?;
    let output = work_dir.join(name);
    tokio::fs::copy(&prepared, &output)
        .await
        .map_err(|e| MediaError::Io(e.to_string()))?;
    Ok(Some(output))
}

async fn prepare_photo(
    original: &Path,
    size: u64,
    work_dir: &Path,
    media: &dyn MediaProcessor,
    max_bytes: u64,
) -> Result<Option<(PathBuf, u64)>, MediaError> {
    let Some(photo) = media.probe_photo(original).await? else {
        return Ok(None);
    };
    let (long, short) = photo_edges(photo);
    if short == 0 || long > TELEGRAM_PHOTO_MAX_ASPECT * short {
        return Ok(None);
    }

    if long + short <= TELEGRAM_PHOTO_MAX_EDGE_SUM
        && size <= max_bytes
        && matches!(photo.format, PhotoFormat::Jpeg | PhotoFormat::Png)
    {
        return Ok(Some((original.to_path_buf(), size)));
    }

    let mut edge_sum = (long + short).min(TELEGRAM_PHOTO_MAX_EDGE_SUM);
    let mut attempts = Vec::new();
    if photo.may_have_alpha || matches!(photo.format, PhotoFormat::Png) {
        attempts.push((edge_sum, PhotoEncoding::Png));
    }
    if !photo.may_have_alpha {
        for quality in [100, 88, 72] {
            attempts.push((edge_sum, PhotoEncoding::Jpeg { quality }));
        }
    }
    let resize_encoding = if photo.may_have_alpha {
        PhotoEncoding::Png
    } else {
        PhotoEncoding::Jpeg { quality: 88 }
    };
    for _ in 0..4 {
        edge_sum = edge_sum * 3 / 4;
        if edge_sum < 2 {
            break;
        }
        attempts.push((edge_sum, resize_encoding));
    }

    tokio::fs::create_dir(work_dir)
        .await
        .map_err(|e| MediaError::Io(e.to_string()))?;
    for (target_sum, encoding) in attempts {
        let (long_edge, short_edge) = fit_photo_edges(long, short, target_sum);
        let output = work_dir.join(match encoding {
            PhotoEncoding::Jpeg { .. } | PhotoEncoding::ThumbnailJpeg { .. } => "photo.jpg",
            PhotoEncoding::Png => "photo.png",
        });
        media
            .encode_photo(original, &output, long_edge, short_edge, encoding)
            .await?;
        let size = file_size(&output).await?;
        if size > 0
            && size <= max_bytes
            && let Some(encoded) = media.probe_photo(&output).await?
        {
            let (long, short) = photo_edges(encoded);
            if short > 0
                && long + short <= TELEGRAM_PHOTO_MAX_EDGE_SUM
                && long <= TELEGRAM_PHOTO_MAX_ASPECT * short
            {
                return Ok(Some((output, size)));
            }
        }
    }
    Ok(None)
}

async fn prepare_thumbnail(
    original: &Path,
    work_dir: &Path,
    media: &dyn MediaProcessor,
    max_bytes: u64,
) -> Result<Option<PathBuf>, MediaError> {
    let size = file_size(original).await?;
    let Some(photo) = media.probe_photo(original).await? else {
        return Ok(None);
    };
    let (long, short) = photo_edges(photo);
    if short == 0 {
        return Ok(None);
    }

    if matches!(photo.format, PhotoFormat::Jpeg)
        && photo.width <= TELEGRAM_THUMB_MAX_EDGE
        && photo.height <= TELEGRAM_THUMB_MAX_EDGE
        && size > 0
        && size <= max_bytes
    {
        if original
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg"))
        {
            return Ok(Some(original.to_path_buf()));
        }
        tokio::fs::create_dir_all(work_dir)
            .await
            .map_err(|e| MediaError::Io(e.to_string()))?;
        let output = work_dir.join("thumb.jpg");
        tokio::fs::copy(original, &output)
            .await
            .map_err(|e| MediaError::Io(e.to_string()))?;
        return Ok(Some(output));
    }

    let base_long = long.min(u64::from(TELEGRAM_THUMB_MAX_EDGE));
    let mut attempts = vec![(base_long, 85_u8), (base_long, 70_u8), (base_long, 50_u8)];
    for scaled in [base_long * 3 / 4, base_long / 2] {
        if scaled >= 16 && scaled < base_long {
            attempts.push((scaled, 65));
        }
    }

    tokio::fs::create_dir_all(work_dir)
        .await
        .map_err(|e| MediaError::Io(e.to_string()))?;
    let output = work_dir.join("thumb.jpg");
    for (target_long, quality) in attempts {
        let (long_edge, short_edge) = fit_thumb_edges(long, short, target_long);
        media
            .encode_photo(
                original,
                &output,
                long_edge,
                short_edge,
                PhotoEncoding::ThumbnailJpeg { quality },
            )
            .await?;
        let encoded_size = file_size(&output).await?;
        if encoded_size > 0
            && encoded_size <= max_bytes
            && let Some(encoded) = media.probe_photo(&output).await?
            && matches!(encoded.format, PhotoFormat::Jpeg)
            && encoded.width <= TELEGRAM_THUMB_MAX_EDGE
            && encoded.height <= TELEGRAM_THUMB_MAX_EDGE
        {
            return Ok(Some(output));
        }
    }
    Ok(None)
}

fn fit_thumb_edges(long: u64, short: u64, target_long: u64) -> (u32, u32) {
    let long_edge = target_long.clamp(1, u64::from(TELEGRAM_THUMB_MAX_EDGE));
    let short_edge = (short * long_edge / long).clamp(1, long_edge);
    (long_edge as u32, short_edge as u32)
}

fn photo_edges(photo: PhotoInfo) -> (u64, u64) {
    (
        u64::from(photo.width.max(photo.height)),
        u64::from(photo.width.min(photo.height)),
    )
}

fn fit_photo_edges(long: u64, short: u64, target_sum: u64) -> (u32, u32) {
    let sum = long + short;
    let long_edge = (long * target_sum / sum).max(1);
    // Rounding the short edge down can push a valid panorama past 20:1.
    let short_edge = (short * target_sum / sum).max(long_edge.div_ceil(TELEGRAM_PHOTO_MAX_ASPECT));
    (long_edge as u32, short_edge as u32)
}

async fn file_size(path: &Path) -> Result<u64, MediaError> {
    tokio::fs::metadata(path)
        .await
        .map(|m| m.len())
        .map_err(|e| MediaError::Io(e.to_string()))
}

fn safe_name(name: Option<&str>, idx: usize) -> String {
    name.and_then(|n| Path::new(n).file_name())
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .map(|s| format!("{idx}_{s}"))
        .unwrap_or_else(|| format!("item_{idx}"))
}

fn replace_extension(name: Option<&str>, ext: &str, fallback: &str) -> String {
    let Some(stem) = name
        .and_then(|n| Path::new(n).file_stem())
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
    else {
        return fallback.into();
    };
    format!("{stem}.{ext}")
}

#[cfg(test)]
mod tests;
