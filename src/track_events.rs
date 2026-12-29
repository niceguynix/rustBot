//! Track-lifecycle observers: what happens when a track starts or ends.
//!
//! Every queued track carries two event handlers, attached in `!play` *before*
//! the track is enqueued (so even the first track — which starts playing
//! inside the enqueue call — is observed):
//!
//! - **Start** (`TrackEvent::Play`): post a "now playing" announcement in the
//!   channel music was played from, refresh the guild's pinned now-playing
//!   message, and set the bot's listening presence.
//! - **End** (`TrackEvent::End`): once the queue has fully drained, delete the
//!   pinned message and clear the presence (or point it at another guild's
//!   track, since presence is bot-wide).
//!
//! Handlers only hand work to the tokio runtime: songbird's event thread also
//! advances the queue, so it must never block on Discord HTTP calls.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use poise::serenity_prelude::{
    ActivityData, ButtonStyle, ChannelId, CreateActionRow, CreateEmbed, CreateMessage, EditMessage,
    GuildId,
};
use songbird::events::{Event, EventContext, EventData, EventHandler, TrackEvent};
use songbird::tracks::{PlayMode, Track, TrackHandle};

use crate::commands::controls::{PANEL_COLOR, TrackMeta, fmt_time};
use crate::modals::{Data, PinInfo};

/// Observes one track's lifecycle; see the module docs for what each event
/// does. Cloneable so it can be handed to spawned tasks.
#[derive(Clone)]
struct TrackObserver {
    guild_id: GuildId,
    /// Cloneable serenity context: presence updates and HTTP live here.
    serenity: poise::serenity_prelude::Context,
    data: Arc<Data>,
    runtime: tokio::runtime::Handle,
}

/// Attach start/end observers to a track. Must be called *before* the track is
/// enqueued: the first track of a session starts playing inside the enqueue
/// call, so handlers attached afterwards would miss it.
pub(crate) fn attach(
    track: &mut Track,
    guild_id: GuildId,
    serenity: poise::serenity_prelude::Context,
    data: Arc<Data>,
) {
    let runtime = tokio::runtime::Handle::current();
    for event in [TrackEvent::Play, TrackEvent::End] {
        let observer = TrackObserver {
            guild_id,
            serenity: serenity.clone(),
            data: data.clone(),
            runtime: runtime.clone(),
        };
        track.events.add_event(
            EventData::new(Event::Track(event), observer),
            Duration::ZERO,
        );
    }
}

#[async_trait]
impl EventHandler for TrackObserver {
    async fn act(&self, ctx: &EventContext<'_>) -> Option<Event> {
        let EventContext::Track(entries) = ctx else {
            return None;
        };
        // Track-local events carry exactly one (state, handle) entry.
        let (state, handle) = entries.first()?;

        // Hand the real work to the runtime: songbird's event thread must stay
        // free, because it also pops and starts queued tracks.
        match state.playing {
            PlayMode::Play => {
                let observer = self.clone();
                let owned = (*handle).clone();
                self.runtime.spawn(async move {
                    observer.on_track_start(owned).await;
                });
            }
            PlayMode::Stop | PlayMode::End | PlayMode::Errored(_) => {
                let observer = self.clone();
                self.runtime.spawn(async move {
                    observer.on_track_end().await;
                });
            }
            // Pause transitions are not registered for; the wildcard covers
            // future PlayMode variants defensively.
            _ => {}
        }

        // Fire once per track: a later resume must not re-announce.
        Some(Event::Cancel)
    }
}

impl TrackObserver {
    /// A track became the current one: announce it, refresh the pin, and set
    /// the listening presence.
    async fn on_track_start(&self, handle: TrackHandle) {
        // A skip may have raced ahead: only act while this track is current.
        let queue = match self.data.songbird.get(self.guild_id) {
            Some(call) => {
                let guard = call.lock().await;
                guard.queue().clone()
            }
            None => return,
        };
        match queue.current() {
            Some(current) if current.uuid() == handle.uuid() => {}
            _ => return,
        }

        let meta = handle.data::<TrackMeta>();

        // Session listening stats (in-memory; reset on restart). Counted here
        // so every track that actually became current is included, even if the
        // channel notice below cannot be posted.
        {
            let mut stats = self.data.stats.lock().await;
            let entry = stats.entry(self.guild_id).or_default();
            entry.tracks_played += 1;
            let user = entry.per_user.entry(meta.requested_by.clone()).or_default();
            user.tracks += 1;
            if let Some(duration) = meta.duration {
                let seconds = duration.as_secs();
                entry.listen_seconds += seconds;
                user.seconds += seconds;
            }
        }

        // Presence first: "Listening to 🎶 <title>". It doesn't depend on the
        // text channel, so it is set even when no channel is remembered yet.
        self.serenity
            .set_activity(Some(ActivityData::listening(listening_name(&meta.title))));

        let channel = self
            .data
            .notify_channels
            .lock()
            .await
            .get(&self.guild_id)
            .copied();
        let Some(channel) = channel else {
            // No remembered channel: nothing to announce or pin against.
            return;
        };

        // Announcement: every track start is voiced in the channel.
        let content = format!("🎶 Now playing: **{}**", meta.title);
        if let Err(error) = channel
            .send_message(&*self.serenity.http, CreateMessage::new().content(content))
            .await
        {
            tracing::warn!(%error, "could not send track-start notice");
        }

        // Pinned message: created on the first track, edited on later ones.
        self.update_pin(channel, &meta).await;
    }

