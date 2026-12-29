use crate::commands::controls::TrackMeta;
use crate::modals::{Context, Data, Error};
use crate::track_events::listening_name;
use poise::serenity_prelude;
use songbird::tracks::{LoopState, TrackQueue};

// Identifiers for structured log fields (guild id is 0 outside a server,
// which the commands already reject before acting).
fn log_ids(ctx: &Context<'_>) -> (u64, u64) {
    (
        ctx.guild_id().map_or(0, |guild| guild.get()),
        ctx.author().id.get(),
    )
}

// Fetches the built-in queue of this guild's voice connection, enforcing that
// the caller is one of the listeners: they must be in the same voice channel
// as the bot, so bystanders elsewhere in the server cannot control playback.
// TrackQueue is cloneable (it is an Arc over shared state), so it can be
// handed out after the connection lock is released.
pub(crate) async fn guild_queue(ctx: &Context<'_>) -> Result<TrackQueue, String> {
    let guild_id = ctx
        .guild_id()
        .ok_or_else(|| "This command only works in a server.".to_owned())?;
    let data = ctx.data().clone();
    let call = data
        .songbird
        .get(guild_id)
        .ok_or_else(|| "Nothing is playing right now.".to_owned())?;

    let guard = call.lock().await;
    let bot_channel = match guard.current_channel() {
        Some(channel) => channel,
        None => return Err("Nothing is playing right now.".to_owned()),
    };
    let queue = guard.queue().clone();
    if queue.is_empty() {
        return Err("Nothing is playing right now.".to_owned());
    }
    drop(guard);

    // songbird ids are newtypes over NonZeroU64; compare via serenity ids.
    let bot_channel = serenity_prelude::ChannelId::new(bot_channel.0.get());
    let user_channel = ctx.guild().and_then(|guild| {
        guild
            .voice_states
            .get(&ctx.author().id)
            .and_then(|state| state.channel_id)
    });
    if user_channel != Some(bot_channel) {
        return Err("You need to be in the voice channel to use music commands.".to_owned());
    }

    Ok(queue)
}

#[poise::command(slash_command, prefix_command)]
pub async fn pause(ctx: Context<'_>) -> Result<(), Error> {
    let queue = match guild_queue(&ctx).await {
        Ok(queue) => queue,
        Err(message) => {
            ctx.say(message).await?;
            return Ok(());
        }
    };

    let (guild_id, user_id) = log_ids(&ctx);
    match queue.pause() {
        Ok(()) => {
            tracing::info!(guild_id, user_id, "playback paused");
            ctx.say("⏸️ Paused playback.").await?;
        }
        Err(error) => {
            tracing::warn!(guild_id, user_id, %error, "could not pause playback");
            ctx.say(format!("Could not pause playback: {error}"))
                .await?;
        }
    };
    Ok(())
}

#[poise::command(slash_command, prefix_command)]
pub async fn resume(ctx: Context<'_>) -> Result<(), Error> {
    let queue = match guild_queue(&ctx).await {
        Ok(queue) => queue,
        Err(message) => {
            ctx.say(message).await?;
            return Ok(());
        }
    };

    let (guild_id, user_id) = log_ids(&ctx);
    match queue.resume() {
        Ok(()) => {
            tracing::info!(guild_id, user_id, "playback resumed");
            ctx.say("▶️ Resumed playback.").await?;
        }
        Err(error) => {
            tracing::warn!(guild_id, user_id, %error, "could not resume playback");
            ctx.say(format!("Could not resume playback: {error}"))
                .await?;
        }
    };
    Ok(())
}

#[poise::command(slash_command, prefix_command)]
pub async fn skip(ctx: Context<'_>) -> Result<(), Error> {
    let queue = match guild_queue(&ctx).await {
        Ok(queue) => queue,
        Err(message) => {
            ctx.say(message).await?;
            return Ok(());
        }
    };

    let (guild_id, user_id) = log_ids(&ctx);
    let had_more = queue.len() > 1;
    match queue.skip() {
        Ok(()) if had_more => {
            tracing::info!(guild_id, user_id, "skipped to next track");
            ctx.say("⏭️ Skipped to the next track.").await?;
        }
        Ok(()) => {
            tracing::info!(guild_id, user_id, "skipped last track, queue is now empty");
            ctx.say("⏭️ Skipped the last track — the queue is now empty.")
                .await?;
        }
        Err(error) => {
            tracing::warn!(guild_id, user_id, %error, "could not skip playback");
            ctx.say(format!("Could not skip playback: {error}")).await?;
        }
    };
    Ok(())
}

