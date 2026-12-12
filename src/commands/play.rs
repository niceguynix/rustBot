use poise::{
    CreateReply,
    serenity_prelude::{CreateEmbed, GuildId},
};
use songbird::input::{ChildContainer, Input, YoutubeDl};
use std::process::{Command, Stdio};

use crate::modals::{ActiveTrack, Context, Error};

#[poise::command(slash_command, prefix_command)]
pub async fn play(
    ctx: Context<'_>,
    #[description = "Song title or direct URL"] song: String,
) -> Result<(), Error> {
    ctx.defer().await?;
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

    let Some(guild_id) = ctx.guild_id() else {
        ctx.send(
            CreateReply::default()
                .content("This command only works in a server.")
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    };
    let Some(channel_id) = ctx.guild().and_then(|guild| {
        guild
            .voice_states
            .get(&ctx.author().id)
            .and_then(|state| state.channel_id)
    }) else {
        ctx.send(
            CreateReply::default()
                .content("You need to be in a voice channel first.")
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    };

    let is_url = song
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
        || song
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"));

    let data = ctx.data().clone();
    let mut source = (if is_url {
        YoutubeDl::new(data.http_client.clone(), song.clone())
    } else {
        YoutubeDl::new_search(data.http_client.clone(), song.clone())
    });

    let result = match source.query(1).await {
        Ok(mut results) => results.remove(0),
        Err(error) => {
            eprintln!("yt-dlp could not resolve song '{song}': {error}");
            ctx.send(
                CreateReply::default()
                    .content(format!("Could not find or load that song: {error}"))
                    .ephemeral(true),
            )
            .await?;
            return Ok(());
        }
    };
    let title = result.title.clone().unwrap_or_else(|| song.clone());
    let page_url = result.webpage_url.clone().unwrap_or_else(|| song.clone());
    let image = result.thumbnail.clone();
    // Pipe yt-dlp's audio output directly to Songbird. This uses yt-dlp's own
    // HTTP client for media downloads, which works in the Dokploy container.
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
            eprintln!("Could not start yt-dlp for '{title}': {error}");
            ctx.send(
                CreateReply::default()
                    .content(format!("Could not start yt-dlp: {error}"))
                    .ephemeral(true),
            )
            .await?;
            return Ok(());
        }
    };
    let input: Input = ChildContainer::from(child).into();

    let handler_lock = data.songbird.get_or_insert(guild_id);
    let mut handler = handler_lock.lock().await;
    let join_result = handler.join(channel_id).await;
    drop(handler);
    if let Err(error) = join_result {
        ctx.send(
            CreateReply::default()
                .content(format!("Could not join your voice channel: {error}"))
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }

    let mut active_tracks = data.active_tracks.lock().await;
    let mut handler = handler_lock.lock().await;
    // Replace the previous track instead of mixing a second song over it.
    handler.stop();
    let track = handler.play_input(input);
    drop(handler);

    active_tracks.insert(
        guild_id,
        ActiveTrack {
            handle: track,
            title: title.clone(),
        },
    );
    drop(active_tracks);

    let mut embed = CreateEmbed::new().title(title).url(page_url.clone());
    if let Some(image) = image {
        embed = embed.image(image);
    }

    ctx.send(
        CreateReply::default()
            .content(format!("🎶 Now playing: <{page_url}>"))
            .embed(embed),
    )
    .await?;
    Ok(())
}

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
