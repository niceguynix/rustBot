//! `!nowplaying`: a quick "what's playing" readout.
//!
//! The static sibling of `!controls`: the same track-info embed (title,
//! thumbnail, progress bar, volume, loop state, requester) but without the
//! buttons. It reads the guild's current track, so — like the other music
//! commands — the caller must be listening in the bot's voice channel.

use poise::CreateReply;

use crate::commands::controls::{TrackMeta, track_embed};
use crate::commands::music::guild_queue;
use crate::modals::{Context, Error};

#[poise::command(slash_command, prefix_command, aliases("np"))]
pub async fn nowplaying(ctx: Context<'_>) -> Result<(), Error> {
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

    match track.get_info().await {
        Ok(state) => {
            let embed = track_embed(&state, &meta);
            ctx.send(CreateReply::default().embed(embed)).await?;
        }
        Err(error) => {
            tracing::warn!(%error, "could not read the current track's state");
            ctx.say("Could not read what's playing right now.").await?;
        }
    }
    Ok(())
}
