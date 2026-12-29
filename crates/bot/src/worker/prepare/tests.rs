use super::*;
use feedbot_core::UgoiraFrame;
use std::sync::Mutex;

const MAX_TEST_PHOTO_BYTES: u64 = 100;

struct FakePhotoProcessor {
    original: PhotoInfo,
    encoded_sizes: &'static [usize],
    attempts: Mutex<Vec<(u32, u32, PhotoEncoding)>>,
}

impl FakePhotoProcessor {
    fn new(original: PhotoInfo, encoded_sizes: &'static [usize]) -> Self {
        Self {
            original,
            encoded_sizes,
            attempts: Mutex::new(Vec::new()),
        }
    }

    async fn prepare(&self, dir: &Path, size: u64) -> Result<Option<(PathBuf, u64)>, MediaError> {
        let original = dir.join("original");
        tokio::fs::write(&original, vec![0; size as usize])
            .await
            .unwrap();
        prepare_photo(
            &original,
            size,
            &dir.join("prepared"),
            self,
            MAX_TEST_PHOTO_BYTES,
        )
        .await
    }
}

#[async_trait::async_trait]
impl MediaProcessor for FakePhotoProcessor {
    async fn probe_photo(&self, path: &Path) -> Result<Option<PhotoInfo>, MediaError> {
        if path.ends_with("original") || path.extension().is_some_and(|ext| ext == "raw") {
            return Ok(Some(self.original));
        }
        let &(width, height, encoding) = self.attempts.lock().unwrap().last().unwrap();
        let format = match encoding {
            PhotoEncoding::Jpeg { .. } | PhotoEncoding::ThumbnailJpeg { .. } => PhotoFormat::Jpeg,
            PhotoEncoding::Png => PhotoFormat::Png,
        };
        Ok(Some(PhotoInfo {
            width,
            height,
            format,
            may_have_alpha: matches!(format, PhotoFormat::Png) && self.original.may_have_alpha,
        }))
    }

    async fn encode_photo(
        &self,
        _input: &Path,
        output: &Path,
        long_edge: u32,
        short_edge: u32,
        encoding: PhotoEncoding,
    ) -> Result<(), MediaError> {
        let size = {
            let mut attempts = self.attempts.lock().unwrap();
            let size = self.encoded_sizes.get(attempts.len()).copied();
            attempts.push((long_edge, short_edge, encoding));
            size
        };
        let Some(size) = size else {
            return Err(MediaError::Ffmpeg("test encoding failed".into()));
        };
        tokio::fs::write(output, vec![0; size]).await.unwrap();
        Ok(())
    }

    async fn probe(&self, _path: &Path) -> Result<MediaInfo, MediaError> {
        unreachable!()
    }

    async fn remux(&self, _inputs: &[PathBuf], _output: &Path) -> Result<(), MediaError> {
        unreachable!()
    }

    async fn thumbnail(&self, _input: &Path, _output: &Path) -> Result<(), MediaError> {
        unreachable!()
    }

    async fn transcode(
        &self,
        _input: &Path,
        _output: &Path,
        _spec: &TranscodeSpec,
    ) -> Result<(), MediaError> {
        unreachable!()
    }

    async fn transcode_audio(
        &self,
        _input: &Path,
        _output: &Path,
        _max_bytes: u64,
    ) -> Result<(), MediaError> {
        unreachable!()
    }

    async fn ugoira_to_mp4(
        &self,
        _zip: &Path,
        _frames: &[UgoiraFrame],
        _work_dir: &Path,
        _output: &Path,
    ) -> Result<(), MediaError> {
        unreachable!()
    }
}

fn jpeg(width: u32, height: u32) -> PhotoInfo {
    PhotoInfo {
        width,
        height,
        format: PhotoFormat::Jpeg,
        may_have_alpha: false,
    }
}

