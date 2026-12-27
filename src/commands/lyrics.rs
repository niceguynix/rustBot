//! `!lyrics`: time-synced lyrics for what is playing — or for a song you name.
//!
//! Lyrics come from **lrclib.net**, a free open lyrics database (no API key;
//! a descriptive `User-Agent` is required). Its `/api/search` endpoint matches
//! on title alone, which is all we carry per track. When the record has LRC
//! (timestamped) lyrics and the song is the current track, live sync follows
//! playback with an Apple Music-style card (see [`crate::lyrics_card`]): the
//! album art, lyric window, progress line and footer are all rendered into a
//! 1600×900 JPEG frame, posted as the message's embed image with a stop
//! button. To change lines without a loading-placeholder flash, each frame is
//! uploaded one line ahead as the embed footer icon; when the line changes the
//! edit only keeps that prefetched attachment and promotes it to the embed
//! image while uploading the following frame as the new footer icon. Because
//! the current line lives in the message state, a channel/screen remount
//! always shows the right frame. A background task watches for pauses,
//! seeks/loop restarts, track changes, queue drain, the ⏹ button, or a new
//! `!lyrics`; it fires each edit a measured Discord round-trip *before* the
//! line's timestamp so it lands on cue despite network latency. If the card
//! request is rejected it falls back to the plain text embed (also per-line
//! edits).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use poise::serenity_prelude::{
    AttachmentId, ChannelId, CreateAttachment, CreateEmbed, CreateEmbedFooter, CreateMessage,
    EditMessage, GuildId, Http, Message, MessageId,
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
/// A position drop bigger than this means the track was seeked backwards
/// (e.g. songbird restarted a looped track), so the lyric window must snap
/// back to the true line instead of waiting for the next forward boundary.
const SEEK_BACK_SLACK: Duration = Duration::from_secs(1);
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

