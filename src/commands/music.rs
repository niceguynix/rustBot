use crate::modals::{Context, Error};
use songbird::tracks::TrackQueue;

// Fetches the built-in queue of this guild's voice connection. TrackQueue is
// cloneable (it is an Arc over shared state), so it can be handed out after
// the connection lock is released.
async fn guild_queue(ctx: &Context<'_>) -> Result<TrackQueue, String> {
    let guild_id = ctx
        .guild_id()
        .ok_or_else(|| "This command only works in a server.".to_owned())?;
    let data = ctx.data().clone();
    let call = data
        .songbird
        .get(guild_id)
        .ok_or_else(|| "Nothing is playing right now.".to_owned())?;

    let guard = call.lock().await;
    if guard.current_channel().is_none() {
        return Err("Nothing is playing right now.".to_owned());
    }
    let queue = guard.queue().clone();
    if queue.is_empty() {
        return Err("Nothing is playing right now.".to_owned());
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

    match queue.pause() {
        Ok(()) => ctx.say("⏸️ Paused playback.").await?,
        Err(error) => {
            ctx.say(format!("Could not pause playback: {error}"))
                .await?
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

    match queue.resume() {
        Ok(()) => ctx.say("▶️ Resumed playback.").await?,
        Err(error) => {
            ctx.say(format!("Could not resume playback: {error}"))
                .await?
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

    let had_more = queue.len() > 1;
    match queue.skip() {
        Ok(()) if had_more => ctx.say("⏭️ Skipped to the next track.").await?,
        Ok(()) => ctx.say("⏭️ Skipped the last track — the queue is now empty.").await?,
        Err(error) => {
            ctx.say(format!("Could not skip playback: {error}")).await?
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
    ctx.say("⏹️ Stopped playback and cleared the queue.").await?;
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
        ctx.say(format!("🎶 {remaining} more track(s) in the queue.")).await?;
    }
    Ok(())
}