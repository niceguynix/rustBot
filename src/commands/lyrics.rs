//! `!lyrics`: time-synced lyrics for what is playing — or for a song you name.
//!
//! Lyrics come from **lrclib.net**, a free open lyrics database (no API key;
//! a descriptive `User-Agent` is required). Its `/api/search` endpoint matches
//! on title alone, which is all we carry per track. When the record has LRC
//! (timestamped) lyrics and the song is the current track, the current line is
//! posted and a background task keeps editing the message as the song
//! progresses; the task stops when the track changes, the queue drains, the
//! ⏹ button is clicked, or a new `!lyrics` replaces it.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use poise::serenity_prelude::{
    ChannelId, CreateEmbed, CreateEmbedFooter, CreateMessage, EditMessage, Http, MessageId,
};
use songbird::tracks::TrackHandle;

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
/// How often the synced-lyrics message is refreshed.
const UPDATE_PERIOD: Duration = Duration::from_millis(10_000);
/// Plain-lyrics messages are capped below Discord's 2000-char message limit.
const PLAIN_LIMIT: usize = 1900;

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

/// Parses LRC text into (timestamp, line) pairs, sorted by time. Lines with
/// no valid timestamp are dropped; consecutive duplicates (from multi-tag
/// lines like `[01:00][02:30]chorus`) are collapsed.
fn parse_lrc(lrc: &str) -> Vec<(Duration, String)> {
    let mut lines: Vec<(Duration, String)> = vec![];
    for raw in lrc.lines() {
        let mut rest = raw.trim();
        let mut at: Option<Duration> = None;
        // Consume leading `[mm:ss.xx]` tags; metadata tags ([ar:...] etc.) fail
        // to parse and are ignored.
        while let Some(close) = rest.strip_prefix('[').and_then(|inner| inner.find(']')) {
            if let Some(seconds) = parse_lrc_tag(&rest[1..1 + close]) {
                at = Some(seconds);
            }
            rest = rest[close + 1..].trim_start();
        }
        let text = rest.trim();
        if text.is_empty() {
            continue;
        }
        if let Some(seconds) = at {
            lines.push((seconds, text.to_owned()));
        }
    }
    lines.sort_by_key(|(at, _)| *at);

    // Collapse consecutive identical text (multi-tag lines).
    let mut deduped: Vec<(Duration, String)> = Vec::with_capacity(lines.len());
    for line in lines {
        if deduped.last().is_none_or(|(_, last)| *last != line.1) {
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

/// The lyrics embed for the line at `index` plus the next two lines.
fn lyrics_embed(
    record: &LyricsRecord,
    lines: &[(Duration, String)],
    index: usize,
    position: Duration,
    page_url: Option<&str>,
) -> CreateEmbed {
    let mut description = String::new();
    if let Some(artist) = &record.artist_name {
        description.push_str(&format!("{artist}\n"));
    }
    let window: Vec<&str> = lines[index..]
        .iter()
        .take(3)
        .map(|(_, text)| text.as_str())
        .collect();
    if let Some((current, rest)) = window.split_first() {
        description.push_str(&format!("**{current}**"));
        for line in rest {
            description.push_str(&format!("\n{line}"));
        }
    }

    let mut embed = CreateEmbed::new()
        .title(&record.track_name)
        .description(description)
        .color(controls::PANEL_COLOR)
        .footer(CreateEmbedFooter::new(format!(
            "⏱ synced at {} — updating live",
            fmt_time(position)
        )));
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

    let Some(record) = records.into_iter().next() else {
        ctx.say(format!("🔍 No lyrics found for **{title}**."))
            .await?;
        return Ok(());
    };
    if record.instrumental {
        ctx.say("🎼 That track is instrumental — no lyrics.")
            .await?;
        return Ok(());
    }

    // Live sync needs the current track (to follow its position) and a server.
    let synced = record
        .synced_lyrics
        .as_deref()
        .map(parse_lrc)
        .filter(|lines| !lines.is_empty());
    if let (Some(track), Some(lines)) = (&current, synced) {
        let Some(guild_id) = guild_id else {
            ctx.say("This command only works in a server.").await?;
            return Ok(());
        };
        live_lyrics(&ctx, &data, guild_id, track, &record, lines).await?;
        return Ok(());
    }

    // No sync available (search mode, or no LRC record): post plain lyrics.
    match record.plain_lyrics.as_deref() {
        Some(plain) if !plain.trim().is_empty() => {
            let mut description = plain.trim().to_owned();
            if description.chars().count() > PLAIN_LIMIT {
                // Cut at the last line break before the limit.
                let mut cut = PLAIN_LIMIT;
                for (index, ch) in description.char_indices().take(PLAIN_LIMIT) {
                    if ch == '\n' {
                        cut = index;
                    }
                }
                description = format!("{}…", description.get(..cut).unwrap_or(&description));
            }
            if let Some(artist) = &record.artist_name {
                description = format!("{artist}\n{description}");
            }
            ctx.send(
                poise::CreateReply::default().embed(
                    CreateEmbed::new()
                        .title(&record.track_name)
                        .description(description)
                        .color(controls::PANEL_COLOR),
                ),
            )
            .await?;
        }
        _ => {
            ctx.say(format!(
                "Only time-synced lyrics exist for **{}** — play it and run `!lyrics` to follow along.",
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
    let index = line_index(&lines, state.position).unwrap_or(0);
    let embed = lyrics_embed(record, &lines, index, state.position, Some(&meta.page_url));

    let channel = ctx.channel_id();
    let message = channel
        .send_message(
            &ctx.serenity_context().http,
            CreateMessage::new().embed(embed).components(stop_button()),
        )
        .await?;

    let stop = Arc::new(AtomicBool::new(false));
    data.lyrics.lock().await.insert(guild_id, stop.clone());

    tokio::spawn(run_lyrics_sync(
        data.clone(),
        ctx.serenity_context().http.clone(),
        guild_id,
        channel,
        message.id,
        track.clone(),
        stop,
        record.clone(),
        lines,
        index,
    ));
    Ok(())
}

/// Keeps the synced-lyrics message current: every [`UPDATE_PERIOD`], follow
/// the track's position and edit the message when the line changes. Stops when
/// the track changes, the queue drains, the connection goes away, the stop
/// flag is set, or the message itself disappears.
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
    start_index: usize,
) {
    // The initial message already rendered this line; don't re-edit it.
    let mut rendered = Some(start_index);
    loop {
        tokio::time::sleep(UPDATE_PERIOD).await;
        if stop.load(Ordering::Relaxed) {
            break;
        }

        // The lyrics only make sense while their track is the current one.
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
        let Some(index) = line_index(&lines, state.position) else {
            continue;
        };
        if rendered == Some(index) {
            continue;
        }
        rendered = Some(index);

        let meta = current.data::<TrackMeta>();
        let embed = lyrics_embed(&record, &lines, index, state.position, Some(&meta.page_url));
        if let Err(error) = channel
            .edit_message(&http, message, EditMessage::new().embed(embed))
            .await
        {
            tracing::warn!(%error, "could not update synced lyrics; stopping");
            break;
        }
    }
}
