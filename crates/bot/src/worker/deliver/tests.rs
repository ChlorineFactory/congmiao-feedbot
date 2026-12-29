use super::*;

fn extracted() -> Extracted {
    Extracted {
        extractor_id: "test".into(),
        canonical_url: Url::parse("https://example.com/post").unwrap(),
        title: Some("Album title".into()),
        author: None,
        author_url: None,
        description: Some("Album description".into()),
        tags: Vec::new(),
        nsfw: false,
        ai: false,
        is_live: false,
        origin_label: None,
        engagement: None,
        items: Vec::new(),
    }
}

fn outgoing(kind: MediaKind) -> Outgoing {
    Outgoing {
        kind,
        file: InputFile::file_id(FileId("test-file".into())),
        probe: None,
        cover: None,
        cover_is_cached: false,
        thumbnail: None,
    }
}

#[test]
fn photo_video_caption_goes_on_first_attachment_of_each_group() {
    let extracted = extracted();
    let post = Post {
        present: Present::Gallery,
        extracted: &extracted,
    };
    let items = [
        MediaKind::Photo,
        MediaKind::Video,
        MediaKind::Video,
        MediaKind::Photo,
    ]
    .map(outgoing);

    let first_group = album_media(post, &items, &[0, 1], true);
    let [InputMedia::Photo(photo), InputMedia::Video(video)] = first_group.as_slice() else {
        panic!("expected photo followed by video");
    };
    assert_eq!(photo.caption, caption_for_index(post, 0, 4));
    assert!(video.caption.is_none());
    assert!(photo.has_spoiler && video.has_spoiler);

    let second_group = album_media(post, &items, &[2, 3], true);
    let [InputMedia::Video(video), InputMedia::Photo(photo)] = second_group.as_slice() else {
        panic!("expected video followed by photo");
    };
    assert_eq!(video.caption, caption_for_index(post, 2, 4));
    assert!(photo.caption.is_none());
    assert!(video.has_spoiler && photo.has_spoiler);
}

#[test]
fn audio_and_document_groups_keep_each_items_caption() {
    let extracted = extracted();
    let post = Post {
        present: Present::Gallery,
        extracted: &extracted,
    };
    let items = [
        MediaKind::Audio,
        MediaKind::Audio,
        MediaKind::Document,
        MediaKind::Document,
    ]
    .map(outgoing);

    let audio_group = album_media(post, &items, &[0, 1], false);
    let [InputMedia::Audio(first), InputMedia::Audio(second)] = audio_group.as_slice() else {
        panic!("expected two audio attachments");
    };
    assert_eq!(first.caption, caption_for_index(post, 0, 4));
    assert_eq!(second.caption, caption_for_index(post, 1, 4));

    let mut with_author = extracted.clone();
    with_author.author = Some("周杰伦".into());
    let mut probed = outgoing(MediaKind::Audio);
    probed.probe = Some(MediaInfo {
        duration: Some(std::time::Duration::from_secs(269)),
        width: None,
        height: None,
        video_codec: None,
        audio_codec: Some("aac".into()),
        size_bytes: 1024,
    });
    let InputMedia::Audio(meta_audio) = input_media(
        Post {
            present: Present::Clip { origin: "原片" },
            extracted: &with_author,
        },
        &probed,
        None,
        false,
    ) else {
        panic!("expected audio");
    };
    assert_eq!(meta_audio.performer.as_deref(), Some("周杰伦"));
    assert_eq!(meta_audio.duration, Some(269));

    let document_group = album_media(post, &items, &[2, 3], false);
    let [InputMedia::Document(first), InputMedia::Document(second)] = document_group.as_slice()
    else {
        panic!("expected two document attachments");
    };
    assert_eq!(first.caption, caption_for_index(post, 2, 4));
    assert_eq!(second.caption, caption_for_index(post, 3, 4));
}

#[test]
fn cached_video_preserves_cover_file_id_and_local_album_avoids_dangling_attach() {
    let extracted = extracted();
    let post = Post {
        present: Present::Clip { origin: "原片" },
        extracted: &extracted,
    };
    let cached_hit = MediaCacheEntry {
        source_key: "k".into(),
        idx: 0,
        file_id: "vid_fid".into(),
        file_unique_id: "vid_uid".into(),
        kind: MediaKind::Video,
        size: 100,
        cover_file_id: Some("cover_fid".into()),
    };
    let cached_out = Outgoing::cached(&cached_hit);
    let InputMedia::Video(cached_media) = input_media(post, &cached_out, None, false) else {
        panic!("expected video");
    };
    let json = serde_json::to_value(&cached_media).unwrap();
    assert_eq!(json["cover"], "cover_fid");

    let mut local_out = outgoing(MediaKind::Video);
    local_out.cover = Some(InputFile::file(PathBuf::from("cover.jpg")));
    local_out.cover_is_cached = false;
    let InputMedia::Video(local_album_media) = input_media(post, &local_out, None, false) else {
        panic!("expected video");
    };
    assert!(local_album_media.cover.is_none());
}
