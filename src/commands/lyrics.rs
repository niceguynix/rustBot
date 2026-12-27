//! `!lyrics`: time-synced lyrics for what is playing — or for a song you name.
//!
//! Lyrics come from **lrclib.net**, a free open lyrics database (no API key;
//! a descriptive `User-Agent` is required). Its `/api/search` endpoint matches
//! on title alone, which is all we carry per track. When the record has LRC
//! (timestamped) lyrics and the song is the current track, live sync follows
//! playback with a palette-themed embed. Album art supplies the accent and a
//! single attached gradient banner; line changes edit the text while keeping
//! that image attachment. A background task watches for pauses, seeks/loop
//! restarts, track changes, queue drain, the ⏹ button, or a new `!lyrics`; it
//! fires each edit a measured Discord round-trip before the line timestamp.

use std::collections::HashMap;
use std::io::Cursor;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use image::{ImageBuffer, ImageFormat, Rgba};
use poise::serenity_prelude::{
    ChannelId, CreateAttachment, CreateEmbed, CreateEmbedAuthor, CreateEmbedFooter, CreateMessage,
    EditMessage, GuildId, Http, MessageId,
};
use songbird::tracks::{PlayMode, TrackHandle};

use crate::commands::controls::{self, TrackMeta, fmt_time};
use crate::commands::music::guild_queue;
use crate::modals::{Context, Data, Error};

/// lrclib.net base URL.
const LRCLIB: &str = "https://lrclib.net";
/// lrclib requires clients to identify themselves; identified clients get a
/// higher rate limit (~90 req/min/IP).
const USER_AGENT: &str = concat!(
    "fambot/",
    env!("CARGO_PKG_VERSION"),
    " (https://github.com/niceguynix/rustBot)"
);
/// Longest gap between sync checks: bounds how long a track change, queue
/// drain or stop flag can go unnoticed.
const MAX_POLL: Duration = Duration::from_secs(3);
/// Shortest gap between sync checks (keeps polling alive during silent
/// intros and pauses).
const MIN_POLL: Duration = Duration::from_millis(500);
/// Seed estimate of a Discord edit round-trip, before real measurements come
/// in. The next edit is fired this much *before* a line's timestamp, so the
/// edit lands on the boundary instead of after it.
const EDIT_LATENCY_SEED: Duration = Duration::from_millis(250);
/// Fire the pre-emptive edit this close to a line's timestamp; covers timing
/// jitter and keeps the edit from landing too early when playback lags.
const CLOSE_SLACK: Duration = Duration::from_millis(500);
/// A position drop bigger than this means the track was seeked backwards
/// (e.g. songbird restarted a looped track), so the lyric window must snap
/// back to the true line instead of waiting for the next forward boundary.
const SEEK_BACK_SLACK: Duration = Duration::from_secs(1);
/// Plain-lyrics messages are capped below Discord's 2000-char message limit.
const PLAIN_LIMIT: usize = 1900;
/// One static banner is kept on the message while the lyric text is edited.
const THEME_BANNER_FILENAME: &str = "lyrics-theme.png";
const DIVIDER: &str = "──────────────";

#[derive(Clone)]
struct LyricsTheme {
    accent: u32,
    banner: Vec<u8>,
}

impl LyricsTheme {
    fn from_art(bytes: Option<&[u8]>) -> Self {
        let colors = bytes
            .and_then(palette_from_art)
            .unwrap_or([0x58c8bd, 0x6573d8, 0x342b52]);
        let banner = gradient_banner(colors);
        Self {
            accent: colors[0],
            banner,
        }
    }
}

