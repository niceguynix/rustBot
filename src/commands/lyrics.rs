//! `!lyrics`: time-synced lyrics for what is playing — or for a song you name.
//!
//! Lyrics come from **lrclib.net**, a free open lyrics database (no API key;
//! a descriptive `User-Agent` is required). Its `/api/search` endpoint matches
//! on title alone, which is all we carry per track. When the record has LRC
//! (timestamped) lyrics and the song is the current track, the current line is
//! posted and a background task edits the message as each line changes —
//! each edit is fired a measured Discord round-trip *before* the line's
//! timestamp, so it lands on cue despite network latency. The task stops when
//! the track changes, the queue drains, the ⏹ button is clicked, or a new
//! `!lyrics` replaces it.
//!
//! Live sync posts an Apple Music-style lyric card (see [`crate::lyrics_card`])
//! rendered from the album art and swapped in place as an image attachment;
//! if the art cannot be fetched/decoded or rendering fails, it falls back to
//! the plain text embed.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use poise::serenity_prelude::{
    ChannelId, CreateAttachment, CreateEmbed, CreateEmbedFooter, CreateMessage, EditMessage, Http,
    MessageId,
};
use songbird::tracks::{PlayMode, TrackHandle};

use crate::commands::controls::{self, TrackMeta, fmt_time};
use crate::commands::music::guild_queue;
use crate::lyrics_card::LyricsCard;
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
/// Extra lead for image-card edits: once Discord accepts the new attachment,
/// the client still needs a moment to fetch and decode it before the new line
/// is actually visible, so card swaps are fired this much earlier than the
/// measured API round-trip alone would require.
const CARD_CLIENT_LEAD: Duration = Duration::from_millis(200);
/// Plain-lyrics messages are capped below Discord's 2000-char message limit.
const PLAIN_LIMIT: usize = 1900;
/// Divider between the artist line and the lyrics body.
const DIVIDER: &str = "──────────────";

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
    lines: &[(Duration, String)],
    index: Option<usize>,
    position: Duration,
    total: Option<Duration>,
    page_url: Option<&str>,
    live: bool,
) -> CreateEmbed {
    let mut description = String::new();
    if let Some(artist) = &record.artist_name {
        description.push_str(&format!("*{artist}*\n\n{DIVIDER}\n\n"));
    }

    match index {
        // Previous line (dimmed), current line (bold), next two lines.
        Some(index) => {
            if let Some((_, previous)) = index.checked_sub(1).and_then(|i| lines.get(i)) {
                description.push_str(&format!("*{previous}*\n"));
            }
            if let Some((_, current)) = lines.get(index) {
                description.push_str(&format!("**{current}**\n"));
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
        .title(format!("🎤 {}", record.track_name))
        .description(description)
        .color(controls::PANEL_COLOR)
        .footer(CreateEmbedFooter::new(if live {
            "🎤 lrclib.net · updating live"
        } else {
            "🎤 lrclib.net · sync ended"
        }));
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

/// Caption embed shown alongside the lyric card (and reused when the sync
/// ends, with its footer changed). The card carries the lyrics, so this stays
/// compact: linked title, artist, and the live/ended footer.
fn card_embed(record: &LyricsRecord, page_url: Option<&str>, live: bool) -> CreateEmbed {
    let mut embed = CreateEmbed::new()
        .title(format!("🎤 {}", record.track_name))
        .color(controls::PANEL_COLOR)
        .footer(CreateEmbedFooter::new(if live {
            "🎤 lrclib.net · updating live"
        } else {
            "🎤 lrclib.net · sync ended"
        }));
    if let Some(artist) = record
        .artist_name
        .as_deref()
        .filter(|artist| !artist.trim().is_empty())
    {
        embed = embed.description(format!("*{artist}*"));
    }
    if let Some(url) = page_url {
        embed = embed.url(url);
    }
    embed
}

/// Downloads the track's album art (if any) and pre-renders its card base.
/// Returns `None` on any failure, so `!lyrics` can fall back to the text
/// embed instead of failing the command.
async fn build_card(
    data: &Data,
    meta: &TrackMeta,
    record: &LyricsRecord,
) -> Option<Arc<LyricsCard>> {
    let Some(url) = meta.thumbnail.as_deref() else {
        tracing::info!("track has no album art; using text lyrics");
        return None;
    };
    let response = match data
        .http_client
        .get(url)
        .timeout(Duration::from_secs(10))
        .send()
        .await
    {
        Ok(response) if response.status().is_success() => response,
        Ok(response) => {
            tracing::warn!(status = %response.status(), "album art download failed; using text lyrics");
            return None;
        }
        Err(error) => {
            tracing::warn!(%error, "album art download failed; using text lyrics");
            return None;
        }
    };
    let art = match response.bytes().await {
        Ok(bytes) => bytes.to_vec(),
        Err(error) => {
            tracing::warn!(%error, "could not read album art; using text lyrics");
            return None;
        }
    };

    let title = record.track_name.clone();
    let artist = record.artist_name.clone().unwrap_or_default();
    match tokio::task::spawn_blocking(move || LyricsCard::new(&art, &title, &artist)).await {
        Ok(Ok(card)) => Some(Arc::new(card)),
        Ok(Err(error)) => {
            tracing::warn!(%error, "could not render lyrics card; using text lyrics");
            None
        }
        Err(error) => {
            tracing::warn!(%error, "lyrics card task failed; using text lyrics");
            None
        }
    }
}

/// Renders a card frame off the async runtime (glyph rasterization + JPEG
/// encoding are CPU work).
async fn render_card(
    card: Arc<LyricsCard>,
    lines: Vec<(Duration, String)>,
    index: Option<usize>,
    position: Duration,
    total: Option<Duration>,
) -> Result<Vec<u8>, String> {
    tokio::task::spawn_blocking(move || card.render(&lines, index, position, total))
        .await
        .map_err(|error| format!("lyrics card task failed: {error}"))?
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
/// that keeps it edited as the song progresses. Replaces any previous live
/// lyrics for the guild.
async fn live_lyrics(
    ctx: &Context<'_>,
    data: &std::sync::Arc<Data>,
    guild_id: poise::serenity_prelude::GuildId,
    track: &TrackHandle,
    record: &LyricsRecord,
    lines: Vec<(Duration, String)>,
) -> Result<(), Error> {
    // Stop a previous live-lyrics task for this guild, if any.
    if let Some(old) = data.lyrics.lock().await.remove(&guild_id) {
        old.store(true, Ordering::Relaxed);
    }

    let meta = track.data::<TrackMeta>();
    let state = track.get_info().await?;
    let index = line_index(&lines, state.position);

    // Prefer the Apple Music-style image card; any failure (missing or
    // undecodable art, render/encode error) falls back to the text embed.
    let initial = match build_card(data, &meta, record).await {
        Some(card) => match render_card(
            card.clone(),
            lines.clone(),
            index,
            state.position,
            meta.duration,
        )
        .await
        {
            Ok(jpeg) => Some((card, jpeg)),
            Err(error) => {
                tracing::warn!(%error, "could not render lyrics card; using text embed");
                None
            }
        },
        None => None,
    };

    let channel = ctx.channel_id();
    let http = &ctx.serenity_context().http;
    let (card, message_id) = match initial {
        Some((card, jpeg)) => {
            let message = channel
                .send_message(
                    http,
                    CreateMessage::new()
                        .embed(card_embed(record, Some(&meta.page_url), true))
                        .components(stop_button())
                        .add_file(CreateAttachment::bytes(jpeg, "lyrics.jpg")),
                )
                .await?;
            (Some(card), message.id)
        }
        None => {
            let embed = lyrics_embed(
                record,
                &lines,
                index,
                state.position,
                meta.duration,
                Some(&meta.page_url),
                true,
            );
            let message = channel
                .send_message(
                    http,
                    CreateMessage::new().embed(embed).components(stop_button()),
                )
                .await?;
            (None, message.id)
        }
    };

    let stop = Arc::new(AtomicBool::new(false));
    data.lyrics.lock().await.insert(guild_id, stop.clone());

    tokio::spawn(run_lyrics_sync(
        data.clone(),
        ctx.serenity_context().http.clone(),
        guild_id,
        channel,
        message_id,
        track.clone(),
        stop,
        record.clone(),
        lines,
        index,
        card,
    ));
    Ok(())
}

/// Keeps the synced-lyrics message current: each edit is fired a measured
/// round-trip *before* the next line's timestamp (a moving average of recent
/// edit times), so edits land on the boundary despite network latency, with
/// polls capped at [`MAX_POLL`] so track changes, drains and stops are
/// noticed quickly. Stops when the track changes, the queue drains, the
/// connection goes away, the stop flag is set, or the message itself
/// disappears — the message's footer then notes the sync has ended.
#[allow(clippy::too_many_arguments)]
async fn run_lyrics_sync(
    data: Arc<Data>,
    http: Arc<Http>,
    guild_id: poise::serenity_prelude::GuildId,
    channel: ChannelId,
    message: MessageId,
    track: TrackHandle,
    stop: Arc<AtomicBool>,
    record: LyricsRecord,
    lines: Vec<(Duration, String)>,
    start_index: Option<usize>,
    mut card: Option<Arc<LyricsCard>>,
) {
    // The initial message already rendered this state; don't re-edit it.
    let mut rendered = start_index;
    let mut position = Duration::ZERO;
    let mut total: Option<Duration> = None;
    let mut page_url: Option<String> = None;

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
        // Image swaps get an extra CARD_CLIENT_LEAD for the client to load the
        // new attachment so the new line still appears on cue.
        let lead = edit_latency
            + if card.is_some() {
                CARD_CLIENT_LEAD
            } else {
                Duration::ZERO
            };
        let target = next_index
            .and_then(|index| lines.get(index))
            .map_or(position + MAX_POLL, |(at, _)| at.saturating_sub(lead));
        let wait = target.saturating_sub(position).clamp(MIN_POLL, MAX_POLL);
        tokio::time::sleep(wait).await;
        if stop.load(Ordering::Relaxed) {
            return;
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
        page_url = Some(meta.page_url.clone());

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
                .is_none_or(|(at, _)| position >= at.saturating_sub(lead + CLOSE_SLACK))
        });
        let Some(mut show) = next_index.filter(|_| fire) else {
            continue;
        };
        // If playback jumped ahead of the pre-fired line, show the true one.
        show = line_index(&lines, position)
            .filter(|true_index| *true_index > show)
            .unwrap_or(show);
        rendered = Some(show);

        // In card mode the edit swaps in a freshly rendered image attachment
        // (the embed and stop button stay untouched); the timer starts before
        // rendering so the measured round-trip — and thus the pre-fire lead —
        // includes rasterization and image upload time.
        let started = Instant::now();
        let result = if let Some(base) = card.clone() {
            match render_card(base, lines.clone(), Some(show), position, total).await {
                Ok(jpeg) => {
                    channel
                        .edit_message(
                            &http,
                            message,
                            EditMessage::new()
                                .new_attachment(CreateAttachment::bytes(jpeg, "lyrics.jpg")),
                        )
                        .await
                }
                Err(error) => {
                    tracing::warn!(%error, "lyrics card render failed; falling back to text lyrics");
                    card = None;
                    let embed = lyrics_embed(
                        &record,
                        &lines,
                        Some(show),
                        position,
                        total,
                        page_url.as_deref(),
                        true,
                    );
                    channel
                        .edit_message(
                            &http,
                            message,
                            EditMessage::new().embed(embed).remove_all_attachments(),
                        )
                        .await
                }
            }
        } else {
            let embed = lyrics_embed(
                &record,
                &lines,
                Some(show),
                position,
                total,
                page_url.as_deref(),
                true,
            );
            channel
                .edit_message(&http, message, EditMessage::new().embed(embed))
                .await
        };
        if let Err(error) = result {
            tracing::warn!(%error, "could not update synced lyrics; stopping");
            return;
        }
        // Refine the latency estimate from this round-trip (3:1 moving average).
        edit_latency = (edit_latency * 3 + started.elapsed()) / 4;
        edit_latency = edit_latency
            .max(Duration::from_millis(50))
            .min(Duration::from_secs(2));
    }

    // Reached only on a natural end (track changed, queue drained, connection
    // gone): mark the message so it doesn't look live anymore. In card mode
    // only the caption embed's footer changes, leaving the card attachment
    // in place.
    let edit = if card.is_some() {
        EditMessage::new().embed(card_embed(&record, page_url.as_deref(), false))
    } else {
        let embed = lyrics_embed(
            &record,
            &lines,
            rendered,
            position,
            total,
            page_url.as_deref(),
            false,
        );
        EditMessage::new().embed(embed)
    };
    let _ = channel.edit_message(&http, message, edit).await;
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
}
