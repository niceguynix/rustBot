use std::env::var;

mod bot;
mod commands;
mod modals;

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    dotenv::dotenv().ok();

    // Structured logging for fambot, songbird, and poise. Everything defaults
    // to INFO; set RUST_LOG to change it (e.g. RUST_LOG=debug for track-level
    // details, or RUST_LOG=serenity=info,fambot=debug for targeted output).
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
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