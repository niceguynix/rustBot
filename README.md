# fambot

A small Discord bot for playing music in voice channels, written in **Rust**. It resolves songs with **yt-dlp**, pipes the audio into **Songbird**, and keeps a per-server track queue.

## What it does

| Command | Behaviour |
|---|---|
| `!play <song>` | Resolves the song (search or direct URL) and joins your voice channel. Plays immediately if nothing is playing, otherwise queues it. Replies with a title/thumbnail embed (plus `🎶 Queued at position N` when it lands behind something); the track-start announcement below covers the "now playing" line. |
| `!pause` | Pauses the current track. |
| `!resume` | Resumes the current track. |
| `!skip` | Skips the current track; the next queued track starts. |
| `!stop` | Stops playback and clears the whole queue. |
| `!disconnect` (aliases `!leave`, `!dc`) | Disconnects the bot from its voice channel and clears the queue; removes the pinned now-playing message and repoints or clears the listening presence. Like the music commands, only a listener in the bot's voice channel may use it. |
| `!queue` | Reports how many tracks are still queued. |
| `!volume <0-200>` | Sets the volume of the current track as a percentage (100 is normal; applies to the current track only). |
| `!loop` | Toggles looping of the current track, or sets it explicitly with `on` / `off`. Looping rewinds the track; because the live yt-dlp stream can't seek backwards, Songbird re-creates it (via the recreate-composer attached in `!play`) so it replays from the start. |
| `!controls` | Posts an interactive **control panel**: title/thumbnail embed with a live progress bar, plus buttons for pause/resume, skip, stop, loop, volume ±10%, and close. Clicking a button performs the action and updates the panel in place. |
| `!nowplaying` (alias `!np`) | Quick readout of the current track — the same title/thumbnail/progress/volume/loop embed as `!controls`, but without the buttons. |
| `!lyrics [song]` | Looks up lyrics on **lrclib.net** (free, no API key). For the current track with timestamped lyrics: posts an Apple Music-style **lyric card** — a 1600×900 JPEG rendered per line (blurred album-art backdrop with rounded art thumbnail, title/artist, highlighted lyric window, progress bar and times) as a plain image attachment with a stop button. The next line's frame is rendered ahead; each line change swaps in the new attachment, and Discord's ThumbHash placeholder (near-identical between frames) covers the load instead of collapsing a blank embed image. The current line is in message state, so a channel/screen remount shows the right frame. Polls handle pauses, forward seeks, backward seeks/loop restarts, track changes and queue drain; if rendering or posting the card fails it falls back to a formatted text embed with the same timed per-line edits. ⏹ button, a new `!lyrics`, or the track changing stops it. With a song name: plain-lyrics lookup for any song (timestamped-only lyrics get shown with times stripped). |
| `!stats` | Session listening stats for the server: songs played, time listened, and top requesters. In-memory — resets on restart. |
| `!ping` (also `!test`) | Sends `pong bruh`. |

