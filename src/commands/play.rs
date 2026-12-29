use async_trait::async_trait;
use poise::{CreateReply, serenity_prelude::CreateEmbed};
use songbird::input::{
    AudioStream, AudioStreamError, Compose, Input, LiveInput, YoutubeDl, core::io::MediaSource,
};
use songbird::tracks::Track;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use crate::cache::{AudioCache, CacheWriter, cache_key};
use crate::commands::controls::TrackMeta;
use crate::modals::{Context, Error};
use crate::track_events;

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

/// Pipes a spawned `yt-dlp` process into Songbird while watching its exit
/// status, so mid-stream failures (HTTP 403s, dead streams, removed videos)
/// are reported instead of looking like a normal track end.
///
/// This mirrors Songbird's own `ChildContainer` path — a blocking `MediaSource`
/// read on Songbird's worker threads — with two additions: when the stream hits
/// EOF the child's exit status is checked (a non-zero exit posts a notice in
/// the channel music was played from), and when Songbird drops the input
/// (skip, stop, disconnect) the child is killed instead of left running.
struct YtdlpSource {
    /// `None` once the stream ended and the child was handed to the exit-status
    /// watcher.
    child: Option<std::process::Child>,
    token: String,
    channel: poise::serenity_prelude::ChannelId,
    title: String,
    runtime: tokio::runtime::Handle,
    /// Local-cache download (see [`crate::cache`]): the streamed audio is
    /// tee'd into a `.part` file, finalized when the track ends cleanly, and
    /// discarded when playback stops before it ends.
    cache_write: Option<CacheWriter>,
}

impl YtdlpSource {
    /// The stream hit EOF: yt-dlp closed stdout, so it is finished or dead.
    /// Reap it off Songbird's threads and report a non-zero exit as a failure.
    fn on_stream_end(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        let runtime = self.runtime.clone();
        let notify_runtime = runtime.clone();
        let token = self.token.clone();
        let channel = self.channel;
        let title = std::mem::take(&mut self.title);
        let cache_write = self.cache_write.take();
        runtime.spawn_blocking(move || {
            let status = child.wait();
            let success = matches!(&status, Ok(code) if code.success());
            // Finalize the cache download now that the process has finished:
            // a clean exit means the file is complete, a failed one discards
            // the partial download.
            if let Some(writer) = cache_write {
                writer.finish(success);
            }
            match status {
                Ok(status) if !status.success() => {
                    tracing::warn!(title = %title, %status, "yt-dlp exited non-zero while streaming");
                    notify_runtime.spawn(async move {
                        let http = poise::serenity_prelude::Http::new(&token);
                        let content = format!("⚠️ Could not finish playing **{title}**.");
                        if let Err(error) = channel
                            .send_message(
                                &http,
                                poise::serenity_prelude::CreateMessage::new().content(content),
                            )
                            .await
                        {
                            tracing::warn!(%error, "could not send track failure notice");
                        }
                    });
                }
                // Clean exit: the track simply ended.
                Ok(_) => {}
                Err(error) => tracing::warn!(%error, "could not wait for yt-dlp process"),
            }
        });
    }
}

impl std::io::Read for YtdlpSource {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let Some(stdout) = self.child.as_mut().and_then(|child| child.stdout.as_mut()) else {
            return Ok(0);
        };
        let read = stdout.read(buf)?;
        // Tee the audio into the local cache while Songbird plays it. Writes
        // are best-effort: a full or broken disk must never break playback.
        if read > 0
            && let Some(writer) = self.cache_write.as_mut()
        {
            writer.write(&buf[..read]);
        }
        // A zero-length read on a non-empty buffer is EOF: yt-dlp closed stdout.
        if read == 0 && !buf.is_empty() {
            self.on_stream_end();
        }
        Ok(read)
    }
}

impl std::io::Seek for YtdlpSource {
    fn seek(&mut self, _pos: std::io::SeekFrom) -> std::io::Result<u64> {
        Err(std::io::Error::other(
            "yt-dlp stream does not support seeking",
        ))
    }
}

impl MediaSource for YtdlpSource {
    fn is_seekable(&self) -> bool {
        false
    }

    fn byte_len(&self) -> Option<u64> {
        None
    }
}

impl Drop for YtdlpSource {
    fn drop(&mut self) {
        // Songbird stopped reading (skip, stop, disconnect): kill yt-dlp so it
        // is not left running. A stream that already ended has taken the child.
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        // Playback stopped before the track ended: the cache download is
        // incomplete, so discard the partial file.
        if let Some(writer) = self.cache_write.take() {
            writer.discard();
        }
    }
}