/// Downloads a track's album art (if any) and pre-renders its card base.
/// Returns `None` on any failure; `!lyrics` still posts a working text embed.
async fn build_card(
    data: &Data,
    thumbnail: Option<&str>,
    record: &LyricsRecord,
) -> Option<Arc<LyricsCard>> {
    let Some(url) = thumbnail else {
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

/// Renders one static card frame off the async runtime.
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

/// The line after `rendered`, or the first line while the intro plays.
fn next_line_index(lines: &[(Duration, String)], rendered: Option<usize>) -> Option<usize> {
    match rendered {
        Some(index) => lines.get(index + 1).map(|_| index + 1),
        None => (!lines.is_empty()).then_some(0),
    }
}

/// Progress position shown in a frame for `index` (the intro uses the
/// playback position sampled when it was rendered).
fn frame_position(
    lines: &[(Duration, String)],
    index: Option<usize>,
    intro_position: Duration,
) -> Duration {
    index
        .and_then(|index| lines.get(index))
        .map_or(intro_position, |(at, _)| *at)
}

/// One attachment on the live lyrics message, with its Discord snowflake id
/// once the API response has been inspected.
#[derive(Clone, Debug)]
struct FrameRef {
    id: Option<AttachmentId>,
    filename: String,
}

/// A rendered frame waiting to be uploaded on the next line change.
struct PreparedFrame {
    index: usize,
    bytes: Vec<u8>,
    filename: String,
}

/// What is currently on the live lyrics message.
struct CardMessageState {
    current: FrameRef,
    next: Option<FrameRef>,
    rendered: Option<usize>,
}

fn next_card_filename(serial: &mut u64) -> String {
    *serial += 1;
    format!("lyrics_{serial}.jpg")
}

/// The stop button JSON for the live lyrics card.
fn stop_components() -> serde_json::Value {
    serde_json::json!([{
        "type": 1,
        "components": [{
            "type": 2,
            "custom_id": "fambot:lyrics:stop",
            "style": 2,
            "label": "Stop updates",
            "emoji": {"name": "⏹️"},
        }],
    }])
}

/// The card's caption embed, with the current frame as its image and (while
/// live) the prefetched next frame as its footer icon so the client loads it
/// before the line change swaps it into the image.
fn card_embed_json(
    record: &LyricsRecord,
    page_url: Option<&str>,
    live: bool,
    current_filename: Option<&str>,
    next_filename: Option<&str>,
) -> serde_json::Value {
    let mut embed = serde_json::Map::new();
    embed.insert(
        "title".to_owned(),
        serde_json::json!(format!("🎤 {}", record.track_name)),
    );
    if let Some(artist) = record
        .artist_name
        .as_deref()
        .map(str::trim)
        .filter(|artist| !artist.is_empty())
    {
        embed.insert(
            "description".to_owned(),
            serde_json::json!(format!("*{artist}*")),
        );
    }
    embed.insert("color".to_owned(), serde_json::json!(controls::PANEL_COLOR));
    if let Some(url) = page_url {
        embed.insert("url".to_owned(), serde_json::json!(url));
    }
    if let Some(filename) = current_filename {
        embed.insert(
            "image".to_owned(),
            serde_json::json!({"url": format!("attachment://{filename}")}),
        );
    }
    let mut footer = serde_json::Map::new();
    footer.insert(
        "text".to_owned(),
        serde_json::json!(if live {
            "🎤 lrclib.net · updating live"
        } else {
            "🎤 lrclib.net · sync ended"
        }),
    );
    if live && let Some(filename) = next_filename {
        footer.insert(
            "icon_url".to_owned(),
            serde_json::json!(format!("attachment://{filename}")),
        );
    }
    embed.insert("footer".to_owned(), serde_json::Value::Object(footer));
    serde_json::Value::Object(embed)
}

/// Full message payload for a card post/edit: embed, stop button while live,
/// and the attachment requests (retained ids and new `files[n]` placeholders).
fn card_message_payload(
    record: &LyricsRecord,
    page_url: Option<&str>,
    live: bool,
    current_filename: Option<&str>,
    next_filename: Option<&str>,
    attachments: Vec<serde_json::Value>,
) -> serde_json::Value {
    let mut payload = serde_json::Map::new();
    payload.insert(
        "allowed_mentions".to_owned(),
        serde_json::json!({"parse": []}),
    );
    payload.insert(
        "embeds".to_owned(),
        serde_json::json!([card_embed_json(
            record,
            page_url,
            live,
            current_filename,
            next_filename,
        )]),
    );
    if live {
        payload.insert("components".to_owned(), stop_components());
    } else {
        payload.insert("components".to_owned(), serde_json::json!([]));
    }
    if !attachments.is_empty() {
        payload.insert(
            "attachments".to_owned(),
            serde_json::Value::Array(attachments),
        );
    }
    serde_json::Value::Object(payload)
}

/// Extracts the filename and attachment id from a Discord CDN/media-proxy URL
/// (`.../attachments/<channel_id>/<attachment_id>/<filename>`). Attachments
/// referenced by embeds are omitted from `message.attachments`, so their ids
/// have to be recovered from the embed's resolved URLs to retain them on edit.
fn attachment_id_from_url(url: &str) -> Option<(String, AttachmentId)> {
    let path = url.split(['?', '#']).next()?;
    let mut parts = path.split('/');
    while let Some(part) = parts.next() {
        if part == "attachments" {
            let _channel_id = parts.next()?;
            let id = parts.next()?.parse::<u64>().ok()?;
            let filename = parts.next()?.to_owned();
            return Some((filename, AttachmentId::new(id)));
        }
    }
    None
}

/// Maps attachment filenames to ids from a message response, checking both the
/// visible attachments list and resolved embed image/footer URLs.
fn collect_attachment_ids(message: &Message) -> HashMap<String, AttachmentId> {
    let mut ids = HashMap::new();
    for attachment in &message.attachments {
        ids.insert(attachment.filename.clone(), attachment.id);
    }
    for embed in &message.embeds {
        let mut urls: Vec<&str> = Vec::new();
        if let Some(image) = &embed.image {
            urls.push(image.url.as_str());
            if let Some(proxy) = image.proxy_url.as_deref() {
                urls.push(proxy);
            }
        }
        if let Some(thumbnail) = &embed.thumbnail {
            urls.push(thumbnail.url.as_str());
            if let Some(proxy) = thumbnail.proxy_url.as_deref() {
                urls.push(proxy);
            }
        }
        if let Some(footer) = &embed.footer {
            if let Some(icon) = footer.icon_url.as_deref() {
                urls.push(icon);
            }
            if let Some(proxy) = footer.proxy_icon_url.as_deref() {
                urls.push(proxy);
            }
        }
        for url in urls {
            if let Some((filename, id)) = attachment_id_from_url(url) {
                ids.entry(filename).or_insert(id);
            }
        }
    }
    ids
}

/// Posts the initial live card with the current frame and (if any) the next
/// line's frame prefetched as the footer icon.
#[allow(clippy::too_many_arguments)]
async fn post_card_message(
    http: &Http,
    channel: ChannelId,
    card: &Arc<LyricsCard>,
    record: &LyricsRecord,
    lines: &[(Duration, String)],
    index: Option<usize>,
    intro_position: Duration,
    total: Option<Duration>,
    page_url: Option<&str>,
) -> Result<(MessageId, CardMessageState, u64), String> {
    let mut serial = 0u64;
    let current_filename = next_card_filename(&mut serial);
    let current_position = frame_position(lines, index, intro_position);
    let current_bytes =
        render_card(card.clone(), lines.to_vec(), index, current_position, total).await?;
    let mut files = vec![CreateAttachment::bytes(
        current_bytes,
        current_filename.clone(),
    )];
    let mut attachments = vec![serde_json::json!({
        "id": 0,
        "filename": current_filename,
    })];
    let next_index = next_line_index(lines, index);
    let mut next_filename = None;
    if let Some(next_index) = next_index {
        let filename = next_card_filename(&mut serial);
        let position = frame_position(lines, Some(next_index), intro_position);
        let bytes = render_card(
            card.clone(),
            lines.to_vec(),
            Some(next_index),
            position,
            total,
        )
        .await?;
        files.push(CreateAttachment::bytes(bytes, filename.clone()));
        attachments.push(serde_json::json!({
            "id": 1,
            "filename": filename,
        }));
        next_filename = Some(filename);
    }
    let payload = card_message_payload(
        record,
        page_url,
        true,
        Some(&current_filename),
        next_filename.as_deref(),
        attachments,
    );
    let message = http
        .send_message(channel, files, &payload)
        .await
        .map_err(|error| error.to_string())?;
    let ids = collect_attachment_ids(&message);
    let state = CardMessageState {
        current: FrameRef {
            id: ids.get(&current_filename).copied(),
            filename: current_filename,
        },
        next: next_filename.map(|filename| FrameRef {
            id: ids.get(&filename).copied(),
            filename,
        }),
        rendered: index,
    };
    Ok((message.id, state, serial))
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

    // Prefer the Apple Music-style image card; any failure (missing or
    // undecodable art, render/encode error, rejected message) falls back to
    // the text embed.
    let card = build_card(data, thumbnail.as_deref(), record).await;

    // Sample playback after any art download/base rendering so the card opens
    // on the line playing now.
    let state = track.get_info().await?;
    let position = state.position;
    let index = line_index(&lines, position);

    let channel = ctx.channel_id();
    let http = &ctx.serenity_context().http;
    let card_message = match card {
        Some(card) => match post_card_message(
            http,
            channel,
            &card,
            record,
            &lines,
            index,
            position,
            total,
            page_url.as_deref(),
        )
        .await
        {
            Ok((message_id, card_state, serial)) => Some((card, message_id, card_state, serial)),
            Err(error) => {
                tracing::warn!(%error, "could not post lyrics card; using text embed");
                None
            }
        },
        None => None,
    };

    if let Some((card, message_id, card_state, serial)) = card_message {
        // Setup (rendering + uploading) took time; resample so the sync loop's
        // first pre-fire decision starts from the real playback position.
        let sync_position = track
            .get_info()
            .await
            .map_or(position, |state| state.position);
        let stop = Arc::new(AtomicBool::new(false));
        data.lyrics.lock().await.insert(guild_id, stop.clone());
        tokio::spawn(run_card_sync(
            data.clone(),
            ctx.serenity_context().http.clone(),
            guild_id,
            channel,
            message_id,
            track.clone(),
            stop,
            record.clone(),
            lines,
            card,
            card_state,
            serial,
            sync_position,
            total,
            page_url,
        ));
        return Ok(());
    }

    // Plain text fallback: same timed per-line edits, no image.
    let embed = lyrics_embed(
        record,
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
            CreateMessage::new().embed(embed).components(stop_button()),
        )
        .await?;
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
        index,
        position,
        total,
        page_url,
    ));
    Ok(())
}

