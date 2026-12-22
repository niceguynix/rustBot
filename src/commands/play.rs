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

    let Some(guild_id) = ctx.guild_id() else {
        ctx.send(
            CreateReply::default()
                .content("This command only works in a server.")
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }

    let Some(channel_id) = ctx
        .guild()
        .and_then(|guild| guild.voice_states.get(&ctx.author().id))
        .and_then(|state| state.channel_id)
    else {
        ctx.send(
            CreateReply::default()
                .content("You need to be in a voice channel first.")
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }

    let is_url = song
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
        || song
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"));

    let data = ctx.data().clone();

    // yt-dlp source: direct HTTP download if the song is a URL, otherwise search.
    let source = if is_url {
        YoutubeDl::new(data.http_client.clone(), song.clone())
    } else {
        YoutubeDl::new_search(data.http_client.clone(), song.clone())
    };

    let result = match source.query(1).await {
        Ok(mut results) => results.remove(0),
        Err(error) => {
            eprintln!("⚠️  yt-dlp could not resolve song '{song}': {error}");
            ctx.send(
                CreateReply::default()
                    .content(format!("Could not find or load that song: {error}"))
                    .ephemeral(true),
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
    let image = match result.thumbnail {
        Some(img) => img.clone(),
        None => song.clone(),
    };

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
        ]
        .arg(&page_url)
        .stdout(Stdio::piped())
        .spawn()
    } {
        Ok(child) => child,
        Err(error) => {
            eprintln!("⚠️  Could not start yt-dlp for '{title}': {error}");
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

    // Songbird input handler (one lock)
    let mut songbird_guard = data.songbird.get_or_insert(guild_id).lock().await;
    let join_result = songbird_guard.join(channel_id).await;
    let handle = match join_result {
        Ok(handler) => handler,
        Err(error) => {
            eprintln!("❌ Could not join your voice channel for guild '{}': {}", guild_id, error);
            ctx.send(
                CreateReply::default()
                    .content(format!("Could not join your voice channel: {error}"))
                    .ephemeral(true),
            )
            .await?;
            return Ok(());
        }
    };
    drop(songbird_guard);
    let active_tracks = data.active_tracks.lock().await;
    let mut active_track_guard = active_tracks.lock().await;
    // Replace the previous track instead of mixing a second song over it.
    active_track_guard.stop();
    drop(active_track_guard);
    active_tracks.insert(
        guild_id,
        ActiveTrack {
            handle,
            title: title.clone(),
        },
    );
    drop(active_tracks);

    let embed = CreateEmbed::new().title(title).url(page_url.clone());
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
