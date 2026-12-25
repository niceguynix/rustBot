# fambot

A small Discord bot for playing music in voice channels, written in **Rust**. It resolves songs with **yt-dlp**, pipes the audio into **Songbird**, and keeps a per-server track queue.

## What it does

| Command | Behaviour |
|---|---|
| `!play <song>` | Resolves the song (search or direct URL) and joins your voice channel. Plays immediately if nothing is playing, otherwise queues it. Replies `🎶 Now playing: <url>` or `🎶 Queued at position N`, with a title/thumbnail embed. |
| `!pause` | Pauses the current track. |
| `!resume` | Resumes the current track. |
| `!skip` | Skips the current track; the next queued track starts. |
| `!stop` | Stops playback and clears the whole queue. |
| `!queue` | Reports how many tracks are still queued. |
| `!ping` (also `!test`) | Sends `pong bruh`. |

- All commands require the user to be **in a voice channel** — except `!ping`, which works from anywhere.
- `!play` has a **10-second per-user cooldown** (yt-dlp resolution is expensive).
- The bot **auto-disconnects** when the last human listener leaves the voice channel.

## Setup

The `Dockerfile` builds `fambot` as `/usr/local/bin/fambot` using a Rust multi-stage build on `debian:bookworm-slim`. The builder puts the cargo registry and target directory in **BuildKit cache mounts** (`RUN --mount=type=cache`), so repeat builds reuse downloaded crates and compiled dependencies: a source-only edit recompiles just the `fambot` crate, and dependencies are only rebuilt when `Cargo.toml`/`Cargo.lock` change. Cache mounts are best-effort — BuildKit's garbage collector can evict them (e.g. after 48h of no builds, or under disk pressure), in which case the next build falls back to a full rebuild. The image is correct either way; caching only affects speed. The runtime image:

- Installs `ffmpeg`, `libopus`, `libssl`, `python3` + venv, and `unzip`.
- Creates a Python venv at `/opt/yt-dlp` with pinned `yt-dlp` (see `ARG YT_DLP_VERSION`) and `yt-dlp-ejs`.
- Installs Deno (needed by `yt-dlp-ejs` for YouTube challenge solving).
- Creates system user `fambot` (uid 10001); the binary runs as that user.

### Prerequisites

- **Discord token** — environment variable `DISCORD_TOKEN` (loaded from `.env` via `dotenv`).
- Optional env var `PREFIX` (default `!`).
- Internet access to search/download songs.
- `yt-dlp` on PATH (baked into the container).

### Logging

Logs are structured `tracing` output, defaulting to `INFO`. The two chattiest dependencies — `serenity` (gateway/shard plumbing) and `songbird` (runner internals, config dumps, event chatter) — default to `WARN`, so the log stream shows fambot's own events (login, voice join, enqueue, playback actions, auto-disconnect) plus any warnings or errors. Override with `RUST_LOG`: e.g. `RUST_LOG=debug` for track-level details, or `RUST_LOG=fambot=debug,serenity=info` for targeted output. `yt-dlp` runs with `--quiet`, so its progress chatter stays out of the logs while real warnings/errors still surface.

### Build and run

```bash
cargo build --locked --release
fambot
```

## How it works (brief)

1. **Entry point** (`src/main.rs`) loads `.env` with `dotenv`, reads `DISCORD_TOKEN`, builds the Poise client (`src/bot.rs`) and starts it.
2. **`!play`** (`src/commands/play.rs`): defers the slash interaction (Discord requires an ack within 3 s), resolves the song via songbird's `YoutubeDl` source (search or URL) for metadata, spawns `yt-dlp` and pipes its stdout into Songbird, joins your voice channel, and enqueues the audio into songbird's **built-in per-guild `TrackQueue`** (the `builtin-queue` feature) — it plays immediately if idle, or after the current track finishes. Replies with an edited deferred message carrying the embed.
3. **Queue controls** (`src/commands/music.rs`): `pause`/`resume`/`skip`/`stop`/`queue` fetch the guild's `TrackQueue` via `songbird.get(guild_id)` and act on it. Track state lives entirely inside songbird — the bot keeps no separate track map.
4. **Auto-disconnect** (`src/bot.rs`): a Poise `event_handler` watches `VOICE_STATE_UPDATE`; when no humans remain in the bot's channel, it calls `songbird.remove(guild_id)` to disconnect and drop the queue.
5. Intents: `non_privileged() | MESSAGE_CONTENT | GUILD_VOICE_STATES`.

## Files

- `src/main.rs` — entry point.
- `src/bot.rs` — Poise framework builder, intents, event handler (auto-disconnect), `Data` wiring.
- `src/modals/mod.rs` — `Context`, `Error`, `Data`.
- `src/commands/mod.rs` — re-exports `music`, `play`, `test`.
- `src/commands/play.rs` — `!play`.
- `src/commands/music.rs` — `!pause`, `!resume`, `!skip`, `!stop`, `!queue`.
- `src/commands/test.rs` — `!ping`.
- `Dockerfile` — multi-stage build.
- `.dockerignore` / `.gitignore` — excludes `.git`, `.env`, logs, `target`.