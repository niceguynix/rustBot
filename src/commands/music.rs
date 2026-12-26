use crate::modals::{Context, Error};
use poise::serenity_prelude;
use songbird::tracks::TrackQueue;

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
