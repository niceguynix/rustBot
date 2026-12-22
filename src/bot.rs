use std::sync::Arc;

use crate::commands;
use crate::modals::*;
use poise::PrefixFrameworkOptions;
use poise::serenity_prelude;

pub async fn create_bot(token: &str) -> Result<poise::serenity_prelude::Client, poise::serenity_prelude::Error> {
    let options = bot_options();

    let http_client = reqwest::Client::new();
    let songbird = songbird::Songbird::serenity();
    let data = Arc::new(Data {
        songbird,
        http_client,
        active_tracks: Default::default(),
    });
    let data_clone = data.clone();

    let framework = poise::Framework::builder()
        .setup(move |ctx, ready, framework| {
            Box::pin(async move {
                println!("Logged in as: {}", ready.user.name);
                poise::builtins::register_globally(ctx, &framework.options().commands).await?;
                Ok(data_clone)
            })
        })
        .options(options)
        .build();

    let intents = bot_intents();

    let client = serenity_prelude::ClientBuilder::new(token, intents)
        .framework(framework)
        // .register_songbird()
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
            commands::music::stop(),
        ],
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

fn bot_intents() -> poise::serenity_prelude::GatewayIntents {
    return poise::serenity_prelude::GatewayIntents::non_privileged()
        | poise::serenity_prelude::GatewayIntents::MESSAGE_CONTENT
        | poise::serenity_prelude::GatewayIntents::GUILD_VOICE_STATES;
}