/// Spawns the `yt-dlp` process that streams a song's audio to stdout. Shared by
/// the initial stream (in [`play`]) and the recreate-composer ([`YtdlpCompose`])
/// so that looping re-streams with exactly the same arguments.
fn spawn_ytdlp(yt_dlp_args: &[String], page_url: &str) -> std::io::Result<std::process::Child> {
    Command::new("yt-dlp")
        .args(yt_dlp_args)
        .args([
            // --no-playlist keeps yt-dlp to a single video; --quiet keeps its
            // progress chatter out of the logs (audio still flows via stdout).
            "--no-playlist",
            "--quiet",
            "-f",
            "ba[abr>0][vcodec=none]/best",
            "-o",
            "-",
        ])
        .arg(page_url)
        .stdout(Stdio::piped())
        .spawn()
}

/// Recreate recipe for the yt-dlp stream.
///
/// Songbird's live streams cannot be rewound: looping seeks back to the start of
/// the track, and for a non-seekable source Songbird re-creates the stream via
/// [`Compose::create`] instead. Without a composer, enabling loop would fail to
/// rewind (the track would just end). This re-spawns `yt-dlp` with the same
/// arguments, so looping streams the song again from the beginning.
struct YtdlpCompose {
    /// `yt-dlp` arguments (cookies, proxy, player client) shared with the first stream.
    yt_dlp_args: Vec<String>,
    page_url: String,
    token: String,
    channel: poise::serenity_prelude::ChannelId,
    title: String,
    runtime: tokio::runtime::Handle,
    /// Local-cache recipe (see [`crate::cache`]): each recreated stream opens a
    /// fresh `.part` writer when none is in progress, so looping a song that
    /// was never cached can still populate the cache.
    cache: Option<AudioCache>,
    cache_key: Option<String>,
}

#[async_trait]
impl Compose for YtdlpCompose {
    fn create(&mut self) -> Result<AudioStream<Box<dyn MediaSource>>, AudioStreamError> {
        let child = spawn_ytdlp(&self.yt_dlp_args, &self.page_url)
            .map_err(|error| AudioStreamError::Fail(Box::new(error)))?;
        // Opens a fresh writer only when no download for this song is in
        // progress; otherwise the recreated stream just plays live.
        let cache_write = match (self.cache.as_ref(), self.cache_key.as_deref()) {
            (Some(cache), Some(key)) => cache.writer(key),
            _ => None,
        };
        Ok(AudioStream {
            input: Box::new(YtdlpSource {
                child: Some(child),
                token: self.token.clone(),
                channel: self.channel,
                title: self.title.clone(),
                runtime: self.runtime.clone(),
                cache_write,
            }) as Box<dyn MediaSource>,
        })
    }

    async fn create_async(
        &mut self,
    ) -> Result<AudioStream<Box<dyn MediaSource>>, AudioStreamError> {
        // Spawning the process is quick and synchronous; [`should_create_async`]
        // is false, so Songbird calls [`Self::create`] on its blocking pool.
        self.create()
    }

    fn should_create_async(&self) -> bool {
        false
    }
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
    // Shared env-configured args (cookies, proxy, player client) apply here too.
    let mut source = if is_url {
        YoutubeDl::new(data.http_client.clone(), song.clone())
    } else {
        YoutubeDl::new_search(data.http_client.clone(), song.clone())
    }
    .user_args(data.yt_dlp.args().to_vec());