/// Re-renders the card at `index`, uploading a fresh current frame plus the
/// next line's frame as the prefetched footer icon, and replaces all old
/// attachments. Used for the initial send, backward seeks/loop restarts, and
/// forward jumps past the prefetched line.
#[allow(clippy::too_many_arguments)]
async fn show_card_frame(
    http: &Http,
    channel: ChannelId,
    message: MessageId,
    card: &Arc<LyricsCard>,
    record: &LyricsRecord,
    lines: &[(Duration, String)],
    total: Option<Duration>,
    page_url: Option<&str>,
    state: &mut CardMessageState,
    serial: &mut u64,
    index: Option<usize>,
    intro_position: Duration,
) -> Result<Duration, String> {
    let current_filename = next_card_filename(serial);
    let current_position = frame_position(lines, index, intro_position);
    let current_bytes =
        render_card(card.clone(), lines.to_vec(), index, current_position, total).await?;
    let mut files = vec![CreateAttachment::bytes(
        current_bytes,
        current_filename.clone(),
    )];
    let mut attachments = vec![serde_json::json!({
        "id": 0,
        "filename": current_filename,
    })];
    let next_index = next_line_index(lines, index);
    let mut next_filename: Option<String> = None;
    if let Some(next_index) = next_index {
        let filename = next_card_filename(serial);
        let position = frame_position(lines, Some(next_index), intro_position);
        let bytes = render_card(
            card.clone(),
            lines.to_vec(),
            Some(next_index),
            position,
            total,
        )
        .await?;
        files.push(CreateAttachment::bytes(bytes, filename.clone()));
        attachments.push(serde_json::json!({
            "id": 1,
            "filename": filename,
        }));
        next_filename = Some(filename);
    }
    let payload = card_message_payload(
        record,
        page_url,
        true,
        Some(&current_filename),
        next_filename.as_deref(),
        attachments,
    );
    let started = Instant::now();
    let response = http
        .edit_message(channel, message, &payload, files)
        .await
        .map_err(|error| error.to_string())?;
    let elapsed = started.elapsed();
    let ids = collect_attachment_ids(&response);
    state.current = FrameRef {
        id: ids.get(&current_filename).copied(),
        filename: current_filename,
    };
    state.next = next_filename.map(|filename| FrameRef {
        id: ids.get(&filename).copied(),
        filename,
    });
    state.rendered = index;
    Ok(elapsed)
}

