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
}