    let result = match source.query(1).await {
        Ok(mut results) => results.remove(0),
        Err(error) => {
            let error_text = error.to_string();
            let bot_check =
                error_text.contains("Sign in to confirm") || error_text.contains("not a bot");
            tracing::warn!(
                guild_id = guild_id.get(),
                user_id = ctx.author().id.get(),
                song = %song,
                %error,
                "yt-dlp could not resolve song"
            );
            let reply = if bot_check {
                let hint = if data.yt_dlp.has_cookies() {
                    "YouTube rejected the configured cookies — refresh the cookie secret and redeploy."
                } else {
                    "YouTube is blocking the bot's server IP (bot check). Set YTDLP_COOKIES_B64 (base64 of a signed-in cookies.txt) or YTDLP_COOKIES_FILE in the deployment."
                };
                format!("YouTube is asking the bot to sign in, so that song couldn't load. {hint}")
            } else {
                format!("Could not find or load that song: {error}")
            };
            finish(&ctx, &reply, None).await?;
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

    // Local audio cache (see crate::cache): a finalized file for this track
    // replays instantly from disk — no yt-dlp audio process, and a seekable
    // source (looping/seeking work natively). Otherwise the live stream is
    // tee'd into the cache while it plays and finalized when the track ends
    // cleanly, so the next play of the song is instant.
    let cache = data.cache.clone();
    let song_key = cache.as_ref().map(|_| cache_key(&page_url));
    let cached_file = song_key
        .as_deref()
        .and_then(|key| cache.as_ref().and_then(|cache| cache.find(key)));

    let input: Input = if let Some(path) = cached_file {
        tracing::info!(path = %path.display(), title = %title, "playing cached track");
        // songbird::input::File is seekable, so looping rewinds by seeking —
        // no recreate-composer needed for cached tracks.
        songbird::input::File::new(path).into()
    } else {
        // Recreate recipe: lets Songbird re-spawn yt-dlp when it needs to rewind the
        // non-seekable stream — which is exactly what looping does (seek back to the
        // start). Built before the first spawn so both share the same arguments.
        let compose = YtdlpCompose {
            yt_dlp_args: data.yt_dlp.args().to_vec(),
            page_url: page_url.clone(),
            token: data.token.clone(),
            channel: ctx.channel_id(),
            title: title.clone(),
            runtime: tokio::runtime::Handle::current(),
            cache: cache.clone(),
            cache_key: song_key.clone(),
        };

        // Spawn yt-dlp. Its stdout (audio) is piped into Songbird through
        // YtdlpSource, which watches the process exit status so mid-stream failures
        // are reported instead of looking like a normal track end.
        let child = match spawn_ytdlp(&compose.yt_dlp_args, &page_url) {
            Ok(child) => child,
            Err(error) => {
                tracing::warn!(guild_id = guild_id.get(), title = %title, %error, "could not start yt-dlp");
                finish(&ctx, &format!("Could not start yt-dlp: {error}"), None).await?;
                return Ok(());
            }
        };

        // Start the cache download alongside playback. `None` when caching is
        // disabled, or when another play of the same song is already writing
        // the file (two writers would interleave).
        let cache_write = song_key
            .as_deref()
            .and_then(|key| cache.as_ref().and_then(|cache| cache.writer(key)));

        Input::Live(
            LiveInput::Raw(AudioStream {
                input: Box::new(YtdlpSource {
                    child: Some(child),
                    token: data.token.clone(),
                    channel: ctx.channel_id(),
                    title: title.clone(),
                    runtime: tokio::runtime::Handle::current(),
                    cache_write,
                }) as Box<dyn MediaSource>,
            }),
            // The composer lets Songbird recreate the stream on a backward seek
            // (looping); without it, looping a live yt-dlp track cannot rewind.
            Some(Box::new(compose)),
        )
    };

    // Attach metadata to the track so the control panel (!controls) and the
    // track-start observers can render title, thumbnail, duration and requester
    // without separate bookkeeping.
    let mut track = Track::new_with_data(
        input,
        Arc::new(TrackMeta {
            title: title.clone(),
            page_url: page_url.clone(),
            thumbnail: image.clone(),
            duration: result.duration.map(Duration::from_secs_f64),
            requested_by: ctx.author().name.clone(),
        }),
    );

    // Observe the track's lifecycle (announce, pin, presence on start; cleanup
    // on drain). Attached before enqueue: the first track of a session starts
    // playing inside the enqueue call, so later attachment would miss it.
    track_events::attach(
        &mut track,
        guild_id,
        ctx.serenity_context().clone(),
        data.clone(),
    );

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

    // Remember the text channel for out-of-band notices about this guild's
    // playback (track-start announcements, the pinned now-playing message,
    // track failures, auto-disconnect notices). Set *before* enqueue: the
    // first track's start observer reads this the moment playback begins.
    data.notify_channels
        .lock()
        .await
        .insert(guild_id, ctx.channel_id());

    // Gapless playback: when the duration is known, songbird preloads the
    // *next* track 5s before this one ends (its SongPreloader), shrinking the
    // silence between tracks to near zero.
    let preload = result
        .duration
        .map(Duration::from_secs_f64)
        .map(|total| total.saturating_sub(Duration::from_secs(5)));
    call_guard.enqueue_with_preload(track, preload);
    let position = call_guard.queue().len();
    tracing::info!(guild_id = guild_id.get(), position, title = %title, "track queued");
    drop(call_guard);

    // The first track's start announcement (track-start observer) lands a
    // moment later, so the reply stays embed-only to avoid a duplicate
    // "now playing" line. Queued tracks get a position notice instead.
    let content = if position <= 1 {
        String::new()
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