/// Advances the card to `show`: promotes the already-uploaded next frame
/// (prefetched as the footer icon) to the embed image and uploads the
/// following frame as the new footer icon. Only the old current attachment is
/// dropped.
#[allow(clippy::too_many_arguments)]
async fn advance_card_frame(
    http: &Http,
    channel: ChannelId,
    message: MessageId,
    card: &Arc<LyricsCard>,
    record: &LyricsRecord,
    lines: &[(Duration, String)],
    total: Option<Duration>,
    page_url: Option<&str>,
    state: &mut CardMessageState,
    serial: &mut u64,
    prepared: Option<PreparedFrame>,
    show: usize,
    intro_position: Duration,
) -> Result<Duration, String> {
    let Some(next_ref) = state.next.clone() else {
        return Err("no prefetched lyrics frame".to_owned());
    };
    let Some(next_id) = next_ref.id else {
        return Err("prefetched lyrics frame is missing its attachment id".to_owned());
    };
    let new_next_index = next_line_index(lines, Some(show));
    let mut files = Vec::new();
    let mut attachments = vec![serde_json::json!({"id": next_id.get().to_string()})];
    let mut new_next_filename: Option<String> = None;
    if let Some(index) = new_next_index {
        let (filename, bytes) = match prepared {
            Some(frame) if frame.index == index => (frame.filename, frame.bytes),
            _ => {
                let filename = next_card_filename(serial);
                let position = frame_position(lines, Some(index), intro_position);
                let bytes =
                    render_card(card.clone(), lines.to_vec(), Some(index), position, total).await?;
                (filename, bytes)
            }
        };
        files.push(CreateAttachment::bytes(bytes, filename.clone()));
        attachments.push(serde_json::json!({
            "id": 0,
            "filename": filename,
        }));
        new_next_filename = Some(filename);
    }
    let payload = card_message_payload(
        record,
        page_url,
        true,
        Some(&next_ref.filename),
        new_next_filename.as_deref(),
        attachments,
    );
    let started = Instant::now();
    let response = http
        .edit_message(channel, message, &payload, files)
        .await
        .map_err(|error| error.to_string())?;
    let elapsed = started.elapsed();
    let ids = collect_attachment_ids(&response);
    state.current = FrameRef {
        id: Some(next_id),
        filename: next_ref.filename,
    };
    state.next = new_next_filename.map(|filename| FrameRef {
        id: ids.get(&filename).copied(),
        filename,
    });
    state.rendered = Some(show);
    Ok(elapsed)
}

