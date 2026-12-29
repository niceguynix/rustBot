//Shorthand types for poise commands
pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Context<'a> = poise::Context<'a, std::sync::Arc<Data>, Error>;

/// A guild's pinned now-playing message, so it can be edited as tracks change
/// (or deleted when the queue drains).
#[derive(Clone, Copy)]
pub struct PinInfo {
    pub channel: poise::serenity_prelude::ChannelId,
    pub message: poise::serenity_prelude::MessageId,
}

/// A guild's live lyrics sync: the flag its updater task watches to stop
/// (set by `!lyrics` replacements, the ⏹ button, or track changes).
pub type LyricsStop = std::sync::Arc<std::sync::atomic::AtomicBool>;

/// One guild's listening stats for the current session (in-memory; resets on
/// restart). Counted by the track-start observer as tracks begin playing.
#[derive(Default)]
pub struct GuildStats {
    pub tracks_played: u64,
    pub listen_seconds: u64,
    /// Per-requester totals, keyed by display name.
    pub per_user: std::collections::HashMap<String, UserStats>,
}

#[derive(Default)]
pub struct UserStats {
    pub tracks: u64,
    pub seconds: u64,
}

//Custom User Data Structure
//
// Playback state lives inside songbird: each guild's voice connection handler
// (fetched via `songbird.get_or_insert(guild_id)`) owns a built-in `TrackQueue`
// (the "builtin-queue" feature), so no separate track bookkeeping is needed here.
pub struct Data {
    pub songbird: std::sync::Arc<songbird::Songbird>,
    pub http_client: reqwest::Client,
    /// Extra `yt-dlp` arguments from the environment (cookies, proxy,
    /// YouTube player-client overrides, IPv4). Shared by song resolution and
    /// the audio download process.
    pub yt_dlp: crate::ytdlp::Config,
    /// Local audio cache (see [`crate::cache`]): songs are saved while they
    /// stream and replay instantly from disk afterwards. `None` when caching
    /// is disabled via `YTDLP_CACHE_DIR`.
    pub cache: Option<crate::cache::AudioCache>,
    /// Bot token, used to build throwaway serenity `Http` clients for
    /// out-of-band notices posted outside of command handling (track failures,
    /// auto-disconnects). `serenity::Http` is not `Clone`, so notices construct
    /// their own client from this token.
    pub token: String,
    /// Per-guild text channel for out-of-band notices: the channel `!play` was
    /// last used from. Inserted by `!play`, consumed by the auto-disconnect
    /// announcement (removing the entry there also guards against duplicate
    /// announcements when several users leave at once).
    pub notify_channels: tokio::sync::Mutex<
        std::collections::HashMap<
            poise::serenity_prelude::GuildId,
            poise::serenity_prelude::ChannelId,
        >,
    >,
    /// Per-guild pinned now-playing message (see [`PinInfo`]): created by the
    /// track-start observer, edited on each track change, deleted on drain.
    pub pins:
        tokio::sync::Mutex<std::collections::HashMap<poise::serenity_prelude::GuildId, PinInfo>>,
    /// Per-guild live lyrics sync (see [`LyricsStop`]): the stop flag of the
    /// task editing the message `!lyrics` posted.
    pub lyrics:
        tokio::sync::Mutex<std::collections::HashMap<poise::serenity_prelude::GuildId, LyricsStop>>,
    /// Per-guild session listening stats (see [`GuildStats`]).
    pub stats:
        tokio::sync::Mutex<std::collections::HashMap<poise::serenity_prelude::GuildId, GuildStats>>,
}
