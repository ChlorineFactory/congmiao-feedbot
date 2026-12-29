-- Human-readable source title (uploader, artist, channel, or playlist name)
-- refreshed automatically when a subscription is polled.
ALTER TABLE subscriptions ADD COLUMN title TEXT;
