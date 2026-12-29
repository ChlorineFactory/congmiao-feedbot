//! Media processing contract (probe / remux / image encoding / transcode).

use crate::extract::UgoiraFrame;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;
use thiserror::Error;
use url::Url;

#[derive(Debug, Clone)]
pub struct MediaInfo {
    pub duration: Option<Duration>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Copy)]
pub enum PhotoFormat {
    Jpeg,
    Png,
    Webp,
}

#[derive(Debug, Clone, Copy)]
pub struct PhotoInfo {
    pub width: u32,
    pub height: u32,
    pub format: PhotoFormat,
    pub may_have_alpha: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhotoEncoding {
    Jpeg {
        quality: u8,
    },
    /// Baseline 4:2:0 (`yuvj420p`) JPEG required by Telegram's `thumbnail` attachment decoder.
    ThumbnailJpeg {
        quality: u8,
    },
    Png,
}

#[derive(Debug, Clone)]
pub struct TranscodeSpec {
    pub max_bytes: u64,
    pub max_height: u32,
    pub video_bitrate: &'static str,
    pub audio_bitrate: &'static str,
}

impl Default for TranscodeSpec {
    fn default() -> Self {
        Self {
            max_bytes: 49 * 1024 * 1024,
            max_height: 1080,
            video_bitrate: "2500k",
            audio_bitrate: "128k",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct YtdlpSpec {
    pub audio_only: bool,
    pub max_height: Option<u32>,
    pub cookies: Option<String>,
    /// Prefer formats whose known size fits; others are transcoded later.
    pub max_bytes: Option<u64>,
}

#[derive(Debug, Error)]
pub enum MediaError {
    #[error("ffmpeg 未安装或不在 PATH 中")]
    MissingBinary,
    #[error("ffmpeg 失败: {0}")]
    Ffmpeg(String),
    #[error("yt-dlp 未安装或不在 PATH 中")]
    MissingYtdlp,
    #[error("yt-dlp 失败: {0}")]
    Ytdlp(String),
    #[error("下载失败: {0}")]
    Download(String),
    #[error("文件超过下载上限 {0} 字节")]
    TooLarge(u64),
    #[error("IO 错误: {0}")]
    Io(String),
}

#[async_trait::async_trait]
pub trait Ytdlp: Send + Sync {
    async fn probe_json(&self, url: &Url, cookies: Option<&str>) -> Result<Value, MediaError>;
    /// Flat playlist/channel listing (`--flat-playlist`), at most `limit` entries.
    async fn probe_playlist(
        &self,
        url: &Url,
        cookies: Option<&str>,
        limit: u32,
    ) -> Result<Value, MediaError>;
    async fn download(&self, url: &Url, dest: &Path, spec: &YtdlpSpec) -> Result<(), MediaError>;
}

#[async_trait::async_trait]
pub trait MediaProcessor: Send + Sync {
    async fn probe(&self, path: &Path) -> Result<MediaInfo, MediaError>;
    /// Inspect a supported single-frame image. Unknown formats and animations return `None`.
    async fn probe_photo(&self, path: &Path) -> Result<Option<PhotoInfo>, MediaError>;
    /// Encode at the given edge lengths, retaining the display orientation.
    async fn encode_photo(
        &self,
        input: &Path,
        output: &Path,
        long_edge: u32,
        short_edge: u32,
        encoding: PhotoEncoding,
    ) -> Result<(), MediaError>;
    async fn remux(&self, inputs: &[PathBuf], output: &Path) -> Result<(), MediaError>;
    async fn thumbnail(&self, input: &Path, output: &Path) -> Result<(), MediaError>;
    async fn transcode(
        &self,
        input: &Path,
        output: &Path,
        spec: &TranscodeSpec,
    ) -> Result<(), MediaError>;
    async fn transcode_audio(
        &self,
        input: &Path,
        output: &Path,
        max_bytes: u64,
    ) -> Result<(), MediaError>;
    async fn ugoira_to_mp4(
        &self,
        zip: &Path,
        frames: &[UgoiraFrame],
        work_dir: &Path,
        output: &Path,
    ) -> Result<(), MediaError>;
}