fn palette_from_art(bytes: &[u8]) -> Option<[u32; 3]> {
    let art = image::load_from_memory(bytes)
        .ok()?
        .thumbnail(48, 48)
        .to_rgb8();
    let mut bins: HashMap<u16, (u32, u32, u32, u32)> = HashMap::new();
    for pixel in art.pixels() {
        let [r, g, b] = pixel.0;
        let max = r.max(g).max(b);
        let min = r.min(g).min(b);
        if max < 38 || max - min < 22 {
            continue;
        }
        let key = ((r as u16 >> 4) << 8) | ((g as u16 >> 4) << 4) | (b as u16 >> 4);
        let bin = bins.entry(key).or_default();
        bin.0 += 1;
        bin.1 += r as u32;
        bin.2 += g as u32;
        bin.3 += b as u32;
    }
    let mut candidates: Vec<(u32, u32)> = bins
        .values()
        .map(|(count, r, g, b)| {
            let color = ((*r / *count) << 16) | ((*g / *count) << 8) | (*b / *count);
            let red = (color >> 16) & 255;
            let green = (color >> 8) & 255;
            let blue = color & 255;
            let saturation = red.max(green).max(blue) - red.min(green).min(blue);
            (color, *count * (96 + saturation))
        })
        .collect();
    candidates.sort_by_key(|(_, score)| std::cmp::Reverse(*score));
    let first = candidates.first()?.0;
    let distance = |a: u32, b: u32| {
        let dr = ((a >> 16) & 255) as i32 - ((b >> 16) & 255) as i32;
        let dg = ((a >> 8) & 255) as i32 - ((b >> 8) & 255) as i32;
        let db = (a & 255) as i32 - (b & 255) as i32;
        dr * dr + dg * dg + db * db
    };
    let second = candidates
        .iter()
        .find(|(color, _)| distance(*color, first) > 7_500)
        .map_or(0x6573d8, |(color, _)| *color);
    let third = candidates
        .iter()
        .find(|(color, _)| distance(*color, first) > 20_000 && distance(*color, second) > 12_000)
        .map_or(darken_color(first, 0.48), |(color, _)| *color);
    Some([first, second, third])
}

fn darken_color(color: u32, amount: f32) -> u32 {
    let channel = |shift: u32| (((color >> shift) & 255u32) as f32 * amount) as u32;
    (channel(16) << 16) | (channel(8) << 8) | channel(0)
}

fn gradient_banner(colors: [u32; 3]) -> Vec<u8> {
    const WIDTH: u32 = 960;
    const HEIGHT: u32 = 104;
    let channel = |color: u32, shift: u32| ((color >> shift) & 255u32) as f32;
    let image = ImageBuffer::from_fn(WIDTH, HEIGHT, |x, y| {
        let t = x as f32 / (WIDTH - 1) as f32;
        let (left, right, local_t) = if t < 0.58 {
            (colors[0], colors[1], t / 0.58)
        } else {
            (colors[1], colors[2], (t - 0.58) / 0.42)
        };
        let vertical = 0.8 + 0.2 * (1.0 - y as f32 / (HEIGHT - 1) as f32);
        let mix = |shift| {
            let a = channel(left, shift);
            let b = channel(right, shift);
            (a + (b - a) * local_t) * vertical
        };
        Rgba([
            mix(16).clamp(0.0, 255.0) as u8,
            mix(8).clamp(0.0, 255.0) as u8,
            mix(0).clamp(0.0, 255.0) as u8,
            255,
        ])
    });
    let mut cursor = Cursor::new(Vec::new());
    if image::DynamicImage::ImageRgba8(image)
        .write_to(&mut cursor, ImageFormat::Png)
        .is_ok()
    {
        cursor.into_inner()
    } else {
        Vec::new()
    }
}

/// One lrclib record, reduced to the fields we render.
#[derive(Clone)]
struct LyricsRecord {
    track_name: String,
    artist_name: Option<String>,
    instrumental: bool,
    plain_lyrics: Option<String>,
    synced_lyrics: Option<String>,
}

fn parse_record(value: &serde_json::Value) -> Option<LyricsRecord> {
    Some(LyricsRecord {
        track_name: value.get("trackName")?.as_str()?.to_owned(),
        artist_name: value
            .get("artistName")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        instrumental: value
            .get("instrumental")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        plain_lyrics: value
            .get("plainLyrics")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        synced_lyrics: value
            .get("syncedLyrics")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
    })
}