#[tokio::test]
async fn compliant_photo_at_both_limits_is_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let media = FakePhotoProcessor::new(jpeg(6000, 4000), &[]);
    assert_eq!(
        media
            .prepare(dir.path(), MAX_TEST_PHOTO_BYTES)
            .await
            .unwrap(),
        Some((dir.path().join("original"), MAX_TEST_PHOTO_BYTES))
    );
    assert!(media.attempts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn oversized_dimensions_are_fixed_before_encoding_even_if_bytes_fit() {
    let dir = tempfile::tempdir().unwrap();
    let media = FakePhotoProcessor::new(jpeg(16_000, 800), &[98]);
    assert_eq!(
        media.prepare(dir.path(), 90).await.unwrap(),
        Some((dir.path().join("prepared").join("photo.jpg"), 98))
    );
    // Rounding the short edge down here would exceed Telegram's 20:1 limit.
    assert!(matches!(
        media.attempts.lock().unwrap().as_slice(),
        [(9523, 477, PhotoEncoding::Jpeg { quality: 100 })]
    ));
}

#[tokio::test]
async fn oversized_jpeg_lowers_quality_before_reducing_dimensions() {
    let dir = tempfile::tempdir().unwrap();
    let media = FakePhotoProcessor::new(jpeg(3000, 2000), &[140, 110, 101, 100]);
    assert_eq!(
        media.prepare(dir.path(), 150).await.unwrap(),
        Some((dir.path().join("prepared").join("photo.jpg"), 100))
    );
    assert!(matches!(
        media.attempts.lock().unwrap().as_slice(),
        [
            (3000, 2000, PhotoEncoding::Jpeg { quality: 100 }),
            (3000, 2000, PhotoEncoding::Jpeg { quality: 88 }),
            (3000, 2000, PhotoEncoding::Jpeg { quality: 72 }),
            (2250, 1500, PhotoEncoding::Jpeg { quality: 88 }),
        ]
    ));
}

#[tokio::test]
async fn panorama_above_aspect_limit_falls_back_without_encoding() {
    let dir = tempfile::tempdir().unwrap();
    let media = FakePhotoProcessor::new(jpeg(8401, 420), &[]);
    assert_eq!(media.prepare(dir.path(), 90).await.unwrap(), None);
    assert!(media.attempts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn oversized_transparent_png_keeps_png_encoding_when_resized() {
    let dir = tempfile::tempdir().unwrap();
    let media = FakePhotoProcessor::new(
        PhotoInfo {
            width: 1800,
            height: 900,
            format: PhotoFormat::Png,
            may_have_alpha: true,
        },
        &[110, 95],
    );
    assert_eq!(
        media.prepare(dir.path(), 150).await.unwrap(),
        Some((dir.path().join("prepared").join("photo.png"), 95))
    );
    assert!(matches!(
        media.attempts.lock().unwrap().as_slice(),
        [
            (1800, 900, PhotoEncoding::Png),
            (1350, 675, PhotoEncoding::Png),
        ]
    ));
}

#[tokio::test]
async fn encoding_error_preserves_original_for_document_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let media = FakePhotoProcessor::new(jpeg(3000, 2000), &[]);
    assert!(matches!(
        media.prepare(dir.path(), 150).await,
        Err(MediaError::Ffmpeg(_))
    ));
    assert_eq!(
        tokio::fs::read(dir.path().join("original")).await.unwrap(),
        vec![0; 150]
    );
}

#[test]
fn replace_extension_preserves_stem_or_falls_back() {
    assert_eq!(
        replace_extension(Some("Song Title.flac"), "m4a", "audio.m4a"),
        "Song Title.m4a"
    );
    assert_eq!(replace_extension(None, "m4a", "audio.m4a"), "audio.m4a");
    assert_eq!(replace_extension(Some(""), "m4a", "audio.m4a"), "audio.m4a");
}

#[tokio::test]
async fn compliant_thumbnail_is_kept_without_reencoding() {
    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("original");
    tokio::fs::write(&original, vec![0; 80]).await.unwrap();
    let media = FakePhotoProcessor::new(jpeg(320, 180), &[]);
    let out = prepare_thumbnail(&original, &dir.path().join("thumb"), &media, 100)
        .await
        .unwrap();
    assert_eq!(out, Some(dir.path().join("thumb").join("thumb.jpg")));
    assert!(media.attempts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn oversized_bilibili_cover_is_resized_to_telegram_thumbnail_limits() {
    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("original");
    tokio::fs::write(&original, vec![0; 500]).await.unwrap();
    let media = FakePhotoProcessor::new(jpeg(1920, 1080), &[60]);
    let out = prepare_thumbnail(&original, &dir.path().join("thumb"), &media, 100)
        .await
        .unwrap();
    assert_eq!(out, Some(dir.path().join("thumb").join("thumb.jpg")));
    assert!(matches!(
        media.attempts.lock().unwrap().as_slice(),
        [(320, 180, PhotoEncoding::ThumbnailJpeg { quality: 85 })]
    ));
}

#[tokio::test]
async fn webp_portrait_cover_is_transcoded_and_scaled_down_when_over_budget() {
    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("original");
    tokio::fs::write(&original, vec![0; 500]).await.unwrap();
    let media = FakePhotoProcessor::new(
        PhotoInfo {
            width: 1080,
            height: 1920,
            format: PhotoFormat::Webp,
            may_have_alpha: false,
        },
        &[150, 130, 110, 90],
    );
    let out = prepare_thumbnail(&original, &dir.path().join("thumb"), &media, 100)
        .await
        .unwrap();
    assert_eq!(out, Some(dir.path().join("thumb").join("thumb.jpg")));
    assert!(matches!(
        media.attempts.lock().unwrap().as_slice(),
        [
            (320, 180, PhotoEncoding::ThumbnailJpeg { quality: 85 }),
            (320, 180, PhotoEncoding::ThumbnailJpeg { quality: 70 }),
            (320, 180, PhotoEncoding::ThumbnailJpeg { quality: 50 }),
            (240, 135, PhotoEncoding::ThumbnailJpeg { quality: 65 }),
        ]
    ));
}

#[tokio::test]
async fn video_cover_keeps_full_resolution_with_proper_image_extension() {
    let dir = tempfile::tempdir().unwrap();
    let raw = dir.path().join("0_cover.raw");
    tokio::fs::write(&raw, vec![1; 90]).await.unwrap();
    let media = FakePhotoProcessor::new(jpeg(1920, 1080), &[]);
    let cover = prepare_video_cover(&raw, &dir.path().join("cover-0"), &media, 100)
        .await
        .unwrap();
    assert_eq!(cover, Some(dir.path().join("cover-0").join("cover.jpg")));
    // Raw cover stays intact on disk so `prepare_thumbnail` can also read it.
    assert!(raw.exists());
    assert!(media.attempts.lock().unwrap().is_empty());
}

struct StubYtdlp;

#[async_trait::async_trait]
impl feedbot_core::Ytdlp for StubYtdlp {
    async fn probe_json(
        &self,
        _url: &url::Url,
        _cookies: Option<&str>,
    ) -> Result<serde_json::Value, MediaError> {
        unreachable!()
    }
    async fn probe_playlist(
        &self,
        _url: &url::Url,
        _cookies: Option<&str>,
        _limit: u32,
    ) -> Result<serde_json::Value, MediaError> {
        unreachable!()
    }
    async fn download(
        &self,
        _url: &url::Url,
        _dest: &Path,
        _spec: &YtdlpSpec,
    ) -> Result<(), MediaError> {
        unreachable!()
    }
}

struct FakeAudioDocProcessor {
    video_codec: Option<&'static str>,
    transcoded: Mutex<usize>,
}

#[async_trait::async_trait]
impl MediaProcessor for FakeAudioDocProcessor {
    async fn probe(&self, path: &Path) -> Result<MediaInfo, MediaError> {
        let is_tc = path.to_string_lossy().ends_with("_tc.m4a");
        Ok(MediaInfo {
            duration: Some(std::time::Duration::from_secs(185)),
            width: None,
            height: None,
            video_codec: if is_tc {
                None
            } else {
                self.video_codec.map(str::to_string)
            },
            audio_codec: Some("aac".into()),
            size_bytes: 16,
        })
    }

    async fn probe_photo(&self, _path: &Path) -> Result<Option<PhotoInfo>, MediaError> {
        panic!("probe_photo must not run when force_document is true");
    }

    async fn encode_photo(
        &self,
        _input: &Path,
        _output: &Path,
        _long_edge: u32,
        _short_edge: u32,
        _encoding: PhotoEncoding,
    ) -> Result<(), MediaError> {
        panic!("encode_photo must not run when force_document is true");
    }

    async fn remux(&self, _inputs: &[PathBuf], _output: &Path) -> Result<(), MediaError> {
        unreachable!()
    }

    async fn thumbnail(&self, _input: &Path, _output: &Path) -> Result<(), MediaError> {
        unreachable!()
    }

    async fn transcode(
        &self,
        _input: &Path,
        _output: &Path,
        _spec: &TranscodeSpec,
    ) -> Result<(), MediaError> {
        unreachable!()
    }

    async fn transcode_audio(
        &self,
        _input: &Path,
        output: &Path,
        _max_bytes: u64,
    ) -> Result<(), MediaError> {
        *self.transcoded.lock().unwrap() += 1;
        tokio::fs::write(output, b"m4a-audio").await.unwrap();
        Ok(())
    }

    async fn ugoira_to_mp4(
        &self,
        _zip: &Path,
        _frames: &[UgoiraFrame],
        _work_dir: &Path,
        _output: &Path,
    ) -> Result<(), MediaError> {
        unreachable!()
    }
}

async fn serve_bytes(body: &'static [u8]) -> url::Url {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = url::Url::parse(&format!("http://{}/file", listener.local_addr().unwrap())).unwrap();
    tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(socket);
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                break;
            }
        }
        let mut socket = reader.into_inner();
        let header = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
        socket.write_all(header.as_bytes()).await.unwrap();
        socket.write_all(body).await.unwrap();
    });
    url
}

