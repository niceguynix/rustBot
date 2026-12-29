//! Interactive now-playing control panel.
//!
//! `!controls` posts a single message with an embed (title, thumbnail,
//! progress bar, volume, loop state) and two rows of buttons. Clicking a
//! button performs the matching action on the guild's queue and edits the
//! panel in place, so the UI stays in sync with playback.

use std::sync::atomic::Ordering;
use std::time::Duration;

use poise::{CreateReply, serenity_prelude, serenity_prelude::CreateEmbed};
use songbird::tracks::{LoopState, PlayMode, TrackHandle, TrackResult, TrackState};

use crate::commands::music::guild_queue;
use crate::modals::{Context, Data, Error};

/// Metadata attached to every queued track (via `Track::new_with_data`), so
/// the panel can render title/thumbnail/duration/requester without keeping
/// separate bookkeeping. Read back with [`TrackHandle::data`].
pub struct TrackMeta {
    pub title: String,
    pub page_url: String,
    pub thumbnail: Option<String>,
    pub duration: Option<Duration>,
    pub requested_by: String,
}

/// Discord blurple — the panel's accent colour.
pub(crate) const PANEL_COLOR: u32 = 0x5865F2;
/// Success green for the "queue finished" state.
const DONE_COLOR: u32 = 0x57F287;
/// Width of the progress bar in bar segments.
const BAR_SEGMENTS: usize = 14;

/// Custom-id prefix for every panel button. The event handler ignores
/// interactions whose custom id does not start with it.
pub const ID_PREFIX: &str = "fambot:";

pub(crate) fn fmt_time(total: Duration) -> String {
    let secs = total.as_secs();
    let (hours, minutes, secs) = (secs / 3600, (secs / 60) % 60, secs % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{secs:02}")
    } else {
        format!("{minutes}:{secs:02}")
    }
}

/// The ▰▱ progress bar used by the panel and the synced-lyrics embed.
pub(crate) fn progress_bar(position: Duration, total: Duration) -> String {
    let ratio = (position.as_secs_f64() / total.as_secs_f64().max(1.0)).clamp(0.0, 1.0);
    let filled = (ratio * BAR_SEGMENTS as f64).round() as usize;
    format!(
        "{}{}",
        "▰".repeat(filled),
        "▱".repeat(BAR_SEGMENTS.saturating_sub(filled))
    )
}

/// Builds one button with a `fambot:`-prefixed custom id. Shared by the panel
/// and the pinned now-playing message's buttons (see `handle_panel_click`).
pub(crate) fn button(
    action: &str,
    label: &str,
    emoji: &str,
    style: serenity_prelude::ButtonStyle,
) -> serenity_prelude::CreateButton {
    serenity_prelude::CreateButton::new(format!("{ID_PREFIX}{action}"))
        .label(label)
        // All panel icons are plain unicode, so build the variant directly.
        .emoji(serenity_prelude::ReactionType::Unicode(emoji.to_owned()))
        .style(style)
}

/// The two button rows, reflecting the track's current state (play/pause
/// label, loop highlight).
fn panel_buttons(state: &TrackState) -> Vec<serenity_prelude::CreateActionRow> {
    use serenity_prelude::{ButtonStyle, CreateActionRow};

    let paused = matches!(state.playing, PlayMode::Pause);
    let looping = match state.loops {
        LoopState::Infinite => true,
        LoopState::Finite(count) => count.get() > 0,
    };

    vec![
        CreateActionRow::Buttons(vec![
            button(
                "toggle",
                if paused { "Resume" } else { "Pause" },
                if paused { "▶️" } else { "⏸️" },
                ButtonStyle::Primary,
            ),
            button("skip", "Skip", "⏭️", ButtonStyle::Secondary),
            button("stop", "Stop", "⏹️", ButtonStyle::Danger),
        ]),
        CreateActionRow::Buttons(vec![
            button(
                "loop",
                if looping { "Looping" } else { "Loop" },
                "🔁",
                if looping {
                    ButtonStyle::Success
                } else {
                    ButtonStyle::Secondary
                },
            ),
            button("voldown", "10%", "🔉", ButtonStyle::Secondary),
            button("volup", "10%", "🔊", ButtonStyle::Secondary),
            button("close", "Close", "❌", ButtonStyle::Secondary),
        ]),
    ]
}

/// Toggles infinite looping on a track, based on its current loop state.
async fn toggle_loop(track: &TrackHandle) -> TrackResult<()> {
    let looping = track
        .get_info()
        .await
        .map(|state| match state.loops {
            LoopState::Infinite => true,
            LoopState::Finite(count) => count.get() > 0,
        })
        .unwrap_or(false);
    if looping {
        track.disable_loop()
    } else {
        track.enable_loop()
    }
}