/// Searches lrclib for a song title. Errors are friendly strings for the user.
async fn search_lyrics(data: &Data, query: &str) -> Result<Vec<LyricsRecord>, String> {
    // `parse_with_params` encodes the query properly.
    let url = reqwest::Url::parse_with_params(&format!("{LRCLIB}/api/search"), &[("q", query)])
        .map_err(|error| format!("bad lyrics URL: {error}"))?;

    let response = data
        .http_client
        .get(url)
        .header("User-Agent", USER_AGENT)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|error| format!("lyrics request failed: {error}"))?;

    match response.status().as_u16() {
        200 => {}
        429 => {
            return Err("The lyrics service is busy right now — try again in a minute.".to_owned());
        }
        other => return Err(format!("The lyrics service returned status {other}.")),
    }

    // Parse manually: reqwest's `json()` helper would need its `json` feature,
    // which we don't enable (serde_json is already a dependency of the tree).
    let text = response
        .text()
        .await
        .map_err(|error| format!("could not read the lyrics response: {error}"))?;
    let body: serde_json::Value = serde_json::from_str(&text)
        .map_err(|error| format!("unexpected lyrics response: {error}"))?;
    let records = body
        .as_array()
        .ok_or_else(|| "unexpected lyrics response".to_owned())?
        .iter()
        .filter_map(parse_record)
        .collect();
    Ok(records)
}

/// Strips trailing bracketed junk from a title ("Song (Official Video)" →
/// "Song"), used as a fallback search query when the raw title finds nothing.
fn clean_title(title: &str) -> String {
    let mut cleaned = title.trim().to_owned();
    loop {
        if !(cleaned.ends_with(')') || cleaned.ends_with(']')) {
            break;
        }
        let open = cleaned.rfind('(').or_else(|| cleaned.rfind('['));
        let Some(open) = open else { break };
        let head = cleaned.get(..open).map(str::trim_end).unwrap_or("");
        if head.is_empty() {
            break;
        }
        cleaned = head.to_owned();
    }
    cleaned
}

/// Parses LRC text into (timestamp, line) pairs, sorted by time.
///
/// - Multi-tag lines (`[01:00][02:30]chorus`) produce one entry per tag, so
///   every occurrence keeps its own time.
/// - A global `[offset:±ms]` tag shifts all timestamps; per the LRC convention
///   a positive offset makes lyrics appear *sooner*.
/// - Exact duplicates (same time and text) are collapsed.
fn parse_lrc(lrc: &str) -> Vec<(Duration, String)> {
    let mut offset_ms: i64 = 0;
    let mut lines: Vec<(Duration, String)> = vec![];
    for raw in lrc.lines() {
        let mut rest = raw.trim();
        let mut times: Vec<Duration> = vec![];
        // Consume leading `[...]` tags: timestamp tags parse into times;
        // metadata tags ([ar:...], [offset:...], ...) are handled or ignored.
        while let Some(inner) = rest.strip_prefix('[') {
            let Some(close) = inner.find(']') else {
                break;
            };
            let tag = &inner[..close];
            if tag
                .get(..6)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("offset"))
            {
                let value = tag
                    .get(6..)
                    .unwrap_or("")
                    .trim_start_matches([':', '='])
                    .trim();
                if let Ok(ms) = value.parse::<i64>() {
                    offset_ms = ms;
                }
            } else if let Some(seconds) = parse_lrc_tag(tag) {
                times.push(seconds);
            }
            rest = inner[close + 1..].trim_start();
        }
        let text = rest.trim();
        if text.is_empty() {
            continue;
        }
        for at in times {
            lines.push((at, text.to_owned()));
        }
    }

    // Apply the global offset: positive shifts lyrics sooner (timestamps go
    // earlier), negative shifts them later.
    if offset_ms != 0 {
        for (at, _) in &mut lines {
            *at = if offset_ms > 0 {
                at.saturating_sub(Duration::from_millis(offset_ms as u64))
            } else {
                *at + Duration::from_millis((-offset_ms) as u64)
            };
        }
    }

    lines.sort_by_key(|(at, _)| *at);

    // Collapse exact duplicates (same time and text), e.g. `[01:00][01:00]`.
    let mut deduped: Vec<(Duration, String)> = Vec::with_capacity(lines.len());
    for line in lines {
        if deduped
            .last()
            .is_none_or(|(last_at, last_text)| *last_at != line.0 || *last_text != line.1)
        {
            deduped.push(line);
        }
    }
    deduped
}