/// Marks a live card as ended: keeps the current image, removes the prefetched
/// next frame and the stop button, and switches the footer to "sync ended".
#[allow(clippy::too_many_arguments)]
async fn finish_card_message(
    http: &Http,
    channel: ChannelId,
    message: MessageId,
    card: &Arc<LyricsCard>,
    record: &LyricsRecord,
    lines: &[(Duration, String)],
    total: Option<Duration>,
    page_url: Option<&str>,
    state: &mut CardMessageState,
    serial: &mut u64,
    intro_position: Duration,
) {
    let (filename, files, attachments) = if let Some(id) = state.current.id {
        (
            state.current.filename.clone(),
            Vec::new(),
            vec![serde_json::json!({"id": id.get().to_string()})],
        )
    } else {
        // The response's resolved URLs did not reveal the attachment id; post
        // a fresh copy of the current frame so all old attachments can drop.
        let filename = next_card_filename(serial);
        let position = frame_position(lines, state.rendered, intro_position);
        match render_card(
            card.clone(),
            lines.to_vec(),
            state.rendered,
            position,
            total,
        )
        .await
        {
            Ok(bytes) => (
                filename.clone(),
                vec![CreateAttachment::bytes(bytes, filename.clone())],
                vec![serde_json::json!({
                    "id": 0,
                    "filename": filename,
                })],
            ),
            Err(error) => {
                tracing::warn!(%error, "could not render final lyrics card frame");
                return;
            }
        }
    };
    let payload = card_message_payload(record, page_url, false, Some(&filename), None, attachments);
    if let Err(error) = http.edit_message(channel, message, &payload, files).await {
        tracing::warn!(%error, "could not mark synced lyrics as ended");
    }
}

