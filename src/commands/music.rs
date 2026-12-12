use crate::modals::{Context, Error};

use super::play::active_track;

#[poise::command(slash_command, prefix_command)]
pub async fn pause(ctx: Context<'_>) -> Result<(), Error> {
    let (_, track) = match active_track(&ctx).await {
        Ok(active) => active,
        Err(message) => {
            ctx.say(message).await?;
            return Ok(());
        }
    };

    match track.handle.pause() {
        Ok(()) => ctx.say(format!("⏸️ Paused: **{}**", track.title)).await?,
        Err(error) => {
            ctx.say(format!("Could not pause playback: {error}"))
                .await?
        }
    };
    Ok(())
}

#[poise::command(slash_command, prefix_command)]
pub async fn resume(ctx: Context<'_>) -> Result<(), Error> {
    let (_, track) = match active_track(&ctx).await {
        Ok(active) => active,
        Err(message) => {
            ctx.say(message).await?;
            return Ok(());
        }
    };

    match track.handle.play() {
        Ok(()) => ctx.say(format!("▶️ Resumed: **{}**", track.title)).await?,
        Err(error) => {
            ctx.say(format!("Could not resume playback: {error}"))
                .await?
        }
    };
    Ok(())
}

#[poise::command(slash_command, prefix_command)]
pub async fn stop(ctx: Context<'_>) -> Result<(), Error> {
    let (guild_id, track) = match active_track(&ctx).await {
        Ok(active) => active,
        Err(message) => {
            ctx.say(message).await?;
            return Ok(());
        }
    };

    match track.handle.stop() {
        Ok(()) => {
            ctx.data().active_tracks.lock().await.remove(&guild_id);
            ctx.say(format!("⏹️ Stopped: **{}**", track.title)).await?;
        }
        Err(error) => {
            ctx.say(format!("Could not stop playback: {error}")).await?;
        }
    };
    Ok(())
}