    /// A track ended or stopped. When nothing is left to play, tear the UI
    /// down; if a next track is up, its own start handler refreshes instead.
    async fn on_track_end(&self) {
        // songbird's built-in queue pops the ended track a moment *after* this
        // handler fires (same event tick, but on songbird's own thread), so
        // let the pop settle before deciding whether the queue has drained.
        tokio::time::sleep(Duration::from_millis(500)).await;

        let drained = match self.data.songbird.get(self.guild_id) {
            Some(call) => {
                let guard = call.lock().await;
                guard.queue().is_empty()
            }
            // Connection gone (auto-disconnect or shutdown): treat as drained.
            None => true,
        };
        if !drained {
            return;
        }

        if let Some(pin) = self.data.pins.lock().await.remove(&self.guild_id)
            && let Err(error) = pin
                .channel
                .delete_message(&*self.serenity.http, pin.message)
                .await
        {
            tracing::warn!(%error, "could not delete now-playing pin");
        }

        // Presence is bot-wide: another guild may still be playing, so point
        // it at that track instead of clearing outright.
        let fallback = self.other_playing_title().await;
        self.serenity
            .set_activity(fallback.map(|title| ActivityData::listening(listening_name(&title))));
    }

    /// The title of a track playing in a *different* guild, if any.
    async fn other_playing_title(&self) -> Option<String> {
        // songbird keys its calls by its own id type; serenity's converts in.
        let own_id = songbird::id::GuildId::from(self.guild_id);
        for (guild_id, call) in self.data.songbird.iter() {
            if guild_id == own_id {
                continue;
            }
            let guard = call.lock().await;
            if let Some(current) = guard.queue().current() {
                return Some(current.data::<TrackMeta>().title.clone());
            }
        }
        None
    }

    /// Edit the guild's pinned now-playing message, or post a fresh one when
    /// there is none (or the old message vanished).
    async fn update_pin(&self, channel: ChannelId, meta: &TrackMeta) {
        let mut description = String::new();
        if let Some(duration) = meta.duration {
            description.push_str(&format!("⏱️ {}  ·  ", fmt_time(duration)));
        }
        description.push_str(&format!("👤 requested by **{}**", meta.requested_by));

        let mut embed = CreateEmbed::new()
            .title(&meta.title)
            .url(&meta.page_url)
            .description(description)
            .color(PANEL_COLOR);
        if let Some(thumbnail) = &meta.thumbnail {
            embed = embed.image(thumbnail);
        }

        let existing = self.data.pins.lock().await.get(&self.guild_id).copied();
        if let Some(pin) = existing {
            match pin
                .channel
                .edit_message(
                    &*self.serenity.http,
                    pin.message,
                    EditMessage::new().embed(embed.clone()),
                )
                .await
            {
                Ok(_) => return,
                Err(error) => {
                    tracing::warn!(%error, "now-playing pin could not be updated; reposting");
                    self.data.pins.lock().await.remove(&self.guild_id);
                }
            }
        }

        match channel
            .send_message(
                &*self.serenity.http,
                CreateMessage::new().embed(embed).components(pin_buttons()),
            )
            .await
        {
            Ok(message) => {
                self.data.pins.lock().await.insert(
                    self.guild_id,
                    PinInfo {
                        channel: message.channel_id,
                        message: message.id,
                    },
                );
            }
            Err(error) => tracing::warn!(%error, "could not post now-playing pin"),
        }
    }
}

/// The pinned message's control buttons (`fambot:pin:*` ids, routed by
/// `handle_panel_click`). They only perform actions: the observer re-renders
/// the pin when the next track begins, or deletes it when the queue drains.
fn pin_buttons() -> Vec<CreateActionRow> {
    vec![CreateActionRow::Buttons(vec![
        crate::commands::controls::button("pin:skip", "Skip", "⏭️", ButtonStyle::Secondary),
        crate::commands::controls::button("pin:loop", "Loop", "🔁", ButtonStyle::Secondary),
        crate::commands::controls::button("pin:stop", "Stop", "⏹️", ButtonStyle::Danger),
    ])]
}

/// The presence name for the current track, truncated to Discord's 128-char
/// activity limit. Shared with `!disconnect` so presence formatting stays in one
/// place.
pub(crate) fn listening_name(title: &str) -> String {
    const PREFIX: &str = "🎶 ";
    const LIMIT: usize = 128;
    let budget = LIMIT - PREFIX.chars().count() - 1; // room for an ellipsis
    if title.chars().count() > budget {
        let truncated: String = title.chars().take(budget).collect();
        format!("{PREFIX}{truncated}…")
    } else {
        format!("{PREFIX}{title}")
    }
}
