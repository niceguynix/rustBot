use std::sync::Arc;

use crate::commands;
use crate::modals::*;
use poise::PrefixFrameworkOptions;
use poise::serenity_prelude;

pub async fn create_bot(
    token: &str,
) -> Result<poise::serenity_prelude::Client, Box<dyn std::error::Error + Send + Sync>> {
    let options = bot_options();

    let http_client = reqwest::Client::new();
    let songbird = songbird::Songbird::serenity();
    let data = Arc::new(Data {
        songbird,
        http_client,
    });
    let data_clone = data.clone();

    let framework = poise::Framework::builder()
        .setup(move |ctx, ready, framework| {
            Box::pin(async move {
                tracing::info!(user = %ready.user.name, user_id = %ready.user.id, "logged in");
                poise::builtins::register_globally(ctx, &framework.options().commands).await?;
                Ok(data_clone)
            })
        })
        .options(options)
        .build();

    let intents = bot_intents();

    let client = serenity_prelude::ClientBuilder::new(token, intents)
        .framework(framework)
        .voice_manager_arc(data.songbird.clone())
        .await?;

    Ok(client)
}

fn bot_options() -> poise::FrameworkOptions<Arc<Data>, Error> {
    poise::FrameworkOptions {
        commands: vec![
            commands::test::ping(),
            commands::play::play(),
            commands::music::pause(),
            commands::music::resume(),
            commands::music::skip(),
            commands::music::stop(),
            commands::music::queue(),
        ],
        event_handler: |ctx, event| Box::pin(handle_events(ctx, event)),
        prefix_options: PrefixFrameworkOptions {
            prefix: Some(
                std::env::var("PREFIX")
                    .unwrap_or_else(|_| "!".to_string())
                    .into(),
            ),
            ..Default::default()
        },
        ..Default::default()
    }
}

// Leaves the voice channel when the last human listener goes away, so the bot
// does not linger in an empty channel after the queue drains or people leave.
fn handle_events<'a>(
    ctx: poise::FrameworkContext<'a, Arc<Data>, Error>,
    event: &'a serenity_prelude::FullEvent,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), Error>> + Send + 'a>> {
    Box::pin(async move {
        if let serenity_prelude::FullEvent::VoiceStateUpdate { new, .. } = event {
            let Some(guild_id) = new.guild_id else {
                return Ok(());
            };
            let Some(call) = ctx.user_data.songbird.get(guild_id) else {
                return Ok(());
            };

            let bot_channel = {
                let guard = call.lock().await;
                guard.current_channel()
            };
            // songbird ids are newtypes over NonZeroU64; compare via serenity ids.
            let Some(bot_channel) =
                bot_channel.map(|id| serenity_prelude::ChannelId::new(id.0.get()))
            else {
                return Ok(());
            };

            let cache = &ctx.serenity_context.cache;
            let bot_id = cache.current_user().id;
            let listeners = cache
                .guild(guild_id)
                .map(|guild| {
                    guild
                        .voice_states
                        .values()
                        .filter(|state| {
                            state.channel_id == Some(bot_channel) && state.user_id != bot_id
                        })
                        .count()
                })
                .unwrap_or(0);

            if listeners == 0 {
                // Nobody is listening: disconnect and drop the guild's queue.
                match ctx.user_data.songbird.remove(guild_id).await {
                    Ok(()) => tracing::info!(
                        guild_id = guild_id.get(),
                        "no listeners left, disconnected from voice"
                    ),
                    Err(error) => {
                        tracing::warn!(guild_id = guild_id.get(), %error, "could not leave empty voice channel")
                    }
                }
            }
        }
        Ok(())
    })
}

fn bot_intents() -> poise::serenity_prelude::GatewayIntents {
    poise::serenity_prelude::GatewayIntents::non_privileged()
        | poise::serenity_prelude::GatewayIntents::MESSAGE_CONTENT
        | poise::serenity_prelude::GatewayIntents::GUILD_VOICE_STATES
}