/// Renders the shared track-info embed (title, thumbnail, progress bar, volume,
/// loop state, requester, paused state) from a track's current state. Used by the
/// control panel and by `!nowplaying`, so both stay in sync.
pub(crate) fn track_embed(state: &TrackState, meta: &TrackMeta) -> CreateEmbed {
    let time = match meta.duration {
        Some(total) => format!(
            "`{}`  **{} / {}**",
            progress_bar(state.position, total),
            fmt_time(state.position),
            fmt_time(total)
        ),
        None => format!("⏱️ **{}** elapsed", fmt_time(state.position)),
    };

    let looping = match state.loops {
        LoopState::Infinite => "🔁 looping".to_owned(),
        LoopState::Finite(count) if count.get() > 0 => format!("🔁 ×{}", count.get()),
        LoopState::Finite(_) => String::new(),
    };

    let mut info = format!(
        "🔊 {}%{}",
        (state.volume * 100.0).round() as u32,
        if looping.is_empty() {
            String::new()
        } else {
            format!("  ·  {looping}")
        }
    );
    info.push_str(&format!("  ·  👤 {}", meta.requested_by));
    if matches!(state.playing, PlayMode::Pause) {
        info.push_str("  ·  ⏸️ paused");
    }

    let mut embed = CreateEmbed::new()
        .title(&meta.title)
        .url(&meta.page_url)
        .description(format!("{time}\n{info}"))
        .color(PANEL_COLOR);
    if let Some(thumbnail) = &meta.thumbnail {
        embed = embed.image(thumbnail);
    }
    embed
}

/// Renders the panel for the given track: embed + buttons reflecting its
/// current playback state.
async fn render_panel(
    track: &TrackHandle,
    meta: &TrackMeta,
) -> Result<(CreateEmbed, Vec<serenity_prelude::CreateActionRow>), Error> {
    let state = track.get_info().await?;
    Ok((track_embed(&state, meta), panel_buttons(&state)))
}

#[poise::command(slash_command, prefix_command)]
pub async fn controls(ctx: Context<'_>) -> Result<(), Error> {
    let queue = match guild_queue(&ctx).await {
        Ok(queue) => queue,
        Err(message) => {
            ctx.say(message).await?;
            return Ok(());
        }
    };

    let Some(track) = queue.current() else {
        ctx.say("Nothing is playing right now.").await?;
        return Ok(());
    };
    let meta = track.data::<TrackMeta>();

    let (embed, buttons) = render_panel(&track, &meta).await?;
    ctx.send(CreateReply::default().embed(embed).components(buttons))
        .await?;
    Ok(())
}

/// Answers a rejected click with an ephemeral message (only the clicker sees
/// it), so bystander clicks do not clutter the channel.
async fn reject(
    interaction: &serenity_prelude::ComponentInteraction,
    http: &serenity_prelude::Http,
    message: &str,
) {
    let response = serenity_prelude::CreateInteractionResponse::Message(
        serenity_prelude::CreateInteractionResponseMessage::new()
            .content(message)
            .ephemeral(true),
    );
    if let Err(error) = interaction.create_response(http, response).await {
        tracing::warn!(%error, "could not respond to control panel interaction");
    }
}

/// Acknowledges the interaction so the button's loading state stops; the
/// panel message itself is edited separately afterwards.
async fn acknowledge(
    interaction: &serenity_prelude::ComponentInteraction,
    http: &serenity_prelude::Http,
) {
    if let Err(error) = interaction
        .create_response(
            http,
            serenity_prelude::CreateInteractionResponse::Acknowledge,
        )
        .await
    {
        tracing::warn!(%error, "could not acknowledge control panel interaction");
    }
}