/// Parses one LRC timestamp tag (`mm:ss`, `mm:ss.xx`, `mm:ss.xxx`) into a
/// duration.
fn parse_lrc_tag(tag: &str) -> Option<Duration> {
    let mut parts = tag.split(':');
    let minutes: f64 = parts.next()?.parse().ok()?;
    let seconds: f64 = parts.next()?.parse().ok()?;
    if minutes < 0.0 || !seconds.is_finite() || seconds < 0.0 {
        return None;
    }
    Some(Duration::from_secs_f64(minutes * 60.0 + seconds))
}

/// Index of the line playing at `position`: the last line whose timestamp is
/// at or before it. `None` while the intro hasn't reached the first line.
fn line_index(lines: &[(Duration, String)], position: Duration) -> Option<usize> {
    lines
        .partition_point(|(at, _)| *at <= position)
        .checked_sub(1)
}

/// The lyrics embed: artist, a divider, the lyric window around the current
/// line (previous dimmed, current bold, next two plain), and a progress bar
/// with elapsed/total time. `live` picks the footer ("updating live" vs the
/// end-of-sync note).
fn lyrics_embed(
    record: &LyricsRecord,
    theme: &LyricsTheme,
    thumbnail: Option<&str>,
    lines: &[(Duration, String)],
    index: Option<usize>,
    position: Duration,
    total: Option<Duration>,
    page_url: Option<&str>,
    live: bool,
) -> CreateEmbed {
    let mut description = String::new();
    if let Some(artist) = &record.artist_name {
        description.push_str(&format!("*{artist}*\n\n"));
    }

    match index {
        // Previous line (dimmed), current line (bold), next two lines.
        Some(index) => {
            if let Some((_, previous)) = index.checked_sub(1).and_then(|i| lines.get(i)) {
                description.push_str(&format!("*{previous}*\n"));
            }
            if let Some((_, current)) = lines.get(index) {
                description.push_str(&format!("✦ **{current}**\n"));
            }
            for (_, text) in lines.get((index + 1)..).unwrap_or(&[]).iter().take(2) {
                description.push_str(text);
                description.push('\n');
            }
        }
        // Intro: nothing has started yet — show the opening lines, all dimmed.
        None => {
            for (_, text) in lines.iter().take(3) {
                description.push_str(&format!("*{text}*\n"));
            }
        }
    }

    // Progress line: bar + elapsed/total when the duration is known.
    match total {
        Some(total) => {
            description.push_str(&format!(
                "\n{}  `{} / {}`",
                controls::progress_bar(position, total),
                fmt_time(position),
                fmt_time(total)
            ));
        }
        None => {
            description.push_str(&format!("\n`⏱ {}`", fmt_time(position)));
        }
    }

    let mut embed = CreateEmbed::new()
        .author(CreateEmbedAuthor::new("NOW PLAYING"))
        .title(record.track_name.clone())
        .description(description)
        .color(theme.accent)
        .image(format!("attachment://{THEME_BANNER_FILENAME}"))
        .footer(CreateEmbedFooter::new(if live {
            "LRCLIB.NET  ·  LIVE SYNC"
        } else {
            "LRCLIB.NET  ·  SYNC ENDED"
        }));
    if let Some(thumbnail) = thumbnail {
        embed = embed.thumbnail(thumbnail);
    }
    if let Some(url) = page_url {
        embed = embed.url(url);
    }
    embed
}

