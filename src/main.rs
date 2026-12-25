use std::env::var;

mod bot;
mod commands;
mod modals;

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
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| {
                    tracing_subscriber::EnvFilter::new("info,serenity=warn,songbird=warn")
                }),
        )
        .init();
    // Serenity logs through the `log` crate; bridge it into tracing so
    // gateway events honor the same RUST_LOG settings.
    tracing_log::LogTracer::init().ok();

    let token = var("DISCORD_TOKEN")
        .map_err(|_| std::io::Error::other("DISCORD_TOKEN is not set"))?;

    let mut client = bot::create_bot(&token).await?;
    client.start().await?;
    tracing::info!("fambot shut down");
    Ok(())
}