use poise::{
    CreateReply,
    serenity_prelude::{CreateEmbed, GuildId},
};
use songbird::input::{ChildContainer, Input, YoutubeDl};
use std::process::{Command, Stdio};

use crate::modals::{ActiveTrack, Context, Error};

// Returns the currently playing track for this guild, removing it from state
// if playback has already finished.
pub(crate) async fn active_track(ctx: &Context<'_>) -> Result<(GuildId, ActiveTrack), String> {
    let guild_id = ctx
        .guild_id()
        .ok_or_else(|| "This command only works in a server.".to_owned())?;
    let data = ctx.data().clone();
    let mut tracks = data.active_tracks.lock().await;
    let track = tracks
        .get(&guild_id)
        .ok_or_else(|| "Nothing is playing right now.".to_owned())?;

    if track
        .handle
        .get_info()
        .await
        .is_ok_and(|info| info.playing.is_done())
    {
        tracks.remove(&guild_id);
        return Err("Nothing is playing right now.".to_owned());
    }

    Ok((
        guild_id,
        ActiveTrack {
            handle: track.handle.clone(),
            title: track.title.clone(),
        },
    ))
}

// Slash commands must be acknowledged within 3 seconds, but resolving the song
// and joining the voice channel easily takes longer. Defer immediately and
// edit the deferred response once playback starts, so Discord never shows
// "The application did not respond".
async fn finish(
    ctx: &Context<'_>,
    deferred: bool,
    content: &str,
    embed: Option<CreateEmbed>,
) -> Result<(), Error> {
    let mut builder = poise::CreateReply::default().content(content);
    if let Some(embed) = embed {
        builder = builder.embed(embed);
    }

    if deferred {
        // Send the followup with the embed, then clear the deferred
        // placeholder so only one message remains.
        let handle = ctx.send(builder.clone()).await?;
        handle
            .edit(
                *ctx,
                poise::CreateReply::default().content(""),
            )
            .await?;
    } else {
        ctx.send(builder).await?;
    }
    Ok(())
}

#[poise::command(slash_command, prefix_command)]
pub async fn play(
    ctx: Context<'_>,
    #[description = "Song title or direct URL (http/https) for the track"]
    song: String,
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
    // than Discord's 3-second acknowledgement window.
    let deferred = matches!(ctx, poise::Context::Application(_));
    if deferred {
        ctx.defer_ephemeral().await?;
    }

    let Some(guild_id) = ctx.guild_id() else {
        finish(&ctx, deferred, "This command only works in a server.", None).await?;
        return Ok(());
    };

    let channel_id = ctx.guild().and_then(|guild| {
        guild
            .voice_states
            .get(&ctx.author().id)
            .and_then(|state| state.channel_id)
    });
    let Some(channel_id) = channel_id else {
        finish(&ctx, deferred, "You need to be in a voice channel first.", None).await?;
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
            eprintln!("⚠️  yt-dlp could not resolve song '{song}': {error}");
            finish(
                &ctx,
                deferred,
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

    // Spawn yt-dlp. Its stdout (audio) is piped into Songbird so the stream stays alive
    // even if yt-dlp itself fails to get the stream.
    let child = match Command::new("yt-dlp")
        .args([
            "--no-playlist",
            "--no-progress",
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
            eprintln!("⚠️  Could not start yt-dlp for '{title}': {error}");
            finish(
                &ctx,
                deferred,
                &format!("Could not start yt-dlp: {error}"),
                None,
            )
            .await?;
            return Ok(());
        }
    };

    let input: Input = ChildContainer::from(child).into();

    // Songbird input handler (one lock)
    let call_lock = data.songbird.get_or_insert(guild_id);
    let mut call_guard = call_lock.lock().await;
    let join_result = call_guard.join(channel_id).await;
    if let Err(error) = join_result {
        eprintln!("❌ Could not join your voice channel for guild '{}': {}", guild_id, error);
        finish(
            &ctx,
            deferred,
            &format!("Could not join your voice channel: {error}"),
            None,
        )
        .await?;
        return Ok(());
    }
    // Replace the previous track instead of mixing a second song over it.
    call_guard.stop();
    let track_handle = call_guard.play_input(input);
    drop(call_guard);
    let mut tracks = data.active_tracks.lock().await;
    tracks.insert(
        guild_id,
        ActiveTrack {
            handle: track_handle,
            title: title.clone(),
        },
    );
    drop(tracks);

    let mut embed = CreateEmbed::new().title(title).url(page_url.clone());
    if let Some(image) = image {
        embed = embed.image(image);
    }

    finish(
        &ctx,
        deferred,
        &format!("🎶 Now playing: <{page_url}>"),
        Some(embed),
    )
    .await?;
    Ok(())
}