fn test_tools(processor: std::sync::Arc<dyn MediaProcessor>) -> MediaTools {
    let client = teloxide::net::default_reqwest_settings()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap();
    MediaTools {
        downloader: feedbot_media::Downloader::new(client, 1024 * 1024),
        processor,
        ytdlp: std::sync::Arc::new(StubYtdlp),
        limit: std::sync::Arc::new(tokio::sync::Semaphore::new(2)),
        max_upload_bytes: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1024 * 1024)),
        max_photo_bytes: 1024 * 1024,
    }
}

#[tokio::test]
async fn force_document_skips_photo_reencoding_and_delivers_original() {
    let dir = tempfile::tempdir().unwrap();
    let url = serve_bytes(b"lossless-png-bytes").await;
    let processor = std::sync::Arc::new(FakeAudioDocProcessor {
        video_codec: None,
        transcoded: Mutex::new(0),
    });
    let tools = test_tools(processor);
    let item = MediaItem {
        id: "0".into(),
        kind: MediaKind::Photo,
        source: MediaSource::Direct {
            url,
            headers: HeaderMap::new(),
        },
        filename: Some("illust.png".into()),
        cover: None,
    };

    let Ok(PrepareOutcome::Ready(prepared)) = prepare_one(0, item, &tools, dir.path(), true).await
    else {
        panic!("expected ready document");
    };
    assert_eq!(prepared.kind, MediaKind::Document);
    assert_eq!(prepared.filename.as_deref(), Some("illust.png"));
    assert_eq!(
        tokio::fs::read(&prepared.path).await.unwrap(),
        b"lossless-png-bytes"
    );
}

