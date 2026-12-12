use std::collections::HashMap;

use songbird::Songbird;
use songbird::tracks::TrackHandle;

//Shorthand types for poise commands
pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Context<'a> = poise::Context<'a, std::sync::Arc<Data>, Error>;

pub struct ActiveTrack {
    pub handle: TrackHandle,
    pub title: String,
}

//Custom User Data Structure
pub struct Data {
    pub songbird: std::sync::Arc<Songbird>,
    pub http_client: reqwest::Client,
    pub active_tracks: tokio::sync::Mutex<HashMap<poise::serenity_prelude::GuildId, ActiveTrack>>,
}
