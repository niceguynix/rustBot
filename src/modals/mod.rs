//Shorthand types for poise commands
pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Context<'a> = poise::Context<'a, std::sync::Arc<Data>, Error>;

//Custom User Data Structure
//
// Playback state lives inside songbird: each guild's voice connection handler
// (fetched via `songbird.get_or_insert(guild_id)`) owns a built-in `TrackQueue`
// (the "builtin-queue" feature), so no separate track bookkeeping is needed here.
pub struct Data {
    pub songbird: std::sync::Arc<songbird::Songbird>,
    pub http_client: reqwest::Client,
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
}
