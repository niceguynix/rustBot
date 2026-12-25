use poise::{CreateReply, serenity_prelude::CreateEmbed};
use songbird::input::{ChildContainer, Input, YoutubeDl};
use std::process::{Command, Stdio};

use crate::modals::{Context, Error};

// Slash commands must be acknowledged within 3 seconds, but resolving the song
// and joining the voice channel easily takes longer. Defer immediately; poise
// then edits the deferred response in place with the final result, keeping
// everything in one message with the thumbnail embed.
async fn finish(ctx: &Context<'_>, content: &str, embed: Option<CreateEmbed>) -> Result<(), Error> {
    let mut builder = poise::CreateReply::default().content(content);
    if let Some(embed) = embed {
        builder = builder.embed(embed);
    }

    // For slash commands, poise edits the deferred ephemeral response in
    // place (it knows an initial response was already sent); for prefix
    // commands it sends a normal message.
    ctx.send(builder).await?;
    Ok(())
}

#[poise::command(slash_command, prefix_command, user_cooldown = 10)]
pub async fn play(
    ctx: Context<'_>,
    #[description = "Song title or direct URL (http/https) for the track"] song: String,
) -> Result<(), Error> {
    let song = song.trim().to_owned();
    if song.is_empty() {
        ctx.send(
            CreateReply::default()
                .content("Enter a song title or a direct URL.")
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }

    // Defer slash interactions immediately: resolving the song takes longer
    // than Discord's 3-second acknowledgement window. poise marks the context
    // as deferred, so later sends edit this deferred response in place.
    let deferred = matches!(ctx, poise::Context::Application(_));
    if deferred {
        ctx.defer_ephemeral().await?;
    }

    let Some(guild_id) = ctx.guild_id() else {
        finish(&ctx, "This command only works in a server.", None).await?;
        return Ok(());
    };

    let channel_id = ctx.guild().and_then(|guild| {
        guild
            .voice_states
            .get(&ctx.author().id)
            .and_then(|state| state.channel_id)
    });
    let Some(channel_id) = channel_id else {
        finish(&ctx, "You need to be in a voice channel first.", None).await?;
        return Ok(());
    };

    let is_url = song
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
        || song
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"));

    let data = ctx.data().clone();

    // yt-dlp source: direct HTTP download if the song is a URL, otherwise search.
    let mut source = if is_url {
        YoutubeDl::new(data.http_client.clone(), song.clone())
    } else {
        YoutubeDl::new_search(data.http_client.clone(), song.clone())
    };

    let result = match source.query(1).await {
        Ok(mut results) => results.remove(0),
        Err(error) => {
            tracing::warn!(
                guild_id = guild_id.get(),
                user_id = ctx.author().id.get(),
                song = %song,
                %error,
                "yt-dlp could not resolve song"
            );
            finish(
                &ctx,
                &format!("Could not find or load that song: {error}"),
                None,
            )
            .await?;
            return Ok(());
        }
    };

    // Normalize metadata; fall back to the song title itself if any field is missing.
    let title = match result.title {
        Some(title) => title.clone(),
        None => song.clone(),
    };
    let page_url = match result.webpage_url {
        Some(page) => page.clone(),
        None => song.clone(),
    };
    let image = result.thumbnail.clone();
    tracing::debug!(title = %title, page_url = %page_url, "resolved track");

    // Spawn yt-dlp. Its stdout (audio) is piped into Songbird so the stream stays alive
    // even if yt-dlp itself fails to get the stream.
    let child = match Command::new("yt-dlp")
        .args([
            // --quiet keeps yt-dlp's own progress chatter (the "[youtube] ..."
            // and "[download] ..." lines on its stderr) out of the logs; real
            // warnings and errors still reach stderr, and audio flows through
            // the piped stdout regardless.
            "--no-playlist",
            "--quiet",
            "-f",
            "ba[abr>0][vcodec=none]/best",
            "-o",
            "-",
        ])
        .arg(&page_url)
        .stdout(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            tracing::warn!(guild_id = guild_id.get(), title = %title, %error, "could not start yt-dlp");
            finish(&ctx, &format!("Could not start yt-dlp: {error}"), None).await?;
            return Ok(());
        }
    };

    let input: Input = ChildContainer::from(child).into();

    // Hold the connection lock across join + enqueue so two concurrent plays
    // cannot interleave and orphan a track. songbird's built-in queue then
    // plays the new input immediately if nothing is playing, or after the
    // current track finishes otherwise.
    let call_lock = data.songbird.get_or_insert(guild_id);
    let mut call_guard = call_lock.lock().await;
    if let Err(error) = call_guard.join(channel_id).await {
        tracing::warn!(guild_id = guild_id.get(), channel_id = channel_id.get(), %error, "could not join voice channel");
        finish(
            &ctx,
            &format!("Could not join your voice channel: {error}"),
            None,
        )
        .await?;
        return Ok(());
    }
    tracing::info!(
        guild_id = guild_id.get(),
        channel_id = channel_id.get(),
        "joined voice channel"
    );
    call_guard.enqueue_input(input).await;
    let position = call_guard.queue().len();
    tracing::info!(guild_id = guild_id.get(), position, title = %title, "track queued");
    drop(call_guard);

    let content = if position <= 1 {
        format!("🎶 Now playing: <{page_url}>")
    } else {
        format!("🎶 Queued at position {position}: **{title}**")
    };

    let mut embed = CreateEmbed::new().title(title).url(page_url);
    if let Some(image) = image {
        embed = embed.image(image);
    }

    finish(&ctx, &content, Some(embed)).await?;
    Ok(())
}