#[tokio::test]
async fn audio_probes_duration_and_strips_motion_video_but_keeps_embedded_cover() {
    let dir = tempfile::tempdir().unwrap();

    // Pure audio with embedded mjpeg cover art is probed once and not transcoded.
    let url = serve_bytes(b"mp3-with-cover").await;
    let mp3_proc = std::sync::Arc::new(FakeAudioDocProcessor {
        video_codec: Some("mjpeg"),
        transcoded: Mutex::new(0),
    });
    let mp3_item = MediaItem {
        id: "0".into(),
        kind: MediaKind::Audio,
        source: MediaSource::Direct {
            url,
            headers: HeaderMap::new(),
        },
        filename: Some("song.mp3".into()),
        cover: None,
    };
    let Ok(PrepareOutcome::Ready(ready_mp3)) = prepare_one(
        0,
        mp3_item,
        &test_tools(mp3_proc.clone()),
        dir.path(),
        false,
    )
    .await
    else {
        panic!("expected ready audio");
    };
    assert_eq!(ready_mp3.kind, MediaKind::Audio);
    assert_eq!(
        ready_mp3.probe.and_then(|p| p.duration),
        Some(std::time::Duration::from_secs(185))
    );
    assert_eq!(*mp3_proc.transcoded.lock().unwrap(), 0);

    // Muxed video container marked Audio (e.g. durl fallback for +a) strips video to .m4a.
    let muxed_url = serve_bytes(b"flv-video-and-audio").await;
    let muxed_proc = std::sync::Arc::new(FakeAudioDocProcessor {
        video_codec: Some("h264"),
        transcoded: Mutex::new(0),
    });
    let muxed_item = MediaItem {
        id: "0".into(),
        kind: MediaKind::Audio,
        source: MediaSource::Direct {
            url: muxed_url,
            headers: HeaderMap::new(),
        },
        filename: Some("clip.flv".into()),
        cover: None,
    };
    let Ok(PrepareOutcome::Ready(ready_m4a)) = prepare_one(
        1,
        muxed_item,
        &test_tools(muxed_proc.clone()),
        dir.path(),
        false,
    )
    .await
    else {
        panic!("expected ready transcoded audio");
    };
    assert_eq!(ready_m4a.kind, MediaKind::Audio);
    assert_eq!(ready_m4a.filename.as_deref(), Some("clip.m4a"));
    assert_eq!(*muxed_proc.transcoded.lock().unwrap(), 1);
}
