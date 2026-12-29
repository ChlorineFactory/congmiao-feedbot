-- Optional Telegram file_id of a video's custom cover photo (Bot API 8.3+),
-- resent alongside the cached video file_id on cache hits.
ALTER TABLE media_cache ADD COLUMN cover_file_id TEXT;
