# CongMiaoFeedBot

Rust Telegram bot that extracts media from website links and pushes subscribed feeds.

Requires **ffmpeg** / **ffprobe** on `PATH`, and **yt-dlp** plus a JavaScript runtime for YouTube: **Deno** by default, or another one yt-dlp supports via `FEEDBOT__YTDLP__JS_RUNTIME` (e.g. `quickjs`, `node`). The Docker image bundles all of them.

All settings live in `config/default.toml` and can be overridden with
`FEEDBOT__<SECTION>__<KEY>` environment variables (e.g. `FEEDBOT__FEED__TICK_SECS`).

## Run

```bash
export FEEDBOT__TELEGRAM__TOKEN=123456:ABC...
# Optional: 32-byte master key (64 hex chars). If unset, a key is generated
# at data/master.key (next to the SQLite file) and reused on later starts.
# export FEEDBOT__SECRETS__MASTER_KEY=$(openssl rand -hex 32)
# Optional: yt-dlp binary if not on PATH
# export FEEDBOT__YTDLP__BIN=yt-dlp

cargo run -p feedbot
```

### Docker

The image (about 285 MB unpacked) bundles a minimal ffmpeg/ffprobe built from source, yt-dlp and QuickJS-ng, and runs as an unprivileged user with the database in the `/data` volume:

```bash
docker build -t feedbot .
docker run -d --name feedbot \
  -e FEEDBOT__TELEGRAM__TOKEN=123456:ABC... \
  -e FEEDBOT__SECRETS__MASTER_KEY=$(openssl rand -hex 32) \
  -v feedbot-data:/data \
  feedbot
```

- Keep the master key in your secret store. If it is unset, the key is generated as `/data/master.key` next to the database (see below).
- ffmpeg, yt-dlp and QuickJS-ng are pinned in the `Dockerfile` (`FFMPEG_VERSION`, `YTDLP_VERSION`, `QJS_VERSION`) and checked against SHA-256 sums. When YouTube breaks, update the version and both sums of yt-dlp, then rebuild.
- QuickJS keeps the image small, but YouTube's JavaScript challenges take a few seconds longer than with Deno. To use Deno instead, install it in the image and set `FEEDBOT__YTDLP__JS_RUNTIME=deno`.
- ffmpeg is compiled with only the components the bot and yt-dlp use; the first build takes about two extra minutes, later builds reuse the cached stage.
- Builds for `amd64` and `arm64`.
- The bot shuts down cleanly on SIGTERM (`docker stop`) and Ctrl-C.
- NetEase needs the `ncm-api` sidecar (below). Point `FEEDBOT__NETEASE__API_BASE` at it, e.g. on a shared Docker network.

### Docker Compose

For a fresh deployment, copy `.env.example` to `.env`, set
`FEEDBOT__TELEGRAM__TOKEN`, then start the bot.

```bash
cp .env.example .env
# Edit .env before starting.
docker compose up -d
```

When reusing an older `.env`, rename `TELEGRAM_BOT_TOKEN` to
`FEEDBOT__TELEGRAM__TOKEN` and remove any empty `FEEDBOT__TELEGRAM__ADMIN_IDS` setting.

Compose uses the published Linux amd64 image by default. To use a native ARM64
build, run `docker build -t feedbot:local .` and set `FEEDBOT_IMAGE=feedbot:local`
in `.env`. The `feedbot-v2-data` volume holds the database and any generated
master key. Keep an older deployment's database volume as a backup when moving
from v1, whose migrations differ.

- Enable **NetEase** with `docker compose --profile netease up -d`. The bot reaches
  `netease-api:3000` over the Compose network.
- For **webhooks**, set the webhook variables below and enable the loopback port
  mapping in `docker-compose.yml` when the reverse proxy runs on the host.