#[poise::command(slash_command, prefix_command)]
pub async fn stop(ctx: Context<'_>) -> Result<(), Error> {
    let queue = match guild_queue(&ctx).await {
        Ok(queue) => queue,
        Err(message) => {
            ctx.say(message).await?;
            return Ok(());
        }
    };

    // Stops the current track and clears everything still queued.
    queue.stop();
    let (guild_id, user_id) = log_ids(&ctx);
    tracing::info!(guild_id, user_id, "stopped playback and cleared queue");
    ctx.say("⏹️ Stopped playback and cleared the queue.")
        .await?;
    Ok(())
}

#[poise::command(slash_command, prefix_command)]
pub async fn queue(ctx: Context<'_>) -> Result<(), Error> {
    let queued = match guild_queue(&ctx).await {
        Ok(queue) => queue,
        Err(message) => {
            ctx.say(message).await?;
            return Ok(());
        }
    };

    let remaining = queued.len().saturating_sub(1);
    if remaining == 0 {
        ctx.say("🎶 Nothing else is queued.").await?;
    } else {
        ctx.say(format!("🎶 {remaining} more track(s) in the queue."))
            .await?;
    }
    Ok(())
}

#[poise::command(slash_command, prefix_command)]
pub async fn volume(
    ctx: Context<'_>,
    #[description = "Volume as a percentage (0-200); 100 is the normal level"] level: u16,
) -> Result<(), Error> {
    if level > 200 {
        ctx.say("Volume must be between 0 and 200.").await?;
        return Ok(());
    }

    let queue = match guild_queue(&ctx).await {
        Ok(queue) => queue,
        Err(message) => {
            ctx.say(message).await?;
            return Ok(());
        }
    };

    // songbird's volume is per-track and defaults to 100%, so this applies to
    // the current track only; newly queued tracks start back at the default.
    let Some(track) = queue.current() else {
        ctx.say("Nothing is playing right now.").await?;
        return Ok(());
    };

    let (guild_id, user_id) = log_ids(&ctx);
    match track.set_volume(f32::from(level) / 100.0) {
        Ok(()) => {
            tracing::info!(guild_id, user_id, level, "volume changed");
            ctx.say(format!("🔊 Volume set to {level}%.")).await?;
        }
        Err(error) => {
            tracing::warn!(guild_id, user_id, %error, "could not set volume");
            ctx.say(format!("Could not set volume: {error}")).await?;
        }
    };
    Ok(())
}

/// Toggles looping of the current track, or sets it explicitly.
///
/// Renamed to `loop` because `loop` is a Rust keyword; the function is `loop_`.
/// Looping rewinds the track, which for the live yt-dlp stream means Songbird
/// re-creates it via the recreate-composer attached in `!play` (see `play.rs`).
#[poise::command(slash_command, prefix_command, rename = "loop")]
pub async fn loop_(
    ctx: Context<'_>,
    #[description = "on or off — omit to toggle"] state: Option<String>,
) -> Result<(), Error> {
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

    // Work out the requested end state; toggling flips whatever is set now.
    let requested = state
        .as_deref()
        .map(|value| value.trim().to_ascii_lowercase());
    let target = match requested.as_deref() {
        None | Some("") => {
            let looping = track
                .get_info()
                .await
                .map(|info| match info.loops {
                    LoopState::Infinite => true,
                    LoopState::Finite(count) => count.get() > 0,
                })
                .unwrap_or(false);
            !looping
        }
        Some("on") | Some("1") => true,
        Some("off") | Some("0") => false,
        Some(other) => {
            ctx.say(format!(
                "Unknown loop state `{other}`. Use `on`, `off`, or nothing to toggle."
            ))
            .await?;
            return Ok(());
        }
    };

    let (guild_id, user_id) = log_ids(&ctx);
    let result = if target {
        track.enable_loop()
    } else {
        track.disable_loop()
    };

    match result {
        Ok(()) => {
            tracing::info!(guild_id, user_id, looping = target, "loop updated");
            let message = if target {
                "🔁 Looping the current track."
            } else {
                "🔁 Loop turned off."
            };
            ctx.say(message).await?;
        }
        Err(error) => {
            tracing::warn!(guild_id, user_id, %error, "could not update loop");
            ctx.say(format!("Could not update loop: {error}")).await?;
        }
    }
    Ok(())
}

