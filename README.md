# fambot

A small Discord bot for **Songbird** (a music streaming API) and Discord voice channels, written in **Rust**. It lets a user search/play/download songs and control playback (pause, resume, stop) within a Discord voice channel.

## What it does

| Command | Behaviour |
|---|---|
| `:play <song>` | Searches (or downloads) the song, joins the requested voice channel, stops the current track, and plays the new one. Shows `🎶 Now playing: <page_url>`. |
| `:ping` (also `:test`) | Sends `pong bruh` to the server. |
| `:pause` | Pauses the currently playing track. |
| `:resume` | Resumes the currently playing track. |
| `:stop` | Stops the currently playing track and removes it from `active_tracks`. |

All commands require the user to be **in a voice channel** in order to work — except `:ping`, which works from anywhere.

## Setup

The `Dockerfile` builds `fambot` as `/usr/local/bin/fambot` using a Rust multi-threaded `rust:1-bookworm` image. The container:

- Installs `libopus-dev`, `libssl-dev`, `pkg-config`, `build-essential`, `ffmpeg`, `python3`, `python3-venv`.
- Creates a Python venv at `/opt/yt-dlp` and installs `yt-dlp==2026.12.06` and `yt-dlp-ejs`.
- Symlinks `/opt/yt-dlp/bin/yt-dlp` to `/usr/local/bin/yt-dlp`.
- Creates system user `fambot` (uid 10001) so the binary runs as that user.
- Copies the built release binary to `/usr/local/bin/fambot`.

### Prerequisites

- **Discord token** in the file `.env` (environment variable `DISCORD_TOKEN`) — e.g. `DISCORD_TOKEN=...`.
- Optional env var `PREFIX` (default: `!`); e.g. `PREFIX=my_prefix`.
- Internet access to search/download the song.
- yt-dlp (version `2026.12.06`, from the venv) — baked into the container.

### Build and run

```bash
cd /Users/manoj/dev/me/rustBot
cargo build --locked --release
fambot
```

`fambot` listens for `:play <song>`, `:ping`, `:pause`, `:resume`, `:stop` on Discord.

## How it works (brief)

1. **Entry point** loads `DISCORD_TOKEN` with `dotenv`, creates the Poise client (`poise::serenity_prelude::Client`) and starts the Discord server session.
2. **`:play`** resolves the song via yt-dlp (`--no-playlist --no-progress -f "ba[abr>0][vcodec=none]/best" -o - <page_url>`), pipes the audio to Songbird, joins the user's voice channel with `handler.join(channel_id)`, stops the old track, plays the new one, and sends an embed reply.
3. **Ping / channel check** — `ctx.guild().voice_states.get(author_id).channel_id` determines whether the user is in a voice channel. If not, `:play` replies *“You need to be in a voice channel first.”*
4. Intents: `non_privileged() | MESSAGE_CONTENT | GUILD_VOICE_STATES`.

## Recent commits (Dec 2026)

- `52cc623` — Add Docker deployment and music controls.
- `78b88a3` — Use current stable Rust for Docker builds.
- `9d65150` — **Pipe yt-dlp audio into playback** (runs yt-dlp via stdout to Songbird; avoids double stream lookup in the Dokploy container).

## Commands (Rust `#[poise::command]`)

- `:play` — song title or URL
- `:ping` — prefix command → "pong bruh"
- `:pause` — pause track
- `:resume` — resume track
- `:stop` — stop track

## Contacts & files

- `src/main.rs` — entry point.
- `src/bot.rs` — Poise framework builder, intents, and `Data` struct.
- `src/commands/mod.rs` — re-exports `music`, `play`, `test`.
- `src/commands/play.rs` — `:play`.
- `src/commands/music.rs` — `:pause`, `:resume`, `:stop`.
- `src/commands/test.rs` — `:ping`.
- `src/modals/mod.rs` — `Context`, `Error`, `ActiveTrack`, `Data`.
- `Dockerfile` — builds the binary.
- `.dockerignore` — excludes `.git`, `.env`, logs, target.
- `.gitignore` — excludes `/target`, `.env`, `.idea/`.