/// The lyrics message's stop button: `fambot:lyrics:stop`.
fn stop_button() -> Vec<poise::serenity_prelude::CreateActionRow> {
    vec![poise::serenity_prelude::CreateActionRow::Buttons(vec![
        controls::button(
            "lyrics:stop",
            "Stop updates",
            "⏹️",
            poise::serenity_prelude::ButtonStyle::Secondary,
        ),
    ])]
}

/// Downloads album art and builds one palette-matched banner for the embed.
/// The banner is attached only once and retained by every text update.
async fn build_lyrics_theme(data: &Data, thumbnail: Option<&str>) -> LyricsTheme {
    let art = if let Some(url) = thumbnail {
        match data
            .http_client
            .get(url)
            .timeout(Duration::from_secs(10))
            .send()
            .await
        {
            Ok(response) if response.status().is_success() => {
                response.bytes().await.ok().map(|bytes| bytes.to_vec())
            }
            Ok(response) => {
                tracing::warn!(status = %response.status(), "album art download failed; using default lyrics palette");
                None
            }
            Err(error) => {
                tracing::warn!(%error, "album art download failed; using default lyrics palette");
                None
            }
        }
    } else {
        None
    };
    match tokio::task::spawn_blocking(move || LyricsTheme::from_art(art.as_deref())).await {
        Ok(theme) => theme,
        Err(error) => {
            tracing::warn!(%error, "lyrics theme task failed; using default palette");
            LyricsTheme::from_art(None)
        }
    }
}

/// Removes this task's stop flag when it exits, unless a newer `!lyrics`
/// already installed its own flag for the guild.
async fn finish_sync(data: &Data, guild_id: GuildId, stop: &Arc<AtomicBool>) {
    let mut map = data.lyrics.lock().await;
    if map
        .get(&guild_id)
        .is_some_and(|current| Arc::ptr_eq(current, stop))
    {
        map.remove(&guild_id);
    }
}