- Every track start is announced as **`🎶 Now playing: <title>`** in the channel the music was played from, and a **pinned now-playing message** per server (title, thumbnail, duration, requester) is created on the first track, edited in place as tracks change, and deleted once the queue empties. The pin carries **Skip / Loop / Stop buttons** for listeners.
- While something plays, the bot shows a **listening presence** (`Listening to 🎶 <title>`); it is cleared when the queue drains (or points at another server's track, since presence is bot-wide).
- **Gapless-ish playback**: when a track's duration is known, the next track is preloaded 5 s before the current one ends, so the silence between tracks is near zero.
- All music commands require the user to be **in the voice channel the bot is playing in** — `!ping` and `!stats` work from anywhere.
- Control-panel and now-playing-pin buttons obey the same rule: only listeners in the bot's voice channel can click them (other clickers get an ephemeral notice only they can see).
- `!play` has a **10-second per-user cooldown** (yt-dlp resolution is expensive).
- The bot **auto-disconnects** when the last human listener leaves the voice channel, and announces it in the channel the music was played from.
- If a track cannot finish playing (yt-dlp dies mid-stream — e.g. an HTTP 403 or a removed video), the bot posts a warning in that channel instead of silently moving on.
- On shutdown signals (SIGTERM/SIGINT — what Docker/Dokploy send on redeploys), the bot leaves every voice channel cleanly before exiting.

## Setup

The `Dockerfile` builds `fambot` as `/usr/local/bin/fambot` using a Rust multi-stage build on `debian:bookworm-slim`. The builder puts the cargo registry and target directory in **BuildKit cache mounts** (`RUN --mount=type=cache`), so repeat builds reuse downloaded crates and compiled dependencies: a source-only edit recompiles just the `fambot` crate, and dependencies are only rebuilt when `Cargo.toml`/`Cargo.lock` change. Cache mounts are best-effort — BuildKit's garbage collector can evict them (e.g. after 48h of no builds, or under disk pressure), in which case the next build falls back to a full rebuild. The image is correct either way; caching only affects speed. The runtime image:

- Installs `ffmpeg`, `libopus`, `libssl`, `python3` + venv, and `unzip`.
- Creates a Python venv at `/opt/yt-dlp` with pinned `yt-dlp` (see `ARG YT_DLP_VERSION`) and `yt-dlp-ejs`.
- Installs Deno (needed by `yt-dlp-ejs` for YouTube challenge solving).
- Creates system user `fambot` (uid 10001); the binary runs as that user.
- Creates `/cache` (owned by `fambot`) for the local song cache and sets `YTDLP_CACHE_DIR=/cache`; bind-mount storage over `/cache` to persist it across redeploys (see [Local song cache](#local-song-cache)).
- Lyric-card fonts (Inter subsets, SIL OFL — see `assets/fonts/`) are compiled into the binary, so the runtime image needs no system fonts.

### Prerequisites

- **Discord token** — environment variable `DISCORD_TOKEN` (loaded from `.env` via `dotenv`).
- Optional env var `PREFIX` (default `!`).
- Internet access to search/download songs.
- `yt-dlp` on PATH (baked into the container).

### YouTube bot checks (cookies and yt-dlp options)

On a server/cloud IP YouTube commonly answers `yt-dlp` with `Sign in to confirm you're not a bot`. The reliable fix is giving `yt-dlp` cookies from a signed-in browser account; all options below are applied to both song resolution and the audio download process:

| Env var | Effect |
|---|---|
| `YTDLP_COOKIES_FILE` | Path to a mountable Netscape-format `cookies.txt` (`--cookies`). Prefer a writable mount so `yt-dlp` can refresh it. |
| `YTDLP_COOKIES_B64` | Base64 of `cookies.txt` contents (easiest as a Dokploy/secret env var). Written to a private temp file at startup. |
| `YTDLP_COOKIES` | Raw `cookies.txt` contents (multiline, or single-line with escaped `\n` / `\t`). |
| `YTDLP_PROXY` | Proxy URL passed as `--proxy` (e.g. a residential proxy). |
| `YTDLP_PLAYER_CLIENT` | YouTube player-client override, e.g. `default,-web_embedded`. |
| `YTDLP_EXTRACTOR_ARGS` | Extra `--extractor-args` value. |
| `YTDLP_IPV4` | `1`/`true` to force IPv4 (`-4`); can help when IPv6 ranges are flagged. |
| `YTDLP_CACHE_DIR` | Local audio cache directory (default `./cache`; the Docker image sets `/cache`). Set to `off`/`none`/`disabled` to turn caching off. |
| `YTDLP_CACHE_MAX_MB` | Total cache size cap in MiB (default 2048). When exceeded, the least-recently-played files are evicted first. |

To get cookies on a headless server: open a private/incognito browser window, sign in to YouTube (a throwaway account is safer than your personal one), export `cookies.txt` in Netscape format with a browser extension, then close the window without signing out. Keep the file fresh — YouTube rotates cookies and they expire, so if the bot check returns, export new cookies and update the secret. Base64-encode for `YTDLP_COOKIES_B64`, e.g. `base64 < cookies.txt | tr -d '\n'`.

### Local song cache

Songs are cached locally so repeat plays are instant (`src/cache.rs`). The first play of a song streams live from `yt-dlp` as usual, while its audio is saved to disk alongside playback; once the track finishes cleanly the file is finalized. The next play of the same song reads straight from the file — no download, instant start, and a seekable source, so looping and seeking work natively. Songs are keyed by YouTube video ID (any `watch`/`shorts`/`youtu.be` domain maps to the same key) or, for other sites, by a stable hash of the URL. Incomplete downloads (skipped/stopped tracks) are discarded, stale partial files are cleared at startup, and the cache is capped by `YTDLP_CACHE_MAX_MB` with least-recently-played eviction. The Docker image caches under `/cache` (directory created, owned by `fambot`), so an unmounted container still works — but the cache is wiped on redeploys. Mount storage over `/cache` to persist it. **On ZimaOS**, follow the app-data convention: map host `/DATA/AppData/fambot/cache` to container `/cache`, and make the host folder writable by the fambot uid:

```bash
sudo mkdir -p /DATA/AppData/fambot/cache
sudo chown -R 10001:10001 /DATA/AppData/fambot
```

In the app's volume settings, map `/DATA/AppData/fambot/cache` → `/cache`; no `YTDLP_CACHE_DIR` override is needed since the image already points at `/cache`. On other platforms, any mounted volume works.

### Logging

Logs are structured `tracing` output, defaulting to `INFO`. The two chattiest dependencies — `serenity` (gateway/shard plumbing) and `songbird` (runner internals, config dumps, event chatter) — default to `WARN`, so the log stream shows fambot's own events (login, voice join, enqueue, playback actions, auto-disconnect) plus any warnings or errors. Override with `RUST_LOG`: e.g. `RUST_LOG=debug` for track-level details, or `RUST_LOG=fambot=debug,serenity=info` for targeted output. `yt-dlp` runs with `--quiet`, so its progress chatter stays out of the logs while real warnings/errors still surface.

### Build and run

```bash
cargo build --locked --release
fambot
```

A `pre-push` git hook enforces `cargo fmt`. Enable it once per clone:

```bash
git config core.hooksPath hooks
```

## How it works (brief)

1. **Entry point** (`src/main.rs`) loads `.env` with `dotenv`, reads `DISCORD_TOKEN`, builds the Poise client (`src/bot.rs`) and starts it.
2. **`!play`** (`src/commands/play.rs`, `src/ytdlp.rs`): defers the slash interaction (Discord requires an ack within 3 s), resolves the song via songbird's `YoutubeDl` source (search or URL) for metadata, spawns `yt-dlp` and pipes its stdout into Songbird through a wrapper that watches the process exit status (so mid-stream failures get reported), joins your voice channel, and enqueues the audio into songbird's **built-in per-guild `TrackQueue`** (the `builtin-queue` feature) — it plays immediately if idle, or after the current track finishes. Replies with an edited deferred message carrying the embed. Both `yt-dlp` invocations receive the shared env-configured options from `src/ytdlp.rs` (cookies, proxy, player client, IPv4); a YouTube bot check is reported in Discord with a hint to configure cookies. The streamed audio is tee'd into the local cache (`src/cache.rs`) while it plays, so the next play of the song starts instantly from disk; a cached song plays without spawning `yt-dlp` at all.
3. **Queue controls** (`src/commands/music.rs`): `pause`/`resume`/`skip`/`stop`/`queue`/`volume` fetch the guild's `TrackQueue` via `songbird.get(guild_id)` and act on it, after checking the caller is in the bot's voice channel (so bystanders can't control playback). Track state lives entirely inside songbird — the bot keeps no separate track map.
4. **Control panel** (`src/commands/controls.rs`): `!controls` renders an embed + button rows from the current track's state (`TrackHandle::get_info`) and attached metadata (`TrackHandle::data`). Button clicks arrive as component interactions, are filtered by custom-id prefix in the event handler (`src/bot.rs`), act on the queue, and edit the panel message in place.
5. **Track lifecycle** (`src/track_events.rs`): every track carries songbird event handlers (attached *before* enqueue, so the first track is caught too) for `TrackEvent::Play`/`End`. On start: channel announcement, pinned-message refresh (with Skip/Loop/Stop buttons), listening presence, and a session-stats increment. On end: once the queue has drained, pin deletion and presence cleanup. The handlers only spawn work onto the tokio runtime — songbird's event thread also advances the queue and must never block on HTTP.
6. **Lyrics** (`src/commands/lyrics.rs`, `src/lyrics_card.rs`): `!lyrics` searches lrclib.net (free, no API key; a descriptive `User-Agent` is required) by the current track's title, falling back to a cleaned title when YouTube-style junk ("(Official Video)") finds nothing, and prefers a timestamped record when one exists. LRC lines are parsed (multi-tag lines and `[offset:]` global shifts included). Live sync renders the Apple Music-style card in-process (`image` + `ab_glyph`, 1600×900 blurred art backdrop + rounded thumbnail + title/artist + lyric window/progress) as one static JPEG frame per line and posts it as a plain image attachment with a small status caption and the stop button (the card image itself carries the full unified layout). The sync task renders the next line's frame ahead in memory and replaces the attachment when the line changes; because Discord knows the attachment's dimensions up front and paints its ThumbHash placeholder (nearly identical across consecutive frames) while loading, the card does not collapse to a blank embed image. The current line is tracked in message state, so channel/screen remounts show the right frame. Each edit is fired a measured Discord round-trip *before* the line's timestamp (a moving average of recent edit times), catches up on forward seeks, rebuilds on backward seeks/loop restarts, skips edits while paused, and marks the message ended (caption updated, button removed) when the track changes, the queue drains, or the ⏹ button is clicked. If rendering or posting the card fails it falls back to the plain text embed with the same timed per-line edits.
7. **Auto-disconnect** (`src/bot.rs`): a Poise `event_handler` watches `VOICE_STATE_UPDATE`; when no humans remain in the bot's channel, it calls `songbird.remove(guild_id)` to disconnect and drop the queue.
8. Intents: `non_privileged() | MESSAGE_CONTENT | GUILD_VOICE_STATES`.

## Files

- `src/main.rs` — entry point.
- `src/bot.rs` — Poise framework builder, intents, event handler (auto-disconnect), `Data` wiring.
- `src/modals/mod.rs` — `Context`, `Error`, `Data`.
- `src/commands/mod.rs` — re-exports the command modules.
- `src/commands/play.rs` — `!play`.
- `src/ytdlp.rs` — shared `yt-dlp` options/env config (cookies, proxy, player client, IPv4).
- `src/cache.rs` — local audio cache: tee-while-streaming, finalize-on-clean-end, size-capped LRU eviction, YouTube-ID/URL-hash keys.
- `src/commands/controls.rs` — `!controls` panel, track metadata, button-click handling (panel, now-playing pin, lyrics).
- `src/commands/music.rs` — `!pause`, `!resume`, `!skip`, `!stop`, `!queue`, `!volume`, `!loop`, `!disconnect`.
- `src/commands/nowplaying.rs` — `!nowplaying`: current-track readout (shares the track embed with `!controls`).
- `src/commands/lyrics.rs` — `!lyrics`: lrclib lookup, LRC parsing, live-synced message.
- `src/lyrics_card.rs` — Apple Music-style lyric card frame renderer (1600×900 JPEG).
- `src/commands/stats.rs` — `!stats`: session listening stats.
- `src/commands/test.rs` — `!ping`.
- `src/track_events.rs` — track start/end observers: announcements, pinned now-playing message, listening presence, session stats.
- `Dockerfile` — multi-stage build.
- `hooks/pre-push` — rustfmt gate for pushes (`git config core.hooksPath hooks`).
- `.dockerignore` / `.gitignore` — excludes `.git`, `.env`, logs, `target`.