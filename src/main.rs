use std::env::var;

mod bot;
mod cache;
mod commands;
mod modals;
mod track_events;
mod ytdlp;

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    dotenv::dotenv().ok();

    // Structured logging for fambot and its dependencies. Default: everything
    // at INFO, except the two chattiest crates — serenity's shard plumbing and
    // songbird's runner internals (config dumps, event chatter) — which drop
    // to WARN; their warnings and errors still show. Set RUST_LOG to override
    // the defaults entirely (e.g. RUST_LOG=debug for track-level details).
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                tracing_subscriber::EnvFilter::new("info,serenity=warn,songbird=warn")
            }),
        )
        .init();
    // Serenity logs through the `log` crate; bridge it into tracing so
    // gateway events honor the same RUST_LOG settings.
    tracing_log::LogTracer::init().ok();

    let token =
        var("DISCORD_TOKEN").map_err(|_| std::io::Error::other("DISCORD_TOKEN is not set"))?;

    let (mut client, songbird) = bot::create_bot(&token).await?;

    // Graceful shutdown: Docker/Dokploy send SIGTERM on redeploys; Ctrl+C is
    // SIGINT for local runs. On either signal, leave every voice channel
    // cleanly before exiting so Discord does not see abrupt voice drops.
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let mut interrupt =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
        tokio::select! {
            started = client.start() => started?,
            _ = terminate.recv() => tracing::info!("shutdown signal received"),
            _ = interrupt.recv() => tracing::info!("shutdown signal received"),
        }
    }
    #[cfg(not(unix))]
    {
        // Windows has no POSIX SIGTERM/SIGINT; Ctrl+C is the equivalent signal
        // for local runs. Containerised deployments still run Linux and take the
        // Unix branch above (Docker sends SIGTERM from the Linux side).
        tokio::select! {
            started = client.start() => started?,
            _ = tokio::signal::ctrl_c() => tracing::info!("shutdown signal received"),
        }
    }

    let guilds: Vec<_> = songbird.iter().map(|(guild_id, _)| guild_id).collect();
    for guild_id in guilds {
        if let Err(error) = songbird.remove(guild_id).await {
            tracing::warn!(
                guild_id = guild_id.0.get(),
                %error,
                "could not leave voice channel on shutdown"
            );
        }
    }
    tracing::info!("fambot shut down");
    Ok(())
}