/// Keeps the live Apple Music-style card in sync line by line. Each line
/// change reuses the frame already uploaded as the footer icon (and uploads
/// the following line's frame), so the full image URL was fetched ahead of
/// time and the message never needs an in-place attachment replacement. The
/// latest line is always the embed image in message state, so channel/screen
/// remounts show the current line. Handles pauses, forward seeks (catch-up),
/// backward seeks/loop restarts (fresh rebuild), track changes, queue drain,
/// the stop flag, and marks the message ended on exit.
#[allow(clippy::too_many_arguments)]
async fn run_card_sync(
    data: Arc<Data>,
    http: Arc<Http>,
    guild_id: GuildId,
    channel: ChannelId,
    message: MessageId,
    track: TrackHandle,
    stop: Arc<AtomicBool>,
    record: LyricsRecord,
    lines: Vec<(Duration, String)>,
    card: Arc<LyricsCard>,
    mut card_state: CardMessageState,
    mut serial: u64,
    initial_position: Duration,
    initial_total: Option<Duration>,
    initial_page_url: Option<String>,
) {
    let mut position = initial_position;
    let mut last_position = initial_position;
    let mut total = initial_total;
    let mut page_url = initial_page_url;
    let mut edit_latency = EDIT_LATENCY_SEED;
    let mut prepared: Option<PreparedFrame> = None;

    loop {
        // The line to show next: after the rendered one (or the first line
        // while the intro plays). The frame after that is what the next edit
        // will upload as the new footer-icon prefetch.
        let next_index = next_line_index(&lines, card_state.rendered);
        let prefetch_index = next_index.and_then(|index| lines.get(index + 1).map(|_| index + 1));
        if prepared
            .as_ref()
            .is_some_and(|frame| Some(frame.index) != prefetch_index)
        {
            prepared = None;
        }
        let cycle_started = Instant::now();
        if let Some(index) = prefetch_index
            && prepared.as_ref().is_none_or(|frame| frame.index != index)
        {
            let filename = next_card_filename(&mut serial);
            let frame_pos = frame_position(&lines, Some(index), position);
            match render_card(card.clone(), lines.clone(), Some(index), frame_pos, total).await {
                Ok(bytes) => {
                    prepared = Some(PreparedFrame {
                        index,
                        bytes,
                        filename,
                    });
                }
                Err(error) => {
                    tracing::warn!(%error, "lyrics card render failed; using text embed");
                    fall_back_to_text(
                        &data,
                        &http,
                        guild_id,
                        channel,
                        message,
                        &track,
                        stop,
                        &record,
                        &lines,
                        card_state.rendered,
                        position,
                        total,
                        page_url.as_deref(),
                    )
                    .await;
                    return;
                }
            }
        }
        let render_elapsed = cycle_started.elapsed();

        // Sleep until firing now would land the edit on the next line's
        // timestamp; capped so track changes, drains and stops are noticed.
        let target = next_index
            .and_then(|index| lines.get(index))
            .map_or(position + MAX_POLL, |(at, _)| {
                at.saturating_sub(edit_latency)
            });
        let wait = target
            .saturating_sub(position)
            .clamp(MIN_POLL, MAX_POLL)
            .saturating_sub(render_elapsed);
        tokio::time::sleep(wait).await;
        if stop.load(Ordering::Relaxed) {
            break;
        }

        // The lyrics only make sense while their track is the current one.
        // Breaking out of the loop below means a natural end (connection gone,
        // queue drained, track changed); the message is then marked ended.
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
        {
            let meta = current.data::<TrackMeta>();
            total = meta.duration;
            if !meta.page_url.is_empty() {
                page_url = Some(meta.page_url.clone());
            }
        }
        let actual_index = line_index(&lines, position);
        let went_backward = position + SEEK_BACK_SLACK < last_position;
        last_position = position;

        if went_backward {
            // Loop restart or backward seek: rebuild the card on the true line.
            if actual_index != card_state.rendered {
                match show_card_frame(
                    &http,
                    channel,
                    message,
                    &card,
                    &record,
                    &lines,
                    total,
                    page_url.as_deref(),
                    &mut card_state,
                    &mut serial,
                    actual_index,
                    position,
                )
                .await
                {
                    Ok(rtt) => {
                        prepared = None;
                        edit_latency = (edit_latency * 3 + rtt) / 4;
                        edit_latency = edit_latency
                            .max(Duration::from_millis(50))
                            .min(Duration::from_secs(2));
                    }
                    Err(error) => {
                        tracing::warn!(%error, "could not update synced lyrics; stopping");
                        finish_sync(&data, guild_id, &stop).await;
                        return;
                    }
                }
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
        // If playback jumped ahead of the pre-fired line, rebuild rather than
        // promoting the wrong prefetched frame.
        let true_index = actual_index.filter(|true_index| *true_index > show);
        let jumped = true_index.is_some();
        if let Some(true_index) = true_index {
            show = true_index;
        }
        let result = if jumped
            || card_state
                .next
                .as_ref()
                .and_then(|frame| frame.id)
                .is_none()
        {
            show_card_frame(
                &http,
                channel,
                message,
                &card,
                &record,
                &lines,
                total,
                page_url.as_deref(),
                &mut card_state,
                &mut serial,
                Some(show),
                position,
            )
            .await
        } else {
            advance_card_frame(
                &http,
                channel,
                message,
                &card,
                &record,
                &lines,
                total,
                page_url.as_deref(),
                &mut card_state,
                &mut serial,
                prepared.take(),
                show,
                position,
            )
            .await
        };
        match result {
            Ok(rtt) => {
                prepared = None;
                // Refine the latency estimate from this round-trip (3:1 average).
                edit_latency = (edit_latency * 3 + rtt) / 4;
                edit_latency = edit_latency
                    .max(Duration::from_millis(50))
                    .min(Duration::from_secs(2));
            }
            Err(error) => {
                tracing::warn!(%error, "could not update synced lyrics; stopping");
                finish_sync(&data, guild_id, &stop).await;
                return;
            }
        }
    }

    finish_card_message(
        &http,
        channel,
        message,
        &card,
        &record,
        &lines,
        total,
        page_url.as_deref(),
        &mut card_state,
        &mut serial,
        position,
    )
    .await;
    finish_sync(&data, guild_id, &stop).await;
}

/// Switches a live lyrics message from the image card back to the text embed
/// and continues syncing with per-line text edits (used if card rendering
/// fails mid-sync).
#[allow(clippy::too_many_arguments)]
async fn fall_back_to_text(
    data: &Arc<Data>,
    http: &Arc<Http>,
    guild_id: GuildId,
    channel: ChannelId,
    message: MessageId,
    track: &TrackHandle,
    stop: Arc<AtomicBool>,
    record: &LyricsRecord,
    lines: &[(Duration, String)],
    index: Option<usize>,
    position: Duration,
    total: Option<Duration>,
    page_url: Option<&str>,
) {
    let embed = lyrics_embed(record, lines, index, position, total, page_url, true);
    if let Err(error) = channel
        .edit_message(
            http,
            message,
            EditMessage::new()
                .embed(embed)
                .components(stop_button())
                .remove_all_attachments(),
        )
        .await
    {
        tracing::warn!(%error, "could not switch lyrics to text embed");
        finish_sync(data, guild_id, &stop).await;
        return;
    }
    run_text_sync(
        data.clone(),
        http.clone(),
        guild_id,
        channel,
        message,
        track.clone(),
        stop,
        record.clone(),
        lines.to_vec(),
        index,
        position,
        total,
        page_url.map(str::to_owned),
    )
    .await;
}

/// Keeps the plain-text synced-lyrics message current (fallback when the card
/// cannot be rendered or posted, or a mid-sync card render fails). Each edit
/// is fired a measured round-trip *before* the next line's timestamp (a moving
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

    fn sample_record() -> LyricsRecord {
        LyricsRecord {
            track_name: "Song".to_owned(),
            artist_name: Some("Artist".to_owned()),
            instrumental: false,
            plain_lyrics: None,
            synced_lyrics: None,
        }
    }

    fn sample_lines() -> Vec<(Duration, String)> {
        vec![
            (Duration::from_secs(0), "One".to_owned()),
            (Duration::from_secs(10), "Two".to_owned()),
            (Duration::from_secs(20), "Three".to_owned()),
            (Duration::from_secs(30), "Four".to_owned()),
        ]
    }

    #[test]
    fn card_embed_references_current_frame_and_prefetches_next() {
        let record = sample_record();
        let embed = card_embed_json(
            &record,
            Some("https://example.test/song"),
            true,
            Some("lyrics_1.jpg"),
            Some("lyrics_2.jpg"),
        );
        assert_eq!(embed["title"], "🎤 Song");
        assert_eq!(embed["description"], "*Artist*");
        assert_eq!(embed["color"], controls::PANEL_COLOR);
        assert_eq!(embed["url"], "https://example.test/song");
        assert_eq!(embed["image"]["url"], "attachment://lyrics_1.jpg");
        assert_eq!(embed["footer"]["text"], "🎤 lrclib.net · updating live");
        assert_eq!(embed["footer"]["icon_url"], "attachment://lyrics_2.jpg");

        let ended = card_embed_json(
            &record,
            None,
            false,
            Some("lyrics_9.jpg"),
            Some("lyrics_10.jpg"),
        );
        assert_eq!(ended["image"]["url"], "attachment://lyrics_9.jpg");
        assert_eq!(ended["footer"]["text"], "🎤 lrclib.net · sync ended");
        assert!(ended["footer"].get("icon_url").is_none());
        assert!(ended.get("url").is_none());
    }

    #[test]
    fn card_payload_has_attachment_requests_and_stop_button_while_live() {
        let payload = card_message_payload(
            &sample_record(),
            None,
            true,
            Some("lyrics_1.jpg"),
            Some("lyrics_2.jpg"),
            vec![
                serde_json::json!({"id": 0, "filename": "lyrics_1.jpg"}),
                serde_json::json!({"id": 1, "filename": "lyrics_2.jpg"}),
            ],
        );
        assert_eq!(
            payload["allowed_mentions"],
            serde_json::json!({"parse": []})
        );
        assert_eq!(payload["attachments"][0]["id"], 0);
        assert_eq!(payload["attachments"][1]["filename"], "lyrics_2.jpg");
        assert_eq!(
            payload["embeds"][0]["image"]["url"],
            "attachment://lyrics_1.jpg"
        );
        assert_eq!(
            payload["embeds"][0]["footer"]["icon_url"],
            "attachment://lyrics_2.jpg"
        );
        assert_eq!(
            payload["components"][0]["components"][0]["custom_id"],
            "fambot:lyrics:stop"
        );

        let ended = card_message_payload(
            &sample_record(),
            None,
            false,
            Some("lyrics_9.jpg"),
            None,
            vec![serde_json::json!({"id": "123"})],
        );
        assert_eq!(ended["components"], serde_json::json!([]));
        assert_eq!(ended["attachments"][0]["id"], "123");
    }

    #[test]
    fn parses_attachment_ids_from_cdn_and_media_proxy_urls() {
        let (filename, id) = attachment_id_from_url(
            "https://cdn.discordapp.com/attachments/111/222/lyrics_7.jpg?ex=abc",
        )
        .unwrap();
        assert_eq!(filename, "lyrics_7.jpg");
        assert_eq!(id.get(), 222);

        let (filename, id) =
            attachment_id_from_url("https://media.discordapp.net/attachments/111/333/lyrics_8.jpg")
                .unwrap();
        assert_eq!(filename, "lyrics_8.jpg");
        assert_eq!(id.get(), 333);

        assert!(attachment_id_from_url("attachment://lyrics_7.jpg").is_none());
        assert!(attachment_id_from_url("https://example.com/nope.jpg").is_none());
    }

    #[test]
    fn plans_next_line_and_frame_positions() {
        let lines = sample_lines();
        assert_eq!(next_line_index(&lines, None), Some(0));
        assert_eq!(next_line_index(&lines, Some(0)), Some(1));
        assert_eq!(next_line_index(&lines, Some(3)), None);
        assert_eq!(
            frame_position(&lines, Some(2), Duration::from_secs(5)),
            Duration::from_secs(20)
        );
        assert_eq!(
            frame_position(&lines, None, Duration::from_secs(5)),
            Duration::from_secs(5)
        );

        let mut serial = 0;
        assert_eq!(next_card_filename(&mut serial), "lyrics_1.jpg");
        assert_eq!(next_card_filename(&mut serial), "lyrics_2.jpg");
    }
}