/// Handles clicks on panel buttons. Called from the event handler for
/// `fambot:`-prefixed component interactions. Never surfaces errors: they are
/// logged, or answered ephemerally to the clicker.
pub async fn handle_panel_click(
    serenity_ctx: &serenity_prelude::Context,
    data: &Data,
    interaction: &serenity_prelude::ComponentInteraction,
) {
    let http = &serenity_ctx.http;
    let Some(guild_id) = interaction.guild_id else {
        return; // The panel only exists in servers.
    };
    let Some(action) = interaction.data.custom_id.strip_prefix(ID_PREFIX) else {
        return; // Not one of our buttons.
    };

    // Same listener rule as the music commands: the clicker must be in the
    // voice channel the bot is playing in.
    let Some(call) = data.songbird.get(guild_id) else {
        reject(interaction, http, "Nothing is playing right now.").await;
        return;
    };
    let bot_channel = {
        let guard = call.lock().await;
        guard
            .current_channel()
            .map(|id| serenity_prelude::ChannelId::new(id.0.get()))
    };
    let Some(bot_channel) = bot_channel else {
        reject(interaction, http, "Nothing is playing right now.").await;
        return;
    };
    let queue = {
        let guard = call.lock().await;
        guard.queue().clone()
    };
    if queue.is_empty() {
        reject(interaction, http, "Nothing is playing right now.").await;
        return;
    }

    let user_channel = serenity_ctx.cache.guild(guild_id).and_then(|guild| {
        guild
            .voice_states
            .get(&interaction.user.id)
            .and_then(|state| state.channel_id)
    });
    if user_channel != Some(bot_channel) {
        reject(
            interaction,
            http,
            "You need to be in the voice channel to use the controls.",
        )
        .await;
        return;
    }

    let Some(track) = queue.current() else {
        reject(interaction, http, "Nothing is playing right now.").await;
        return;
    };

    // Lyrics stop button: flag the guild's live-lyrics task to wind down; the
    // message itself stays where it is.
    if action == "lyrics:stop" {
        if let Some(stop) = data.lyrics.lock().await.remove(&guild_id) {
            stop.store(true, Ordering::Relaxed);
        }
        acknowledge(interaction, http).await;
        return;
    }

    // Pinned now-playing buttons: perform the action only — the track-start
    // observer re-renders the pin when the next track begins (or deletes it
    // when the queue drains), so there is nothing to redraw here.
    if let Some(pin_action) = action.strip_prefix("pin:") {
        let result = match pin_action {
            "skip" => queue.skip(),
            "stop" => {
                queue.stop();
                Ok(())
            }
            "loop" => toggle_loop(&track).await,
            _ => return,
        };
        if let Err(error) = result {
            tracing::warn!(action, %error, "now-playing pin action failed");
            reject(interaction, http, &format!("Could not do that: {error}")).await;
            return;
        }
        acknowledge(interaction, http).await;
        return;
    }

    if action == "close" {
        acknowledge(interaction, http).await;
        if let Err(error) = interaction
            .channel_id
            .delete_message(http, interaction.message.id)
            .await
        {
            tracing::warn!(%error, "could not delete control panel");
        }
        return;
    }

    // Run the action first, so failures can be answered ephemerally before
    // acknowledging.
    let result = match action {
        "toggle" => {
            let paused = track
                .get_info()
                .await
                .map(|state| matches!(state.playing, PlayMode::Pause))
                .unwrap_or(false);
            if paused {
                queue.resume()
            } else {
                queue.pause()
            }
        }
        "skip" => queue.skip(),
        "stop" => {
            queue.stop();
            Ok(())
        }
        "loop" => toggle_loop(&track).await,
        "voldown" | "volup" => {
            let delta = if action == "voldown" { -0.1 } else { 0.1 };
            track
                .get_info()
                .await
                .and_then(|state| track.set_volume((state.volume + delta).clamp(0.0, 2.0)))
        }
        _ => return, // Unknown button id; ignore.
    };

    if let Err(error) = result {
        tracing::warn!(action, %error, "control panel action failed");
        reject(interaction, http, &format!("Could not do that: {error}")).await;
        return;
    }

    acknowledge(interaction, http).await;

    // Skipping hands the queue to the next track asynchronously: songbird's
    // queue handler pops the ended track only when its End event fires. Give
    // it a moment so the panel renders the new current track instead of the
    // one that just ended.
    if action == "skip" {
        tokio::time::sleep(Duration::from_millis(400)).await;
    }

    match queue.current() {
        Some(track) => {
            let meta = track.data::<TrackMeta>();
            match render_panel(&track, &meta).await {
                Ok((embed, buttons)) => {
                    if let Err(error) = interaction
                        .channel_id
                        .edit_message(
                            http,
                            interaction.message.id,
                            serenity_prelude::EditMessage::new()
                                .embed(embed)
                                .components(buttons),
                        )
                        .await
                    {
                        tracing::warn!(%error, "could not update control panel");
                    }
                }
                Err(error) => tracing::warn!(%error, "could not render control panel"),
            }
        }
        None => {
            // Queue emptied (skip/stop on the last track): finish the panel.
            let embed = CreateEmbed::new()
                .title("✅ Queue finished")
                .description("Thanks for listening! 👋")
                .color(DONE_COLOR);
            if let Err(error) = interaction
                .channel_id
                .edit_message(
                    http,
                    interaction.message.id,
                    serenity_prelude::EditMessage::new()
                        .embed(embed)
                        .components(Vec::new()),
                )
                .await
            {
                tracing::warn!(%error, "could not finish control panel");
            }
        }
    }
}