- For a **local Telegram Bot API**, uncomment the three `telegram-local`
  settings in your `.env`, fill in the API ID and hash, then run
  `docker compose --profile telegram-local up -d`. When moving an existing bot
  from the cloud API, follow [Telegram's logOut instructions](https://core.telegram.org/bots/api#logout).

With `output.max_upload_bytes = 0` (default), FeedBot automatically detects
whether `telegram.api_url` points to `api.telegram.org` (50 MiB), a local
`telegram-bot-api` server (up to 2000 MiB, capped by `output.max_download_bytes`),
or a custom proxy (50 MiB, and falls back to 50 MiB automatically on HTTP 413).
If your local `telegram-bot-api` is behind a public-domain reverse proxy, set
`FEEDBOT__OUTPUT__MAX_UPLOAD_BYTES` explicitly (e.g. `2097152000`).

Telegram Bot API requests, including uploads, have a 180-second default timeout.
Set `FEEDBOT__TELEGRAM__REQUEST_TIMEOUT_SECS` to change it.

### Logs

FeedBot uses `INFO` by default. To see detailed FeedBot logs, add
`RUST_LOG=info,feedbot=debug` to `.env` and run
`docker compose up -d --no-deps feedbot`. Follow the output with
`docker compose logs -f feedbot`. Set `FEEDBOT__LOG__FORMAT=json` for JSON logs.

### Credential encryption

Saved logins are encrypted with ChaCha20-Poly1305 using the master key and bound
to their platform and owner. With the auto-generated `data/master.key` the key
sits next to the database, so anyone who can read the data directory can decrypt
the credentials: that setup only protects a leaked database file on its own.
In production pass `FEEDBOT__SECRETS__MASTER_KEY` from a secret store and keep
it out of the data volume. Losing the key makes saved logins unreadable; users
then need to `/login` again.

Local development uses long polling (`telegram.mode = "polling"`). Production can switch to webhook:

```bash
export FEEDBOT__TELEGRAM__MODE=webhook
export FEEDBOT__TELEGRAM__WEBHOOK__PUBLIC_URL=https://example.com
export FEEDBOT__TELEGRAM__WEBHOOK__SECRET_TOKEN=...
```

Static images use the best source the extractor can find. Pixiv uses the original
by default and accepts `+q:regular` for the smaller variant. For YouTube live
covers, the bot picks the largest thumbnail with reported dimensions.

Compatible images are uploaded directly as Telegram photos. FFmpeg scales
oversized dimensions proportionally to a width plus height of at most 10,000
pixels, then compresses further if needed to meet `output.max_photo_bytes`
(up to 10,000,000 bytes). Images with an aspect ratio over 20:1 or that cannot
be converted are sent as original files when they fit `output.max_upload_bytes`.

Posts with more than `output.summary_threshold` items are sent as several albums by default. With `output.overflow = "telegraph"`, a set made only of photos is published as one telegra.ph page instead, and the chat gets the caption plus the page link. Nothing is downloaded or uploaded for such posts. With `+sp` the link preview is turned off.

Telegraph no longer accepts image uploads, so the page links the original image URLs. Hosts that need a Referer or cookie (Pixiv, Bilibili) only show through a proxy host. A post that cannot be shown this way, or a Telegraph error, falls back to albums. The proxy in this example is a third-party service:

```bash
export FEEDBOT__OUTPUT__OVERFLOW=telegraph
export FEEDBOT__TELEGRAPH__IMAGE_PROXIES=i.pximg.net=i.pixiv.re
# Optional: keep every page under one account (otherwise one is created per start)
export FEEDBOT__TELEGRAPH__ACCESS_TOKEN=...
```

## Commands

- `/help` / `/help pixiv` / `/help x` / `/help youtube` — command list, login status, and per-platform `+`/`-` option table (generated from extractor specs). Group help shows global login status. Private help also shows your own login status
- `/login` — choose a platform in a private chat
- `/login pixiv` — private-chat login (PHPSESSID cookie)
- `/login x` — private-chat login (`auth_token` / `ct0` cookie)
- `/login youtube` — private-chat login (YouTube Cookie / Netscape cookies.txt). Aliases: `yt`, `ytb`, `ytbm`
- `/login bili` — private-chat Bilibili QR login. Aliases: `bilibili`, `b站`
- `/login netease` — private-chat NetEase Cloud Music QR login (needs sidecar). Aliases: `ncm`, `163`, `网易云`
- `/accounts` — view global login status in groups and private chats. In private, it also shows your saved personal logins and offers buttons to log out
- `/logout` — in a private chat, choose one of your saved personal logins to remove. Use `/logout <platform>` to remove it directly
- `/login <platform> global` / `/logout <platform> global` — in a private chat, operators listed in `telegram.admin_ids` manage the shared fallback credential
- `/set <platform> [+options]` — view or edit default options. Sending `/set <platform>` opens an interactive inline-button panel to toggle `Enum` / `Flag` defaults or reset overrides; in a private chat this sets your personal defaults, and in a group it sets the group default (group admins only). Personal defaults win over group defaults; `-q` clears a value
- `/sub <link> [+options]` — subscribe the current chat to a user page / channel / playlist / RSS or Atom feed. The first poll syncs the human-readable source title and records existing items; afterwards new items are pushed through the normal link pipeline with the given options. In groups only admins can `/sub` / `/unsub`
  - Subscribable: Pixiv user pages (supports `-ai` / `-r18` filters), YouTube channels / `/shorts` / `/streams` / playlists, NetEase playlists / albums, Bilibili spaces (`space.bilibili.com/{uid}` for all dynamics with optional `-live` / `-fw` filters, `/{uid}/video` for uploads only; video dynamics are pushed as the video, live broadcast dynamics as the live room), X profiles (`x.com/{user}` or `/{user}/media`: the user's own posts with media, no retweets; requires `/login x` by the subscriber first, and polls use that login), and generic **RSS 2.0 / Atom** feeds (`example.com/feed.xml`, `/rss`, GitHub `releases.atom`, RSSHub routes; feed items linking to Pixiv/X/YouTube/Bilibili/NetEase automatically dispatch to the native platform extractor)
- `/subs` / `/unsub <#index | short-id | uuid | link>` — single-message paginated subscription list showing source titles, short IDs, options, and inline toggle/unsubscribe/page buttons; `/unsub` accepts `#1` / `1`, 4+ char short UUID prefix, full UUID, or the source URL
- `/status` — show active Telegram Bot API service, effective upload limit, queue depth, and chat subscription counts
- `/cancel` — leave a pending login and cancel your queued or running jobs in the current chat
- Send a Pixiv, X, YouTube, Bilibili, or NetEase link to extract (common options across platforms: `+sp` spoiler, `+silent` quiet delivery, `+doc` lossless original image file on Pixiv/X/Bilibili, `+a` audio-only `.m4a` on YouTube/Bilibili):
  - `https://www.pixiv.net/artworks/...` (`+q:original|regular`, `+p:1-5`, `+doc`, `-ai`, `-r18`)
  - `https://x.com/{user}/status/{id}` (plus `fxtwitter.com` / `vxtwitter.com` / `fixupx.com` / `fixvx.com`) — media posts, Quote Tweets, `t.co` link expansion, and text-only posts (`+p:1-3`, `+doc`)
  - `https://youtube.com/watch?v=...` / `https://youtube.com/shorts/{id}` / `https://youtu.be/{id}` — video or Shorts (`+q:1080|720|480`, `+a`)
  - `https://music.youtube.com/watch?v=...` — audio with performer, duration, and cover
  - live streams send the cover image with live status; ended VODs send video
  - Bilibili `BV`/`AV` (supports `?p=N` and `+p:1-3` multi-part selection, `+q:1080|720|480`, `+a` DASH audio) / bangumi / live cover / opus & dynamics (`+p:1-5`, `+doc`) / audio / column
  - NetEase song (audio + performer + duration + cover), MV, album/playlist cover + track list

In groups the bot only reacts to links it can handle. Each user may submit
`limits.per_user_per_minute` links per minute.

Age-gated or bot-walled YouTube URLs need `/login youtube`. Bilibili `-101` and NetEase login-gated APIs need the matching `/login`.

## Bilibili downloads

The bot requests 720p by default. Add `+q:1080` to a link for a higher limit or use `/set bilibili +q:1080` to save that preference. The streams Bilibili offers and the upload limit determine the delivered quality.

Set `bilibili.cdn` in `config/default.toml` or `FEEDBOT__BILIBILI__CDN` in the environment. With Docker Compose, put the variable in `.env`.

- `baseUrl` (default) tries the API's primary address first.
- `backupUrl` tries the API's backup addresses first and keeps the primary address as a fallback.
- A named mirror such as `ali`, `cos`, `hw`, `akamai`, or `hk_bcache` tries that CDN first. The bot prefers a matching address supplied by Bilibili and keeps the original address as a fallback.

The setting applies to video and audio downloads. Each stream tries up to three addresses.

## NetEase sidecar

QR login and extraction use the [NetEase Cloud Music API sidecar](https://github.com/NeteaseCloudMusicApiEnhanced/api-enhanced) (Docker image `moefurina/ncm-api`) at `http://127.0.0.1:3000` by default:

```toml
[netease]
api_base = "http://127.0.0.1:3000"
```

If the sidecar is down, the bot reports `未连接网易云 API` rather than treating cookies as expired.

QR login is private-chat only. Scan the PNG, confirm in the app, or send `取消` / `/cancel`.

## Adding a site

1. Create a crate `crates/sites/<name>` (copy a small one such as `pixiv`) implementing `Extractor`: `meta()` (id, name, aliases, examples), `matches()`, optional `rewrite_url()` for host aliases, `present()` for the caption layout, `options()`, optional `auth()`, optional `feed_matches()` / `feed()` for subscriptions. Use the injected `HttpClient` / `Ytdlp` and the helpers in `feedbot-site-common`; do not build your own HTTP client
2. Add it to `[workspace.dependencies]`, to `crates/extractors/Cargo.toml`, and to `ExtractorRegistry::with_sites`
3. If none of the `Present` layouts fits, implement `Caption` in the site and return `Present::Custom`

Do not change the command layer, help text, option parser, credential storage, or cache key logic.