#[poise::command(slash_command, prefix_command)]
pub async fn lyrics(
    ctx: Context<'_>,
    #[description = "Song to look up (default: what's playing)"] song: Option<String>,
) -> Result<(), Error> {
    let data = ctx.data().clone();
    let guild_id = ctx.guild_id();

    // What to look up: the named song, or the current track — the latter is
    // listener-checked (you must be in the voice channel).
    let (current, title): (Option<TrackHandle>, String) = match song {
        Some(song) => (None, song),
        None => {
            let queue = match guild_queue(&ctx).await {
                Ok(queue) => queue,
                Err(message) => {
                    ctx.say(message).await?;
                    return Ok(());
                }
            };
            match queue.current() {
                Some(track) => {
                    let title = track.data::<TrackMeta>().title.clone();
                    (Some(track), title)
                }
                None => {
                    ctx.say("Nothing is playing right now.").await?;
                    return Ok(());
                }
            }
        }
    };

    // Search by the raw title first; YouTube-style junk ("(Official Video)")
    // gets a cleaned second chance.
    let mut records = match search_lyrics(&data, &title).await {
        Ok(records) => records,
        Err(message) => {
            ctx.say(message).await?;
            return Ok(());
        }
    };
    if records.is_empty() {
        let cleaned = clean_title(&title);
        if cleaned != title {
            records = match search_lyrics(&data, &cleaned).await {
                Ok(records) => records,
                Err(message) => {
                    ctx.say(message).await?;
                    return Ok(());
                }
            };
        }
    }

    // Pick the best record: for live sync, prefer one with timestamped lyrics
    // (lrclib's ranking is loose), else the first non-instrumental match.
    let record = if current.is_some() {
        records
            .iter()
            .find(|r| !r.instrumental && r.synced_lyrics.is_some())
            .cloned()
    } else {
        None
    }
    .or_else(|| records.iter().find(|r| !r.instrumental).cloned())
    .or_else(|| records.first().cloned());

    let Some(record) = record else {
        ctx.say(format!("🔍 No lyrics found for **{title}**."))
            .await?;
        return Ok(());
    };
    if record.instrumental {
        ctx.say("🎼 That track is instrumental — no lyrics.")
            .await?;
        return Ok(());
    }

    let synced = record
        .synced_lyrics
        .as_deref()
        .map(parse_lrc)
        .filter(|lines| !lines.is_empty());

    // Live sync needs the current track (to follow its position) and a server.
    if let (Some(track), Some(lines)) = (&current, synced.as_ref()) {
        let Some(guild_id) = guild_id else {
            ctx.say("This command only works in a server.").await?;
            return Ok(());
        };
        live_lyrics(&ctx, &data, guild_id, track, &record, lines.clone()).await?;
        return Ok(());
    }

    // Plain lyrics: the record's plain text, or the synced lyrics with their
    // timestamps stripped (better than refusing to show anything).
    let plain = record
        .plain_lyrics
        .as_deref()
        .filter(|plain| !plain.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| {
            synced.as_ref().map(|lines| {
                lines
                    .iter()
                    .map(|(_, text)| text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
            })
        });

    match plain {
        Some(text) => {
            let mut description = String::new();
            if let Some(artist) = &record.artist_name {
                description.push_str(&format!("*{artist}*\n\n{DIVIDER}\n\n"));
            }
            let mut truncated = false;
            if text.chars().count() > PLAIN_LIMIT {
                // Cut at the last line break before the limit.
                let mut cut = PLAIN_LIMIT;
                for (index, ch) in text.char_indices().take(PLAIN_LIMIT) {
                    if ch == '\n' {
                        cut = index;
                    }
                }
                description.push_str(&format!("{}…", text.get(..cut).unwrap_or(&text)));
                truncated = true;
            } else {
                description.push_str(&text);
            }
            ctx.send(
                poise::CreateReply::default().embed(
                    CreateEmbed::new()
                        .title(format!("🎤 {}", record.track_name))
                        .description(description)
                        .color(controls::PANEL_COLOR)
                        .footer(CreateEmbedFooter::new(if truncated {
                            "🎤 lrclib.net · lyrics truncated"
                        } else {
                            "🎤 lrclib.net"
                        })),
                ),
            )
            .await?;
        }
        None => {
            ctx.say(format!(
                "🔍 No readable lyrics found for **{}**.",
                record.track_name
            ))
            .await?;
        }
    }
    Ok(())
}

/// Posts the synced-lyrics message for the current track and spawns the task
/// that keeps it in sync as the song progresses. Replaces any previous live
/// lyrics for the guild.
async fn live_lyrics(
    ctx: &Context<'_>,
    data: &std::sync::Arc<Data>,
    guild_id: GuildId,
    track: &TrackHandle,
    record: &LyricsRecord,
    lines: Vec<(Duration, String)>,
) -> Result<(), Error> {
    // Stop a previous live-lyrics task for this guild, if any.
    if let Some(old) = data.lyrics.lock().await.remove(&guild_id) {
        old.store(true, Ordering::Relaxed);
    }

    let (thumbnail, page_url, total) = {
        let meta = track.data::<TrackMeta>();
        (
            meta.thumbnail.clone(),
            (!meta.page_url.is_empty()).then(|| meta.page_url.clone()),
            meta.duration,
        )
    };

    let theme = build_lyrics_theme(data, thumbnail.as_deref()).await;
    let state = track.get_info().await?;
    let position = state.position;
    let index = line_index(&lines, position);
    let channel = ctx.channel_id();
    let http = &ctx.serenity_context().http;
    let embed = lyrics_embed(
        record,
        &theme,
        thumbnail.as_deref(),
        &lines,
        index,
        position,
        total,
        page_url.as_deref(),
        true,
    );
    let message = channel
        .send_message(
            http,
            CreateMessage::new()
                .embed(embed)
                .components(stop_button())
                .files(vec![CreateAttachment::bytes(
                    theme.banner.clone(),
                    THEME_BANNER_FILENAME,
                )]),
        )
        .await?;
    let sync_position = track
        .get_info()
        .await
        .map_or(position, |state| state.position);
    let stop = Arc::new(AtomicBool::new(false));
    data.lyrics.lock().await.insert(guild_id, stop.clone());
    tokio::spawn(run_text_sync(
        data.clone(),
        ctx.serenity_context().http.clone(),
        guild_id,
        channel,
        message.id,
        track.clone(),
        stop,
        record.clone(),
        lines,
        theme,
        thumbnail,
        index,
        sync_position,
        total,
        page_url,
    ));
    Ok(())
}

/// Keeps the palette-themed text embed current. Each edit is fired a measured
/// round-trip *before* the next line's timestamp (a moving
/// average of recent edit times), so edits land on the boundary despite
/// network latency, with polls capped at [`MAX_POLL`] so track changes, drains
/// and stops are noticed quickly. Also handles backward seeks/loop restarts.
#[allow(clippy::too_many_arguments)]
async fn run_text_sync(
    data: Arc<Data>,
    http: Arc<Http>,
    guild_id: GuildId,
    channel: ChannelId,
    message: MessageId,
    track: TrackHandle,
    stop: Arc<AtomicBool>,
    record: LyricsRecord,
    lines: Vec<(Duration, String)>,
    theme: LyricsTheme,
    thumbnail: Option<String>,
    start_index: Option<usize>,
    initial_position: Duration,
    initial_total: Option<Duration>,
    initial_page_url: Option<String>,
) {
    // The initial message already rendered this state; don't re-edit it.
    let mut rendered = start_index;
    let mut position = initial_position;
    let mut last_position = initial_position;
    let mut total = initial_total;
    let mut page_url = initial_page_url;

    // Moving average of recent edit round-trips: the next edit is fired this
    // much *before* a line's timestamp, so it lands on the boundary instead
    // of arriving after it.
    let mut edit_latency = EDIT_LATENCY_SEED;

    loop {
        // The line to show next: the one after the rendered one (or the first,
        // while the intro is still running). Always a valid index or `None`.
        let next_index = match rendered {
            Some(index) => lines.get(index + 1).map(|_| index + 1),
            None => (!lines.is_empty()).then_some(0),
        };
        // Sleep until firing now would land the edit on the next line's
        // timestamp; capped so track changes, drains and stops are noticed.
        let target = next_index
            .and_then(|index| lines.get(index))
            .map_or(position + MAX_POLL, |(at, _)| {
                at.saturating_sub(edit_latency)
            });
        let wait = target.saturating_sub(position).clamp(MIN_POLL, MAX_POLL);
        tokio::time::sleep(wait).await;
        if stop.load(Ordering::Relaxed) {
            break;
        }

        // The lyrics only make sense while their track is the current one.
        // Breaking out of the loop below means a natural end (connection gone,
        // queue drained, track changed); the footer is then annotated.
        let Some(call) = data.songbird.get(guild_id) else {
            break;
        };
        let queue = {
            let guard = call.lock().await;
            guard.queue().clone()
        };
        let Some(current) = queue.current() else {
            break;
        };
        if current.uuid() != track.uuid() {
            break;
        }

        let Ok(state) = current.get_info().await else {
            break;
        };
        position = state.position;
        let meta = current.data::<TrackMeta>();
        total = meta.duration;
        if !meta.page_url.is_empty() {
            page_url = Some(meta.page_url.clone());
        }
        let actual_index = line_index(&lines, position);
        let went_backward = position + SEEK_BACK_SLACK < last_position;
        last_position = position;

        if went_backward {
            if actual_index != rendered {
                let embed = lyrics_embed(
                    &record,
                    &theme,
                    thumbnail.as_deref(),
                    &lines,
                    actual_index,
                    position,
                    total,
                    page_url.as_deref(),
                    true,
                );
                let started = Instant::now();
                if let Err(error) = channel
                    .edit_message(&http, message, EditMessage::new().embed(embed))
                    .await
                {
                    tracing::warn!(%error, "could not update synced lyrics; stopping");
                    finish_sync(&data, guild_id, &stop).await;
                    return;
                }
                edit_latency = (edit_latency * 3 + started.elapsed()) / 4;
                edit_latency = edit_latency
                    .max(Duration::from_millis(50))
                    .min(Duration::from_secs(2));
                rendered = actual_index;
            }
            continue;
        }

        // Never pre-fire while paused or stopped; the poll cadence keeps the
        // checks above (track change, drain, stop) alive.
        if !matches!(state.playing, PlayMode::Play) {
            continue;
        }

        // Fire once the edit will land on the next line's timestamp — or once
        // playback has already passed it (buffering stall, seek).
        let fire = next_index.is_none_or(|index| {
            lines
                .get(index)
                .is_none_or(|(at, _)| position >= at.saturating_sub(edit_latency + CLOSE_SLACK))
        });
        let Some(mut show) = next_index.filter(|_| fire) else {
            continue;
        };
        // If playback jumped ahead of the pre-fired line, show the true one.
        show = actual_index
            .filter(|true_index| *true_index > show)
            .unwrap_or(show);
        rendered = Some(show);

        let started = Instant::now();
        let embed = lyrics_embed(
            &record,
            &theme,
            thumbnail.as_deref(),
            &lines,
            Some(show),
            position,
            total,
            page_url.as_deref(),
            true,
        );
        if let Err(error) = channel
            .edit_message(&http, message, EditMessage::new().embed(embed))
            .await
        {
            tracing::warn!(%error, "could not update synced lyrics; stopping");
            finish_sync(&data, guild_id, &stop).await;
            return;
        }
        // Refine the latency estimate from this round-trip (3:1 moving average).
        edit_latency = (edit_latency * 3 + started.elapsed()) / 4;
        edit_latency = edit_latency
            .max(Duration::from_millis(50))
            .min(Duration::from_secs(2));
    }

    // Reached on a natural end (track changed, queue drained, connection
    // gone) or stop: mark the message so it doesn't look live anymore.
    let embed = lyrics_embed(
        &record,
        &theme,
        thumbnail.as_deref(),
        &lines,
        rendered,
        position,
        total,
        page_url.as_deref(),
        false,
    );
    let _ = channel
        .edit_message(&http, message, EditMessage::new().embed(embed))
        .await;
    finish_sync(&data, guild_id, &stop).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_lrc_leaves_no_bracket_characters_in_lyrics() {
        let lines = parse_lrc("[00:01.00]Hello\n[00:02.50]World\n");
        assert_eq!(
            lines,
            vec![
                (Duration::from_secs(1), "Hello".to_owned()),
                (Duration::from_millis(2500), "World".to_owned()),
            ]
        );
    }

    #[test]
    fn parse_lrc_handles_multi_tags_metadata_and_offset() {
        let lrc = "[ar:Artist]\n[ti:Title]\n[offset:500]\n\
                   [00:01.00][00:05.00]Chorus\n[00:03.00]Line\n";
        let lines = parse_lrc(lrc);
        assert_eq!(
            lines,
            vec![
                (Duration::from_millis(500), "Chorus".to_owned()),
                (Duration::from_millis(2500), "Line".to_owned()),
                (Duration::from_millis(4500), "Chorus".to_owned()),
            ]
        );
    }

    #[test]
    fn parse_lrc_skips_untimed_annotations_and_empty_lines() {
        let lines = parse_lrc("[00:02.00]Sing\n[Chorus]\n[00:04.00][Verse 2]\n");
        assert_eq!(lines, vec![(Duration::from_secs(2), "Sing".to_owned())]);
    }

    #[test]
    fn parse_lrc_accepts_non_ascii_metadata_tags() {
        let lines = parse_lrc("[日本語タグ]\n[00:03.00]歌\n");
        assert_eq!(lines, vec![(Duration::from_secs(3), "歌".to_owned())]);
    }

    fn stop_button_serializes() {
        let components = serde_json::to_value(stop_button()).unwrap();
        assert_eq!(
            components[0]["components"][0]["custom_id"],
            "fambot:lyrics:stop"
        );
    }
}