/// Disconnects the bot from its voice channel and clears the guild's queue.
///
/// Mirrors the automatic disconnect (last listener leaves): only a listener in
/// the bot's voice channel may disconnect it, the pinned now-playing message and
/// the remembered notice channel are cleaned up, and the bot-wide listening
/// presence is repointed at another server's track (or cleared).
#[poise::command(slash_command, prefix_command, aliases("leave", "dc"))]
pub async fn disconnect(ctx: Context<'_>) -> Result<(), Error> {
    let Some(guild_id) = ctx.guild_id() else {
        ctx.say("This command only works in a server.").await?;
        return Ok(());
    };
    let data = ctx.data().clone();

    let call = match data.songbird.get(guild_id) {
        Some(call) => call,
        None => {
            ctx.say("The bot isn't connected to a voice channel.")
                .await?;
            return Ok(());
        }
    };

    // Listener rule: only someone in the bot's voice channel may disconnect it.
    let bot_channel = {
        let guard = call.lock().await;
        guard.current_channel()
    };
    let Some(bot_channel) = bot_channel else {
        ctx.say("The bot isn't connected to a voice channel.")
            .await?;
        return Ok(());
    };
    // songbird ids are newtypes over NonZeroU64; compare via serenity ids.
    let bot_channel = serenity_prelude::ChannelId::new(bot_channel.0.get());
    let user_channel = ctx.guild().and_then(|guild| {
        guild
            .voice_states
            .get(&ctx.author().id)
            .and_then(|state| state.channel_id)
    });
    if user_channel != Some(bot_channel) {
        ctx.say("You need to be in the voice channel to use this command.")
            .await?;
        return Ok(());
    }

    // Tear down this guild's UI state before dropping the connection, so the
    // track-end observers (if they fire) find nothing left to clean up.
    if let Some(pin) = data.pins.lock().await.remove(&guild_id) {
        let http = &ctx.serenity_context().http;
        if let Err(error) = pin.channel.delete_message(http, pin.message).await {
            tracing::warn!(%error, "could not delete now-playing pin on disconnect");
        }
    }
    data.notify_channels.lock().await.remove(&guild_id);

    // Drop the voice connection and the guild's queue.
    if let Err(error) = data.songbird.remove(guild_id).await {
        tracing::warn!(guild_id = guild_id.get(), %error, "could not disconnect from voice");
        ctx.say(format!("Could not disconnect: {error}")).await?;
        return Ok(());
    }

    // Presence is bot-wide: point it at another guild's track if one is playing,
    // otherwise clear it.
    let fallback = other_playing_title(&data, guild_id).await;
    let activity =
        fallback.map(|title| serenity_prelude::ActivityData::listening(listening_name(&title)));
    ctx.serenity_context().set_activity(activity);

    tracing::info!(guild_id = guild_id.get(), "disconnected from voice channel");
    ctx.say("👋 Disconnected from the voice channel.").await?;
    Ok(())
}

/// The title of a track playing in a *different* guild, if any — used to keep the
/// bot-wide listening presence accurate after this guild's playback ends.
async fn other_playing_title(data: &Data, skip: serenity_prelude::GuildId) -> Option<String> {
    // songbird keys its calls by its own id type; serenity's converts in.
    let own_id = songbird::id::GuildId::from(skip);
    for (guild_id, call) in data.songbird.iter() {
        if guild_id == own_id {
            continue;
        }
        let guard = call.lock().await;
        if let Some(current) = guard.queue().current() {
            return Some(current.data::<TrackMeta>().title.clone());
        }
    }
    None
}
